//! Session-local stdio MCP with a capability for one worker operation.
use std::io::{BufRead, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream as BlockingStream;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use pa_core::session_engine::agent_messaging::{
    normalize_agent_session_message, AgentFamilyRelationship, AgentMessageController,
    AgentMessageSendInput,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::agent_messaging::LinkAgentMessageController;

use super::{AskState, ParentAsk, QUESTION_PREFIX, REPLY_PREFIX};

const TOOL: &str = "send_parent_message";
const ASK_TOOL: &str = "ask_parent";
const CAPABILITY_ENV: &str = "PRIME_AGENT_INTERNAL_ACP_PARENT_BRIDGE";
const FRAME_LIMIT: u64 = 128 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const RECEIPT_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct ParentBridge {
    listener: UnixListener,
    dir: tempfile::TempDir,
    token: String,
    native_permission_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    message: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    token: String,
    arguments: Arguments,
    tool: String,
}

impl ParentBridge {
    pub(super) fn bind(hello: &Value) -> Result<Self> {
        // macOS's per-user TMPDIR can exceed sockaddr_un's length limit.
        let dir = tempfile::Builder::new()
            .prefix("prime-acp-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?;
        let listener = UnixListener::bind(dir.path().join("s"))?;
        let token = uuid::Uuid::new_v4().simple().to_string();
        // AGY 1.5.25 advertises this identity and extension on initialize.
        // Only enable the observed callback convention for that protocol profile.
        // A fresh name avoids collisions; neither the name nor the hello authenticates
        // an untrusted adapter. The executable is configured by the daemon operator.
        let native_permission_name = (hello.pointer("/agentInfo/name").and_then(Value::as_str)
            == Some("Antigravity ACP Server")
            && hello
                .pointer("/agentCapabilities/_meta/antigravity/autoReview")
                .and_then(Value::as_bool)
                == Some(true))
        .then(|| format!("pp_{}", uuid::Uuid::new_v4().simple()));
        Ok(Self {
            listener,
            dir,
            token,
            native_permission_name,
        })
    }

    pub(super) fn permission(&self, session: &str) -> Option<ParentPermission> {
        let name = self.native_permission_name.as_ref()?;
        Some(ParentPermission {
            session: session.into(),
            names: [
                format!("mcp_{name}_{TOOL}"),
                format!("mcp_{name}_{ASK_TOOL}"),
            ],
        })
    }

    pub(super) fn server_config(&self) -> Result<Value> {
        let socket = self.dir.path().join("s");
        let socket = socket.to_str().context("non-UTF8 bridge socket")?;
        let capability = format!("{socket}:{}", self.token);
        Ok(
            json!({"name":self.native_permission_name.as_deref().unwrap_or("prime_parent"), "command":std::env::current_exe()?, "args":[],
            "env":[{"name": CAPABILITY_ENV, "value": capability}]}),
        )
    }

    pub(super) async fn serve(
        &self,
        sender: &LinkAgentMessageController,
        ask: &std::sync::Mutex<AskState>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        loop {
            let (mut stream, _) = self.listener.accept().await?;
            let result = self.deliver(&mut stream, sender, ask, cancel).await;
            // Never return transport errors, socket addresses or daemon details to the adapter.
            let response = match result {
                Ok(ok) => ok,
                Err(error) => {
                    eprintln!("ACP parent message not confirmed: {error}");
                    json!({"error":"Parent message not confirmed; it may have reached the inbox. Do not retry automatically."})
                }
            };
            if !matches!(
                timeout(
                    HANDSHAKE_TIMEOUT,
                    stream.write_all(&serde_json::to_vec(&response)?)
                )
                .await,
                Ok(Ok(()))
            ) {
                eprintln!("could not write ACP parent message receipt");
            }
        }
    }

    async fn deliver(
        &self,
        stream: &mut UnixStream,
        sender: &LinkAgentMessageController,
        ask: &std::sync::Mutex<AskState>,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let mut bytes = Vec::new();
        timeout(
            HANDSHAKE_TIMEOUT,
            (&mut *stream).take(FRAME_LIMIT + 1).read_to_end(&mut bytes),
        )
        .await??;
        ensure!(
            bytes.len() as u64 <= FRAME_LIMIT,
            "oversized bridge request"
        );
        let request: Request =
            serde_json::from_slice(&bytes).map_err(|_| anyhow!("invalid bridge request"))?;
        ensure!(request.token == self.token, "invalid bridge capability");
        ensure!(
            matches!(request.tool.as_str(), TOOL | ASK_TOOL),
            "unknown parent bridge tool"
        );
        let mut message = normalize_agent_session_message(&request.arguments.message)?;
        let family = tokio::select! {
            () = cancel.cancelled() => bail!("ACP turn cancelled"),
            family = sender.family() => family?,
        };
        let mut parents = family
            .into_iter()
            .filter(|member| member.relationship == AgentFamilyRelationship::Parent);
        let parent = parents.next().context("no reachable parent")?;
        ensure!(parents.next().is_none(), "ambiguous parent");
        let ask_id = if request.tool == ASK_TOOL {
            let mut state = ask.lock().unwrap();
            if !state.open || cancel.is_cancelled() || state.pending.is_some() {
                return Ok(
                    json!({"error":"Cannot ask: only one parent question can be outstanding in an active turn."}),
                );
            }
            let id = uuid::Uuid::new_v4().simple().to_string();
            message = format!(
                "{QUESTION_PREFIX}{id}]\n{message}\n\nReply to this child with {REPLY_PREFIX}{id}] on the first line and your answer on the next line."
            );
            message = normalize_agent_session_message(&message)?;
            state.pending = Some(ParentAsk {
                id: id.clone(),
                parent: parent.id.clone(),
                sent: false,
                yielded: false,
            });
            Some(id)
        } else {
            None
        };
        let receipt = sender
            .send_agent_message_cancellable(
                AgentMessageSendInput {
                    target: parent.id,
                    message,
                    receiver_role: Some(AgentFamilyRelationship::Parent),
                    delivery_mode: None,
                },
                &|| cancel.is_cancelled(),
            )
            .await;
        if let Some(id) = &ask_id {
            let mut state = ask.lock().unwrap();
            if let Some(pending) = state.pending.as_mut().filter(|ask| &ask.id == id) {
                if receipt.is_ok() {
                    pending.sent = true;
                } else {
                    state.pending = None;
                }
            }
        }
        let receipt = receipt?;
        let mut result =
            json!({"id":receipt.id, "deliveryStatus":receipt.delivery_status.as_str()});
        if let Some(id) = ask_id {
            result["askId"] = json!(id);
            result["next"] = json!(
                "End this ACP turn now without any assistant text. Prime will send the parent's answer in a new turn after you yield."
            );
        }
        Ok(result)
    }
}

/// The native adapter must generate the complete callback name from the
/// session-local MCP registration (observed AGY convention). ACP does not carry
/// an authenticated MCP registration ID.
#[derive(Clone)]
pub(super) struct ParentPermission {
    session: String,
    names: [String; 2],
}

impl ParentPermission {
    pub(super) fn is_session(&self, session: Option<&str>) -> bool {
        session == Some(self.session.as_str())
    }

    pub(super) fn allow_once<'a>(&self, params: &'a Value) -> Option<&'a str> {
        if !self.is_session(params.get("sessionId")?.as_str()) {
            return None;
        }
        let tool = params.get("toolCall")?;
        let name = tool.get("name")?.as_str()?;
        if !self.names.iter().any(|allowed| allowed == name) {
            return None;
        }
        let args = tool.get("rawInput")?.as_object()?;
        // AGY attaches toolSummary to rawInput for display, but strips it from
        // the MCP arguments. The bridge itself still accepts only {message}.
        if args.iter().any(|(key, val)| match key.as_str() {
            "message" | "toolSummary" => !val.is_string(),
            _ => true,
        }) {
            return None;
        }
        normalize_agent_session_message(args.get("message")?.as_str()?).ok()?;

        // Do not select an ambiguous ID or fall back to a different kind.
        let mut seen_ids = std::collections::HashSet::new();
        let mut once = None;
        for option in params.get("options")?.as_array()? {
            let id = option.get("optionId")?.as_str()?;
            let kind = option.get("kind")?.as_str()?;
            option.get("name")?.as_str()?;
            if id.is_empty() || !seen_ids.insert(id) {
                return None;
            }
            match kind {
                "allow_once" if once.is_none() => once = Some(id),
                "allow_always" | "reject_once" | "reject_always" => {}
                _ => return None,
            }
        }
        once
    }
}

/// Runs the private stdio MCP helper before normal CLI startup, if a session
/// supplied its capability. Returns `None` for normal daemon and CLI commands.
#[doc(hidden)]
pub fn maybe_run_parent_mcp() -> Option<i32> {
    let capability = std::env::var(CAPABILITY_ENV).ok()?;
    if std::env::args_os().len() != 1 {
        return None;
    }
    match run_stdio(&capability) {
        Ok(()) => Some(0),
        Err(_) => Some(1),
    }
}

fn run_stdio(capability: &str) -> Result<()> {
    let (socket, token) = capability
        .split_once(':')
        .context("invalid bridge configuration")?;
    let socket = PathBuf::from(socket);
    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        if (&mut input)
            .take(FRAME_LIMIT + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        ensure!(line.len() as u64 <= FRAME_LIMIT, "oversized MCP request");
        let request: Value = serde_json::from_slice(&line)?;
        let Some(id) = request.get("id") else {
            continue;
        };
        let result = match request["method"].as_str() {
            Some("initialize") => json!({"result": {
                "protocolVersion": match request.pointer("/params/protocolVersion").and_then(Value::as_str) {
                    Some(version @ ("2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25")) => version,
                    _ => "2024-11-05",
                }, "capabilities":{"tools":{}}, "serverInfo":{"name":"prime_parent","version":"0.1.0"}
            }}),
            Some("ping") => json!({"result": {}}),
            Some("tools/list") => json!({"result": {"tools":[{
                "name":TOOL,"description":"Send text to this Prime Agent child's parent inbox.",
                "inputSchema":{"type":"object","properties":{"message":{"type":"string"}},"required":["message"],"additionalProperties":false}
            }, {
                "name":ASK_TOOL,"description":"Ask the parent one question, then end this turn without any assistant text. Prime waits for the parent's tagged reply and resumes this native conversation in a new turn.",
                "inputSchema":{"type":"object","properties":{"message":{"type":"string"}},"required":["message"],"additionalProperties":false}
            }]}}),
            Some("tools/call") => {
                let params = &request["params"];
                let args = params.get("arguments").cloned().unwrap_or_default();
                let tool = params["name"].as_str().unwrap_or_default();
                let receipt = if matches!(tool, TOOL | ASK_TOOL)
                    && serde_json::from_value::<Arguments>(args.clone()).is_ok()
                {
                    (|| -> Result<Value> {
                        let mut stream = BlockingStream::connect(&socket)?;
                        stream.set_read_timeout(Some(RECEIPT_TIMEOUT))?;
                        stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
                        stream.write_all(&serde_json::to_vec(&json!({"token":token,"tool":tool,"arguments":args}))?)?;
                        stream.shutdown(std::net::Shutdown::Write)?;
                        let mut bytes = Vec::new();
                        stream.take(FRAME_LIMIT).read_to_end(&mut bytes)?;
                        serde_json::from_slice(&bytes).map_err(|error| anyhow!(error))
                    })().unwrap_or_else(|_| json!({"error":"Parent message not confirmed; do not retry automatically."}))
                } else {
                    json!({"error":"Expected send_parent_message or ask_parent with only a string message."})
                };
                json!({"result":{"isError":receipt.get("error").is_some(),"content":[{"type":"text","text":receipt.to_string()}]}})
            }
            _ => json!({"error":{"code":-32601,"message":"Method not found"}}),
        };
        let mut response = result;
        response["jsonrpc"] = json!("2.0");
        response["id"] = id.clone();
        serde_json::to_writer(&mut output, &response)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
}
