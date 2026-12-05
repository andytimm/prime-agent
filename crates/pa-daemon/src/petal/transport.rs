//! The ACP v1 stdio client. Petal is the only subprocess Prime launches.
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::{timeout, timeout_at, Instant};
use tokio_util::sync::CancellationToken;

const FRAME_LIMIT: usize = 4 * 1024 * 1024;
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const TURN_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) struct Connection {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    // Kept on the connection so cancellation while a frame is incomplete
    // never discards bytes before we drain the cancelled prompt response.
    frame: Vec<u8>,
    id: u64,
}

impl Connection {
    pub(super) fn start(
        bin: &Path,
        route: &str,
        cwd: &Path,
        config: Option<&Path>,
    ) -> Result<Self> {
        let mut command = Command::new(bin);
        command
            .args(["acp", route])
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        if let Some(config) = config {
            ensure!(
                config.is_absolute(),
                "PRIME_AGENT_PETAL_CONFIG must be an absolute path"
            );
            command.arg("--config").arg(config);
        }
        for (name, _) in std::env::vars_os() {
            if name
                .to_string_lossy()
                .starts_with(pa_types::daemon::launch_env::INTERNAL_ENV_PREFIX)
            {
                command.env_remove(name);
            }
        }
        pa_core::platform::process::set_new_process_group(command.as_std_mut());
        let mut child = command.spawn().context("could not launch Petal ACP")?;
        if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
            pa_core::kernel::orphan_journal::record_orphan_process_state(pid, true);
        }
        let input = child.stdin.take().context("Petal stdin was not piped")?;
        let output = BufReader::new(child.stdout.take().context("Petal stdout was not piped")?);
        Ok(Self {
            child,
            input: Some(input),
            output,
            frame: Vec::new(),
            id: 0,
        })
    }

    async fn send(&mut self, message: &Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(message)?;
        ensure!(
            bytes.len() < FRAME_LIMIT,
            "Petal ACP request exceeded the frame limit"
        );
        bytes.push(b'\n');
        let input = self.input.as_mut().context("Petal ACP input is closed")?;
        timeout(RPC_TIMEOUT, input.write_all(&bytes))
            .await
            .context("timed out writing to Petal")?
            .context("could not write to Petal")?;
        Ok(())
    }

    /// EOF gives Petal a chance to gracefully close its own adapter tree.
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
                .context("could not read from Petal")?;
            ensure!(!data.is_empty(), "Petal closed its ACP connection");
            let newline = data.iter().position(|&byte| byte == b'\n');
            let count = newline.map_or(data.len(), |pos| pos + 1);
            ensure!(
                self.frame.len() + count <= FRAME_LIMIT,
                "Petal ACP reply exceeded the frame limit"
            );
            self.frame.extend_from_slice(&data[..count]);
            self.output.consume(count);
            if newline.is_some() {
                let frame = serde_json::from_slice(&self.frame).context("invalid JSON from Petal");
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
        mut update: impl FnMut(&Value) -> bool,
    ) -> Result<Value> {
        ensure!(!cancel.is_cancelled(), "Petal request cancelled");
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
                    let Some(session) = &prompt_session else { bail!("Petal setup cancelled") };
                    timeout(CANCEL_TIMEOUT, self.send(&json!({
                        "jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}
                    }))).await.context("Petal cancel write timed out")??;
                    cancelling = true;
                    deadline = Instant::now() + CANCEL_TIMEOUT;
                    continue;
                }
                message = timeout_at(deadline, self.next()) => {
                    message.with_context(|| format!("Petal {method} timed out"))??
                }
            };
            if let Some(incoming) = frame["method"].as_str() {
                if let Some(request_id) = frame
                    .get("id")
                    .filter(|id| id.is_string() || id.is_number())
                {
                    // The delegated process uses its own configured harness policy;
                    // Prime never approves an ACP permission request or exposes
                    // its own file/terminal/MCP capabilities to the child.
                    let reply = if incoming == "session/request_permission" {
                        json!({"result":{"outcome":{"outcome":"cancelled"}}})
                    } else {
                        json!({"error":{"code":-32601,"message":"Client capability not supported by Prime Petal children"}})
                    };
                    let mut response = reply;
                    response["jsonrpc"] = json!("2.0");
                    response["id"] = request_id.clone();
                    self.send(&response).await?;
                } else if incoming == "session/update"
                    && !cancelling
                    && prompt_session.as_ref() == Some(&frame["params"]["sessionId"])
                    && !update(&frame["params"]["update"])
                {
                    cancel.cancel();
                }
            } else if frame["id"].as_u64() == Some(id) {
                if cancelling {
                    return Ok(json!({"stopReason":"cancelled"}));
                }
                if let Some(error) = frame.get("error") {
                    let message = error["message"].as_str().unwrap_or("unspecified ACP error");
                    let message = &message[..message.floor_char_boundary(message.len().min(1024))];
                    bail!("Petal {method}: {message}");
                }
                return frame
                    .get("result")
                    .cloned()
                    .context("Petal returned no RPC result");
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
