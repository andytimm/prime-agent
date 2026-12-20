//! Session-local MCP access to an ACP child's parent and siblings.
use std::io::{BufRead, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream as BlockingStream;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use pa_core::session_engine::agent_messaging::{
    normalize_agent_session_message, normalize_agent_session_message_limited,
    AgentFamilyRelationship, AgentMessageController, AgentMessageSendInput, AgentObserveController,
    AgentObserveSummary,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::agent_messaging::{LinkAgentMessageController, LinkAgentObserveController};

const SERVER: &str = "prime_family";
const CAPABILITY_ENV: &str = "PRIME_AGENT_INTERNAL_ACP_FAMILY_BRIDGE";
const REQUEST_LIMIT: u64 = 128 * 1024;
// 50 previews of 2,000 chars each may take six JSON bytes per char.
const RESPONSE_LIMIT: u64 = 1024 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
// A transcript read may need two supervisor calls after the initial roster lookup.
const RECEIPT_TIMEOUT: Duration = Duration::from_secs(95);
const NOTE_LIMIT: usize = 512;

#[derive(Default)]
pub(super) struct FamilyTurnState(Mutex<Option<String>>);

impl FamilyTurnState {
    pub(super) fn reset_turn(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    pub(super) fn set_progress_note(&self, message: String) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(message);
    }

    pub(super) fn progress_note(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

pub(super) struct FamilyBridge {
    listener: UnixListener,
    dir: tempfile::TempDir,
    token: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    token: String,
    call: Value,
}

#[derive(Deserialize)]
#[serde(
    tag = "name",
    content = "arguments",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum Call {
    ListAgents {},
    SendAgentMessage {
        message: String,
        #[serde(default)]
        receiver_role: ReceiverRole,
        receiver_name: Option<String>,
    },
    RecentMessages {
        target: String,
        limit: Option<i64>,
        max_chars: Option<i64>,
    },
    ProgressNote {
        message: String,
    },
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReceiverRole {
    #[default]
    Parent,
    Sibling,
}

impl FamilyBridge {
    pub(super) fn bind() -> Result<Self> {
        // macOS's per-user TMPDIR can exceed sockaddr_un's length limit.
        let permissions = std::fs::Permissions::from_mode(0o700);
        let dir = tempfile::Builder::new()
            .prefix("prime-acp-")
            .permissions(permissions.clone())
            .tempdir_in("/tmp")?;
        let socket = dir.path().join("s");
        let listener = UnixListener::bind(&socket)?;
        std::fs::set_permissions(socket, permissions)?;
        let token = uuid::Uuid::new_v4().simple().to_string();
        Ok(Self {
            listener,
            dir,
            token,
        })
    }

    pub(super) fn server_config(&self) -> Result<Value> {
        let socket = self.dir.path().join("s");
        let socket = socket.to_str().context("non-UTF8 family bridge socket")?;
        let token = &self.token;
        Ok(json!({
            "name": SERVER, "command": std::env::current_exe()?, "args": [],
            "env": [{"name": CAPABILITY_ENV, "value": format!("{socket}:{token}")}]
        }))
    }

    /// Serve only while the native prompt is active; the caller drops this future when it ends.
    #[tracing::instrument(skip_all)]
    pub(super) async fn serve(
        &self,
        sender: &LinkAgentMessageController,
        observer: &LinkAgentObserveController,
        turn_state: &FamilyTurnState,
        cancel: &CancellationToken,
    ) -> Result<()> {
        loop {
            let (mut stream, _) = tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(()),
                accepted = self.listener.accept() => accepted?,
            };
            let mut bytes = Vec::new();
            let request = timeout(
                HANDSHAKE_TIMEOUT,
                (&mut stream)
                    .take(REQUEST_LIMIT + 1)
                    .read_to_end(&mut bytes),
            )
            .await;
            let response = if matches!(request, Ok(Ok(_))) && bytes.len() as u64 <= REQUEST_LIMIT {
                if let Some(request) = serde_json::from_slice::<Request>(&bytes)
                    .ok()
                    .filter(|request| request.token == self.token)
                {
                    let call = if request.call.get("arguments").is_some_and(Value::is_object) {
                        serde_json::from_value::<Call>(request.call)
                            .context("Invalid family tool call")
                    } else {
                        Err(anyhow::anyhow!("Family tool arguments must be an object"))
                    };
                    match call {
                        Ok(call) => match call.dispatch(sender, observer, turn_state, cancel).await
                        {
                            Ok(result) => result,
                            Err(error) => json!({"error":error.to_string()}),
                        },
                        Err(error) => json!({"error":format!("{error:#}")}),
                    }
                } else {
                    json!({"error":"Invalid family bridge request or capability"})
                }
            } else {
                json!({"error":"Could not read family bridge request"})
            };
            let mut bytes = serde_json::to_vec(&response)?;
            if bytes.len() as u64 > RESPONSE_LIMIT {
                bytes = serde_json::to_vec(
                    &json!({"error":"Family tool response exceeded its size limit"}),
                )?;
            }
            if !matches!(
                timeout(HANDSHAKE_TIMEOUT, stream.write_all(&bytes)).await,
                Ok(Ok(()))
            ) {
                tracing::debug!("failed to write ACP family tool receipt");
            }
        }
    }
}

#[derive(Clone, Copy)]
struct FamilyAddress<'a> {
    id: &'a str,
    name: &'a str,
    relationship: AgentFamilyRelationship,
}

impl<'a> FamilyAddress<'a> {
    fn from_summary(summary: &'a AgentObserveSummary) -> Option<Self> {
        let relationship = summary.relationship?;
        let id = summary
            .active_session_id
            .as_deref()
            .unwrap_or(&summary.session_id);
        let name = match (relationship, summary.session_name.as_deref()) {
            (AgentFamilyRelationship::Parent, name)
                if name
                    .is_none_or(|n| n.trim().is_empty() || n == id || n == summary.session_id) =>
            {
                "parent"
            }
            (_, name) => name.unwrap_or(id),
        };
        matches!(
            relationship,
            AgentFamilyRelationship::Parent | AgentFamilyRelationship::Sibling
        )
        .then_some(Self {
            id,
            name,
            relationship,
        })
    }

    fn with_status(self, summary: &AgentObserveSummary) -> Value {
        let mut row = json!({"name":self.name, "id":self.id, "relationship":self.relationship.as_str(), "status":summary.status.as_str()});
        if let Some(note) = &summary.latest_progress_note {
            row["latestProgressNote"] = json!(note);
        }
        row
    }
}

#[derive(Clone, Copy)]
enum Target<'a> {
    Parent,
    Sibling(&'a str),
}

fn resolve_target<'a>(
    family: impl IntoIterator<Item = FamilyAddress<'a>>,
    target: Target<'_>,
) -> Result<FamilyAddress<'a>> {
    let mut available = Vec::new();
    let mut matches = Vec::new();
    for member in family {
        match (member.relationship, target) {
            (AgentFamilyRelationship::Parent, Target::Parent) => matches.push(member),
            (AgentFamilyRelationship::Sibling, Target::Sibling(selector)) => {
                available.push(format!("{} ({})", member.name, member.id));
                if member.name == selector || member.id == selector {
                    matches.push(member);
                }
            }
            (AgentFamilyRelationship::Child, _)
            | (AgentFamilyRelationship::Parent, Target::Sibling(_))
            | (AgentFamilyRelationship::Sibling, Target::Parent) => {}
        }
    }
    if let [member] = matches.as_slice() {
        return Ok(*member);
    }
    let reason = if matches.is_empty() {
        "not found"
    } else {
        "ambiguous"
    };
    match target {
        Target::Parent => bail!("Parent {reason}"),
        Target::Sibling(selector) => {
            let available = if available.is_empty() {
                "none".to_string()
            } else {
                available.join(", ")
            };
            bail!("Sibling {selector:?} {reason}. Available siblings: {available}");
        }
    }
}

async fn family_roster(observer: &LinkAgentObserveController) -> Result<Vec<AgentObserveSummary>> {
    observer
        .list_agents()
        .await
        .map(|roster| roster.agents)
        .map_err(|error| {
            tracing::debug!(%error, "could not list ACP child's family");
            anyhow::anyhow!("Could not list agents")
        })
}

impl Call {
    #[tracing::instrument(skip_all)]
    async fn dispatch(
        &self,
        sender: &LinkAgentMessageController,
        observer: &LinkAgentObserveController,
        turn_state: &FamilyTurnState,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        ensure!(!cancel.is_cancelled(), "ACP turn cancelled");
        match self {
            Self::ListAgents {} => {
                let agents = family_roster(observer)
                    .await?
                    .iter()
                    .filter_map(|summary| {
                        FamilyAddress::from_summary(summary)
                            .map(|member| member.with_status(summary))
                    })
                    .collect::<Vec<_>>();
                Ok(json!({"agents":agents}))
            }
            Self::SendAgentMessage {
                message,
                receiver_role,
                receiver_name,
            } => {
                let message = normalize_agent_session_message(message)?;
                let target = match receiver_role {
                    ReceiverRole::Parent => Target::Parent,
                    ReceiverRole::Sibling => Target::Sibling(
                        receiver_name
                            .as_deref()
                            .filter(|n| !n.trim().is_empty())
                            .context("receiver_name is required for a sibling")?,
                    ),
                };
                let family = sender.family().await.map_err(|error| {
                    tracing::debug!(%error, "could not resolve ACP family message");
                    anyhow::anyhow!("Could not look up message recipient")
                })?;
                let member = resolve_target(
                    family.iter().map(|member| FamilyAddress {
                        id: &member.id,
                        name: member.member_name(),
                        relationship: member.relationship,
                    }),
                    target,
                )?;
                let receipt = sender.send_agent_message_cancellable(
                    AgentMessageSendInput {
                        target: member.id.to_string(),
                        message,
                        receiver_role: Some(member.relationship),
                        delivery_mode: None,
                    },
                    &|| cancel.is_cancelled(),
                ).await.map_err(|error| {
                    tracing::debug!(%error, "ACP family message not confirmed");
                    anyhow::anyhow!("Message not confirmed; it may have reached the inbox. Do not retry automatically.")
                })?;
                Ok(
                    json!({"id":receipt.id, "deliveryStatus":receipt.delivery_status.as_str(),
                    "receiverRole":member.relationship.as_str(), "receiverName":member.name}),
                )
            }
            Self::RecentMessages {
                target,
                limit,
                max_chars,
            } => {
                let target = if target == "parent" {
                    Target::Parent
                } else {
                    Target::Sibling(target)
                };
                let roster = family_roster(observer).await?;
                let member = resolve_target(
                    roster.iter().filter_map(FamilyAddress::from_summary),
                    target,
                )?;
                let limit = usize::try_from(limit.unwrap_or(8).clamp(1, 50))?;
                let max_chars = usize::try_from(max_chars.unwrap_or(800).clamp(80, 2_000))?;
                let recent = observer
                    .recent_messages(member.id, limit, max_chars)
                    .await
                    .map_err(|error| {
                        tracing::debug!(%error, "could not read ACP family transcript");
                        anyhow::anyhow!("Could not read recent messages")
                    })?;
                // Observation resolves again against a fresh roster, with broader selector
                // rules. Do not return another session's transcript if the roster changed.
                let agent = FamilyAddress::from_summary(&recent.agent)
                    .filter(|agent| {
                        agent.id == member.id && agent.relationship == member.relationship
                    })
                    .context("The family member changed while reading recent messages")?;
                Ok(
                    json!({"agent":agent.with_status(&recent.agent), "messages":recent.messages,
                    "limit":recent.limit, "maxChars":recent.max_chars, "truncated":recent.truncated}),
                )
            }
            Self::ProgressNote { message } => {
                let message = normalize_agent_session_message_limited(message, NOTE_LIMIT)?;
                turn_state.set_progress_note(message.clone());
                Ok(json!({"ok":true, "message":message}))
            }
        }
    }
}

/// Runs the private stdio MCP helper before normal CLI startup when a session supplied a capability.
#[doc(hidden)]
#[must_use]
pub fn maybe_run_family_mcp() -> Option<i32> {
    let capability = std::env::var(CAPABILITY_ENV).ok()?;
    if std::env::args_os().len() != 1 {
        return None;
    }
    let result = run_stdio(
        &capability,
        std::io::stdin().lock(),
        std::io::stdout().lock(),
    );
    Some(i32::from(result.is_err()))
}

fn run_stdio(capability: &str, mut input: impl BufRead, mut output: impl Write) -> Result<()> {
    let (socket, token) = capability
        .split_once(':')
        .context("invalid family bridge configuration")?;
    let mut line = Vec::new();
    loop {
        line.clear();
        if (&mut input)
            .take(REQUEST_LIMIT + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        ensure!(line.len() as u64 <= REQUEST_LIMIT, "oversized MCP request");
        let request: Value = serde_json::from_slice(&line)?;
        let Some(id) = request.get("id") else {
            continue;
        };
        let mut response = match request["method"].as_str() {
            Some("initialize") => json!({"result":{
                "protocolVersion": match request.pointer("/params/protocolVersion").and_then(Value::as_str) {
                    Some(version @ ("2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25")) => version,
                    Some(_) | None => "2024-11-05",
                },
                "capabilities":{"tools":{}}, "serverInfo":{"name":SERVER,"version":"0.1.0"}
            }}),
            Some("ping") => json!({"result":{}}),
            Some("tools/list") => json!({"result":{"tools":[
                {"name":"list_agents", "description":"List this child's parent and siblings, with their status and latest progress note when available.",
                    "inputSchema":{"type":"object","properties":{},"additionalProperties":false}},
                {"name":"send_agent_message", "description":"Send a mid-task message or question to your parent (default) or a named sibling (set receiver_role=\"sibling\" and receiver_name). Do not duplicate your final plain-text answer.",
                    "inputSchema":{"type":"object","properties":{
                        "message":{"type":"string"},
                        "receiver_role":{"type":"string","enum":["parent","sibling"],"default":"parent"},
                        "receiver_name":{"type":"string","description":"Exact name or ID; required for a sibling."}
                    },"required":["message"],"additionalProperties":false}},
                {"name":"recent_messages", "description":"Read bounded transcript previews from the parent or one sibling.",
                    "inputSchema":{"type":"object","properties":{
                        "target":{"type":"string","description":"parent, or a sibling's exact name or ID."},
                        "limit":{"type":"integer","default":8,"description":"Clamped to 1–50."},
                        "max_chars":{"type":"integer","default":800,"description":"Clamped to 80–2000 per message."}
                    },"required":["target"],"additionalProperties":false}},
                {"name":"progress_note", "description":"Set this child's live progress note without sending a message.",
                    "inputSchema":{"type":"object","properties":{"message":{"type":"string","maxLength":NOTE_LIMIT}},
                        "required":["message"],"additionalProperties":false}}
            ]}}),
            Some("tools/call") => {
                let params = &request["params"];
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let call = json!({"name":params["name"], "arguments":args});
                let receipt = (|| -> Result<Value> {
                    let mut stream = BlockingStream::connect(Path::new(socket))?;
                    stream.set_read_timeout(Some(RECEIPT_TIMEOUT))?;
                    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
                    stream.write_all(&serde_json::to_vec(&json!({"token":token,"call":call}))?)?;
                    stream.shutdown(std::net::Shutdown::Write)?;
                    let mut bytes = Vec::new();
                    stream.take(RESPONSE_LIMIT + 1).read_to_end(&mut bytes)?;
                    ensure!(bytes.len() as u64 <= RESPONSE_LIMIT, "oversized bridge receipt");
                    Ok(serde_json::from_slice(&bytes)?)
                })().unwrap_or_else(|error| {
                    tracing::debug!(%error, "ACP family bridge connection failed");
                    json!({"error":"Family tool result not confirmed. Do not retry a send automatically."})
                });
                json!({"result":{"isError":receipt.get("error").is_some(),"content":[{"type":"text","text":receipt.to_string()}]}})
            }
            Some(_) | None => json!({"error":{"code":-32601,"message":"Method not found"}}),
        };
        response["jsonrpc"] = json!("2.0");
        response["id"] = id.clone();
        serde_json::to_writer(&mut output, &response)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::supervisor_link::SupervisorLink;

    #[tokio::test]
    async fn stdio_progress_note_requires_capability_and_resets_with_turn() {
        let bridge = FamilyBridge::bind().unwrap();
        let config = bridge.server_config().unwrap();
        let capability = config["env"][0]["value"].as_str().unwrap().to_string();
        let (socket, _) = capability.split_once(':').unwrap();
        let invalid = format!("{socket}:invalid");
        let link = Arc::new(SupervisorLink::new(bridge.dir.path().join("unused")));
        let summary = Arc::new(Mutex::new(None));
        let sender = LinkAgentMessageController::new(
            link.clone(),
            "child".into(),
            "token".into(),
            summary.clone(),
            None,
        );
        let observer = LinkAgentObserveController::new(link, "child".into(), summary, None);
        let state = FamilyTurnState::default();
        let cancel = CancellationToken::new();
        let client = async {
            let call = |capability: String, message: String| {
                tokio::task::spawn_blocking(move || {
                    let mut input =
                        serde_json::to_vec(&json!({"jsonrpc":"2.0","id":7,"method":"tools/call",
                    "params":{"name":"progress_note","arguments":{"message":message}}}))
                        .unwrap();
                    input.push(b'\n');
                    let mut output = Vec::new();
                    run_stdio(&capability, input.as_slice(), &mut output).unwrap();
                    let response: Value = serde_json::from_slice(&output).unwrap();
                    let result = &response["result"];
                    (
                        result["isError"].as_bool().unwrap(),
                        serde_json::from_str::<Value>(
                            result["content"][0]["text"].as_str().unwrap(),
                        )
                        .unwrap(),
                    )
                })
            };
            assert!(call(invalid, "not authorized".into()).await.unwrap().0);
            assert_eq!(state.progress_note(), None);
            assert_eq!(
                call(capability.clone(), "  working  ".into())
                    .await
                    .unwrap(),
                (false, json!({"ok":true,"message":"working"}))
            );
            assert!(
                call(capability, "😀".repeat(NOTE_LIMIT + 1))
                    .await
                    .unwrap()
                    .0
            );
            assert_eq!(state.progress_note().as_deref(), Some("working"));
            state.reset_turn();
            assert_eq!(state.progress_note(), None);
            cancel.cancel();
        };
        let (result, ()) = tokio::join!(bridge.serve(&sender, &observer, &state, &cancel), client);
        result.unwrap();
    }

    #[test]
    fn roster_labels_parent_without_changing_id_and_includes_observed_note() {
        let mut row = AgentObserveSummary {
            active_session_id: Some("live-1".to_string()),
            session_id: "sess-1".to_string(),
            session_name: Some("worker".to_string()),
            relationship: Some(AgentFamilyRelationship::Parent),
            runtime_kind: Some("subagent".to_string()),
            latest_progress_note: Some("checking".into()),
            last_error: None,
            last_error_at: None,
            context_tokens: None,
            context_window: None,
            cwd: None,
            status: pa_core::session_engine::agent_messaging::AgentFamilyStatus::Running,
            activity: None,
            is_current: false,
            is_streaming: true,
            is_compacting: false,
            attached_clients: 1,
            message_count: None,
            queued_count: 0,
            is_session_active: true,
            parent_active_session_id: None,
            parent_session_id: None,
            rlm_child_id: None,
            first_message: None,
            session_file: None,
        };
        for (name, label) in [
            (None, "parent"),
            (Some("live-1"), "parent"),
            (Some("sess-1"), "parent"),
            (Some("lead"), "lead"),
        ] {
            row.session_name = name.map(str::to_owned);
            assert_eq!(
                FamilyAddress::from_summary(&row).unwrap().with_status(&row),
                json!({"name":label,"id":"live-1","relationship":"parent","status":"running","latestProgressNote":"checking"})
            );
        }
        row.relationship = Some(AgentFamilyRelationship::Sibling);
        row.session_name = None;
        row.latest_progress_note = None;
        assert_eq!(
            FamilyAddress::from_summary(&row).unwrap().with_status(&row),
            json!({"name":"live-1","id":"live-1","relationship":"sibling","status":"running"})
        );
    }

    #[test]
    fn sibling_matches_by_exact_name_or_id_and_reports_ambiguous_matches() {
        let family = [
            FamilyAddress {
                id: "s1",
                name: "Builder",
                relationship: AgentFamilyRelationship::Sibling,
            },
            FamilyAddress {
                id: "s2",
                name: "Builder",
                relationship: AgentFamilyRelationship::Sibling,
            },
            FamilyAddress {
                id: "c1",
                name: "Child",
                relationship: AgentFamilyRelationship::Child,
            },
        ];
        assert_eq!(
            resolve_target(family, Target::Sibling("s1")).unwrap().id,
            "s1"
        );
        assert_eq!(
            resolve_target(family, Target::Sibling("Builder"))
                .err()
                .unwrap()
                .to_string(),
            "Sibling \"Builder\" ambiguous. Available siblings: Builder (s1), Builder (s2)"
        );
        for target in ["builder", "Child", "c1"] {
            let error = resolve_target(family, Target::Sibling(target))
                .err()
                .unwrap();
            assert_eq!(
                error.to_string(),
                format!(
                    "Sibling {target:?} not found. Available siblings: Builder (s1), Builder (s2)"
                )
            );
        }
    }
}
