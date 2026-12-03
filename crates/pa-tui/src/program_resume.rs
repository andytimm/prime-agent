//! OSC 7577 Program Resume Protocol, independent of the OSC 7501 status reporter.
//! <https://www.superlogical.com/rex/docs/build/program-resume>

use std::{
    future::Future,
    io::{IsTerminal, Write},
    path::{Path, PathBuf},
    pin::Pin,
    sync::OnceLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use sha2::{Digest, Sha256};

struct Config {
    token: String,
    executable: PathBuf,
}

static CONFIG: OnceLock<Config> = OnceLock::new();

/// Give the TUI the pane's resume token, captured and removed from the
/// inherited environment by the executable before it starts any threads.
pub fn init_program_resume(token: String, executable: PathBuf) {
    if !token.is_empty() && executable.is_absolute() {
        let _ = CONFIG.set(Config { token, executable });
    }
}

fn report(body: &str, token: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(body);
    digest.update(b":");
    digest.update(token);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut mac = String::with_capacity(64);
    for byte in digest.finalize() {
        mac.push(char::from(HEX[usize::from(byte >> 4)]));
        mac.push(char::from(HEX[usize::from(byte & 15)]));
    }
    format!("\x1b]7577;{body}:mac={mac}\x1b\\")
}

impl Config {
    fn sequence(&self, pid: u32, time: u64, target: Option<&Path>) -> Option<String> {
        let action = if let Some(path) = target {
            let args = [self.executable.to_str()?, "--resume", path.to_str()?];
            if !path.is_absolute() || args.iter().any(|arg| arg.chars().any(char::is_control)) {
                return None;
            }
            let encoded = args.map(|arg| STANDARD.encode(arg)).join(",");
            format!("argv={encoded}")
        } else {
            "clear=1".to_string()
        };
        // --resume loads the project cwd from Prime's saved session header.
        let sequence = report(&format!("pid={pid}:time={time}:{action}"), &self.token);
        (sequence.len() <= 2048).then_some(sequence)
    }

    fn emit(&self, target: Option<&Path>) -> bool {
        let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
            return false;
        };
        let Some(sequence) = self.sequence(std::process::id(), now.as_secs(), target) else {
            return false;
        };
        let mut out = std::io::stdout().lock();
        out.write_all(sequence.as_bytes())
            .and_then(|()| out.flush())
            .is_ok()
    }
}

/// One chat surface owns a report at a time. Waiting for the session file is
/// async: an empty session can exist in memory before it exists on disk.
pub(crate) struct Watch {
    config: &'static Config,
    target: Option<(PathBuf, PathBuf)>,
    ready: Option<Pin<Box<dyn Future<Output = bool> + Send>>>,
    registered: bool,
}

impl Watch {
    pub(crate) fn new() -> Option<Self> {
        let config = CONFIG.get()?;
        std::io::stdout().is_terminal().then_some(Self {
            config,
            target: None,
            ready: None,
            registered: false,
        })
    }

    pub(crate) fn track(&mut self, file: Option<&str>, cwd: Option<&str>) {
        let target = file
            .zip(cwd)
            .map(|(file, cwd)| (Path::new(file), Path::new(cwd)))
            .filter(|(file, cwd)| file.is_absolute() && cwd.is_absolute());
        if target
            == self
                .target
                .as_ref()
                .map(|(file, cwd)| (file.as_path(), cwd.as_path()))
        {
            return;
        }
        self.clear();
        self.target = target.map(|(file, cwd)| (file.to_path_buf(), cwd.to_path_buf()));
        self.ready = self.target.clone().map(|(file, cwd)| {
            let ready: Pin<Box<dyn Future<Output = bool> + Send>> = Box::pin(async move {
                loop {
                    if tokio::fs::metadata(&file)
                        .await
                        .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
                    {
                        return tokio::fs::metadata(&cwd)
                            .await
                            .is_ok_and(|meta| meta.is_dir());
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            });
            ready
        });
    }

    pub(crate) async fn report_when_saved(&mut self) -> bool {
        let Some(ready) = &mut self.ready else {
            return std::future::pending().await;
        };
        let usable = ready.await;
        self.ready = None;
        self.registered = usable
            && self
                .config
                .emit(self.target.as_ref().map(|(file, _)| file.as_path()));
        self.registered
    }

    pub(crate) fn clear(&mut self) {
        if self.registered {
            self.config.emit(None);
            self.registered = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clears_using_the_published_wire_vector() {
        let config = Config {
            token: "dummy-token-replace-me".into(),
            executable: "/opt/prime agent".into(),
        };
        assert_eq!(
            config.sequence(74877, 1_795_543_200, None).as_deref(),
            Some("\x1b]7577;pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\")
        );
    }

    #[tokio::test]
    async fn replacing_an_unsaved_target_waits_for_the_new_file_only() {
        static TEST_CONFIG: std::sync::LazyLock<Config> = std::sync::LazyLock::new(|| Config {
            token: "test-only-token".into(),
            executable: "/opt/prime-agent".into(),
        });
        let mut watch = Watch {
            config: &TEST_CONFIG,
            target: None,
            ready: None,
            registered: false,
        };
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.jsonl");
        let new = dir.path().join("new.jsonl");
        let cwd = dir.path().to_str();
        watch.track(old.to_str(), cwd);
        // An empty file is not a resumable snapshot.
        std::fs::File::create(&old).unwrap();
        std::future::poll_fn(|cx| {
            assert!(watch.ready.as_mut().unwrap().as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;

        // The first chat persists, but the view switches before it can report.
        std::fs::write(&old, "saved old chat").unwrap();
        watch.track(new.to_str(), cwd);
        std::fs::write(&new, "saved new chat").unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), watch.ready.as_mut().unwrap())
                .await
                .unwrap()
        );
        assert_eq!(watch.target.as_ref().unwrap().0, new);

        // A worker whose saved cwd differs no longer offers a restore target.
        watch.track(new.to_str(), None);
        assert!(watch.ready.is_none());

        // Even a matching cwd can be gone by the time the snapshot is saved.
        let missing = dir.path().join("missing");
        watch.track(new.to_str(), missing.to_str());
        assert!(
            !tokio::time::timeout(Duration::from_secs(2), watch.ready.as_mut().unwrap())
                .await
                .unwrap()
        );
    }

    #[test]
    fn reports_only_the_exact_saved_chat_as_three_arguments() {
        let config = Config {
            token: "dummy-token-replace-me".into(),
            executable: "/opt/prime agent".into(),
        };
        let sequence = config
            .sequence(74877, 1_795_543_200, Some(Path::new("/state/chat 1.jsonl")))
            .unwrap();
        let argv = sequence
            .split_once(":argv=")
            .unwrap()
            .1
            .split_once(":mac=")
            .unwrap()
            .0;
        let decoded: Vec<_> = argv
            .split(',')
            .map(|arg| String::from_utf8(STANDARD.decode(arg).unwrap()).unwrap())
            .collect();
        assert_eq!(
            decoded,
            ["/opt/prime agent", "--resume", "/state/chat 1.jsonl"]
        );
        assert!(!sequence.contains(&config.token));
        assert_eq!(
            config.sequence(
                74877,
                1_795_543_200,
                Some(Path::new("/state/bad\nname.jsonl"))
            ),
            None
        );
    }
}
