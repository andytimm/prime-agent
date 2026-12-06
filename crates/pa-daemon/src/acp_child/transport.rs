//! The ACP v1 stdio client.
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::{timeout, timeout_at, Instant};
use tokio_util::sync::CancellationToken;

use super::config::PermissionMode;

const TOOL_SEARCH_ENV: &str = "ENABLE_TOOL_SEARCH";
const FRAME_LIMIT: usize = 4 * 1024 * 1024;
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const TURN_TIMEOUT: Duration = Duration::from_hours(2);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) enum PromptEvent<'a> {
    Update(&'a Value),
    PermissionDeclined(&'a Value),
}

pub(super) struct Connection {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    // Kept on the connection so cancellation while a frame is incomplete
    // never discards bytes before we drain the cancelled prompt response.
    frame: Vec<u8>,
    id: u64,
    pub(super) permission_mode: PermissionMode,
}

// Claude Code otherwise defers MCP tools (including Prime's family tools).
fn configure_tool_search(command: &mut Command, route: &str, inherited: Option<&std::ffi::OsStr>) {
    let bin = Path::new(command.as_std().get_program());
    let claude = route.starts_with("claude")
        || bin
            .file_name()
            .is_some_and(|name| name == "claude-agent-acp");
    if claude && inherited.is_none() {
        command.env(TOOL_SEARCH_ENV, "false");
    }
}

impl Connection {
    pub(super) fn start(argv: &[String], cwd: &Path, route: &str) -> Result<Self> {
        let permission_mode = PermissionMode::from_env()?;
        let (bin, arguments) = argv.split_first().context("missing ACP executable")?;
        let mut command = Command::new(bin);
        configure_tool_search(
            &mut command,
            route,
            std::env::var_os(TOOL_SEARCH_ENV).as_deref(),
        );
        command
            .args(arguments)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .env_remove(pa_types::daemon::launch_env::ACP_COMMANDS_ENV)
            .env_remove(pa_types::daemon::launch_env::ACP_PERMISSION_MODE_ENV)
            .kill_on_drop(true);
        for (name, _) in std::env::vars_os() {
            if name
                .to_string_lossy()
                .starts_with(pa_types::daemon::launch_env::INTERNAL_ENV_PREFIX)
            {
                command.env_remove(name);
            }
        }
        pa_core::platform::process::set_new_process_group(command.as_std_mut());
        let mut child = command.spawn().context("could not launch ACP")?;
        if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
            pa_core::kernel::orphan_journal::record_orphan_process_state(pid, true);
        }
        let input = child.stdin.take().context("ACP stdin was not piped")?;
        let output = BufReader::new(child.stdout.take().context("ACP stdout was not piped")?);
        Ok(Self {
            child,
            input: Some(input),
            output,
            frame: Vec::new(),
            id: 0,
            permission_mode,
        })
    }

    async fn send(&mut self, message: &Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(message)?;
        ensure!(
            bytes.len() < FRAME_LIMIT,
            "ACP request exceeded the frame limit"
        );
        bytes.push(b'\n');
        let input = self.input.as_mut().context("ACP input is closed")?;
        timeout(RPC_TIMEOUT, input.write_all(&bytes))
            .await
            .context("timed out writing to ACP")?
            .context("could not write to ACP")?;
        Ok(())
    }

    /// EOF gives the ACP agent a chance to gracefully exit.
    /// Drop remains the bounded process-group fallback.
    pub(super) async fn close(&mut self) {
        drop(self.input.take());
        let pid = self.child.id().and_then(|pid| i32::try_from(pid).ok());
        if matches!(
            timeout(Duration::from_secs(1), self.child.wait()).await,
            Ok(Ok(_))
        ) {
            if let Some(pid) = pid {
                pa_core::kernel::orphan_journal::record_orphan_process_state(pid, false);
            }
        }
    }

    async fn next(&mut self) -> Result<Value> {
        loop {
            let data = self
                .output
                .fill_buf()
                .await
                .context("could not read from ACP")?;
            ensure!(!data.is_empty(), "ACP closed its ACP connection");
            let newline = data.iter().position(|&byte| byte == b'\n');
            let count = newline.map_or(data.len(), |pos| pos + 1);
            ensure!(
                self.frame.len() + count <= FRAME_LIMIT,
                "ACP reply exceeded the frame limit"
            );
            self.frame.extend_from_slice(&data[..count]);
            self.output.consume(count);
            if newline.is_some() {
                let frame = serde_json::from_slice(&self.frame).context("invalid JSON from ACP");
                self.frame.clear();
                return frame;
            }
        }
    }

    /// Before prompt, cancellation closes the half-open connection. During
    /// prompt, send the standard notification and wait briefly for settlement.
    /// RPC errors never cause us to resend the user's task.
    pub(super) async fn call(
        &mut self,
        method: &str,
        params: Value,
        cancel: &CancellationToken,
        mut event: impl FnMut(PromptEvent<'_>) -> bool,
    ) -> Result<Value> {
        ensure!(!cancel.is_cancelled(), "ACP request cancelled");
        let prompt_session = (method == "session/prompt").then(|| params["sessionId"].clone());
        self.id += 1;
        let id = self.id;
        self.send(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        let mut deadline = Instant::now()
            + if prompt_session.is_some() {
                TURN_TIMEOUT
            } else {
                RPC_TIMEOUT
            };
        let mut cancelling = false;
        loop {
            let frame = tokio::select! {
                biased;
                () = cancel.cancelled(), if !cancelling => {
                    let Some(session) = &prompt_session else { bail!("ACP setup cancelled") };
                    timeout(CANCEL_TIMEOUT, self.send(&json!({
                        "jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}
                    }))).await.context("ACP cancel write timed out")??;
                    cancelling = true;
                    deadline = Instant::now() + CANCEL_TIMEOUT;
                    continue;
                }
                message = timeout_at(deadline, self.next()) => {
                    message.with_context(|| format!("ACP {method} timed out"))??
                }
            };
            if let Some(incoming) = frame["method"].as_str() {
                if let Some(request_id) = frame
                    .get("id")
                    .filter(|id| id.is_string() || id.is_number())
                {
                    let params = &frame["params"];
                    let selected = (|| {
                        if incoming != "session/request_permission"
                            || !matches!(self.permission_mode, PermissionMode::Bypass)
                            || frame["jsonrpc"] != "2.0"
                            || cancelling
                            || cancel.is_cancelled()
                            || prompt_session.as_ref()?.as_str()? != params["sessionId"].as_str()?
                        {
                            return None;
                        }
                        let options = params["options"].as_array()?;
                        let mut seen = std::collections::HashSet::new();
                        let mut once = None;
                        let mut always = None;
                        for option in options {
                            let id = option["optionId"].as_str()?;
                            if id.is_empty() || !seen.insert(id) {
                                return None;
                            }
                            match option["kind"].as_str()? {
                                "allow_once" => {
                                    once.get_or_insert(id);
                                }
                                "allow_always" => {
                                    always.get_or_insert(id);
                                }
                                _ => {}
                            }
                        }
                        once.or(always)
                    })();
                    let reply = if incoming == "session/request_permission" {
                        let outcome = selected.map_or_else(
                            || json!({"outcome":"cancelled"}),
                            |id| json!({"outcome":"selected","optionId":id}),
                        );
                        json!({"result":{"outcome":outcome}})
                    } else {
                        json!({"error":{"code":-32601,"message":"Client capability not supported by Prime ACP children"}})
                    };
                    let mut response = reply;
                    response["jsonrpc"] = json!("2.0");
                    response["id"] = request_id.clone();
                    self.send(&response).await?;
                    if incoming == "session/request_permission"
                        && selected.is_none()
                        && !cancelling
                        && prompt_session.as_ref() == Some(&frame["params"]["sessionId"])
                    {
                        event(PromptEvent::PermissionDeclined(
                            &frame["params"]["toolCall"],
                        ));
                    }
                } else if incoming == "session/update"
                    && !cancelling
                    && prompt_session.as_ref() == Some(&frame["params"]["sessionId"])
                {
                    let update = &frame["params"]["update"];
                    if !event(PromptEvent::Update(update)) {
                        cancel.cancel();
                    }
                }
            } else if frame["id"].as_u64() == Some(id) {
                if cancelling {
                    return Ok(json!({"stopReason":"cancelled"}));
                }
                if let Some(error) = frame.get("error") {
                    let message = error["message"].as_str().unwrap_or("unspecified ACP error");
                    let message = &message[..message.floor_char_boundary(message.len().min(1024))];
                    bail!("ACP {method}: {message}");
                }
                return frame
                    .get("result")
                    .cloned()
                    .context("ACP returned no RPC result");
            }
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(pid) = self.child.id().and_then(|pid| i32::try_from(pid).ok()) {
            if pa_core::platform::process::kill_process_group_or_pid(pid) {
                pa_core::kernel::orphan_journal::record_orphan_process_state(pid, false);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eager_claude_tools_only_without_an_operator_override() {
        for (bin, route, inherited, expected) in [
            ("/bin/wrapper", "claude-custom/opus", None, Some("false")),
            ("/bin/claude-agent-acp", "custom", None, Some("false")),
            ("/bin/agy", "agy/claude-opus-5-5", None, None),
            ("/bin/wrapper", "claude", Some("true"), None),
            ("/bin/wrapper", "claude", Some(""), None),
        ] {
            let mut command = Command::new(bin);
            configure_tool_search(&mut command, route, inherited.map(std::ffi::OsStr::new));
            let overrides: Vec<_> = command.as_std().get_envs().collect();
            let expected: Vec<_> = expected
                .map(|value| {
                    (
                        std::ffi::OsStr::new(TOOL_SEARCH_ENV),
                        Some(std::ffi::OsStr::new(value)),
                    )
                })
                .into_iter()
                .collect();
            assert_eq!(overrides, expected, "{bin} {route} {inherited:?}");
        }
    }
}
