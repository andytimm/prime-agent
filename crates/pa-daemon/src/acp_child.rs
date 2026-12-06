//! External child turns over ACP v1. The ordinary worker still owns
//! admission, messages, persistence, notifications, roster and collect.
#[cfg(unix)]
pub(crate) mod family_bridge;
mod transport;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{bail, ensure, Context, Result};
use pa_types::ai::{ModelThinkingLevel, StopReason, Usage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::async_safe_runtime::AsyncSafeRuntime;
use crate::engine::{
    AssistantSnapshot, BranchSummaryOutcome, BranchSummaryRequest, CompactionOutcome,
    CompactionRequest, EngineEvent, EngineModelSelection, PromptRequest, SessionEngine,
    SideQuestionOutcome, SideQuestionRequest,
};
use transport::{Connection, PromptEvent};

pub(crate) const DELIVERY_OPERATION: &str = "acp_delivery";
pub(crate) const DELIVERY_UNCERTAIN: &str = "ACP delivery is uncertain after the worker stopped. Prime did not retry it. Check the native conversation or send a fresh instruction here.";

pub(crate) const ROUTE_ENV: &str = "PRIME_AGENT_INTERNAL_ACP_ROUTE";

pub(crate) mod config;
pub(crate) use config::command_for;
#[cfg(test)]
use config::parse_commands;
use config::PermissionMode;

const ANSWER_BYTES: usize = 192 * 1024;
const TOOL_RESULT_BYTES: usize = 4096;
const ID_BYTES: usize = 1024;

#[derive(Serialize, Deserialize)]
pub(crate) struct Binding {
    pub(crate) route: String,
    session: String,
}

pub(crate) fn read_binding(path: &Path) -> Result<Option<Binding>> {
    let path = path.with_extension("acp.json");
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("could not read Prime's ACP session binding"),
    };
    let mut bytes = Vec::new();
    file.take(4097).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 4096, "invalid ACP session binding size");
    let binding: Binding = serde_json::from_slice(&bytes).context("invalid ACP session binding")?;
    ensure!(
        !binding.session.is_empty() && binding.session.len() <= ID_BYTES,
        "invalid saved ACP session id"
    );
    Ok(Some(binding))
}

fn save_binding(path: &Path, binding: &Binding) -> Result<()> {
    let path = path.with_extension("acp.json");
    let temporary = path.with_extension(format!("acp-{}.tmp", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    pa_core::platform::perms::set_private_mode(&mut options);
    let result: Result<()> = (|| {
        let mut file = options.open(&temporary)?;
        file.write_all(&serde_json::to_vec(binding)?)?;
        file.sync_all()?;
        std::fs::rename(&temporary, &path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.context("could not save Prime's ACP session binding")
}

fn negotiated_mode(mode: PermissionMode, state: &Value) -> Result<Option<&'static str>> {
    let Some(available) = state
        .pointer("/modes/availableModes")
        .and_then(Value::as_array)
    else {
        return Ok(None);
    };
    let choices: &[&str] = match mode {
        PermissionMode::Bypass => &["bypassPermissions", "auto"],
        PermissionMode::Auto => &["auto"],
        PermissionMode::Default => &["default"],
        PermissionMode::AcceptEdits => &["acceptEdits", "accept-edits"],
    };
    let selected = choices
        .iter()
        .copied()
        .find(|id| available.iter().any(|row| row["id"] == *id));
    ensure!(
        selected.is_some() || mode == PermissionMode::Bypass,
        "ACP agent does not advertise requested permission mode {mode:?}"
    );
    Ok(selected)
}

#[cfg(unix)]
fn follow_up_relay(
    parent_target: Option<&str>,
    turn: &family_bridge::FamilyTurnState,
    stop: StopReason,
    answer: &str,
    error: Option<&str>,
) -> Option<pa_core::session_engine::agent_messaging::AgentMessageSendInput> {
    use pa_core::session_engine::agent_messaging::{
        AgentFamilyRelationship, AgentMessageSendInput, DEFAULT_AGENT_MESSAGE_MAX_CHARS,
    };
    let target = parent_target?;
    let text = error.unwrap_or(answer).trim();
    if text.is_empty() || stop == StopReason::Aborted || turn.parent_was_messaged() {
        return None;
    }
    Some(AgentMessageSendInput {
        target: target.to_owned(),
        message: text.chars().take(DEFAULT_AGENT_MESSAGE_MAX_CHARS).collect(),
        receiver_role: Some(AgentFamilyRelationship::Parent),
        delivery_mode: None,
    })
}

struct LiveSession {
    supports_images: bool,
    connection: Connection,
    session: String,
    #[cfg(unix)]
    announce_family: bool,
    #[cfg(unix)]
    bridge: Option<family_bridge::FamilyBridge>,
}

pub(crate) struct AcpEngine {
    route: String,
    runtime: Result<AsyncSafeRuntime>,
    command: Result<(Vec<String>, Option<String>)>,
    thinking: Mutex<Option<ModelThinkingLevel>>,
    file: Mutex<Option<PathBuf>>,
    live: Mutex<Option<LiveSession>>,
    cancel: Mutex<CancellationToken>,
    #[cfg(unix)]
    family_turn: family_bridge::FamilyTurnState,
    #[cfg(unix)]
    family_observer: Option<crate::agent_messaging::LinkAgentObserveController>,
    #[cfg(unix)]
    family_sender: Option<crate::agent_messaging::LinkAgentMessageController>,
    #[cfg(unix)]
    own_summary: std::sync::Arc<Mutex<Option<Value>>>,
}

impl AcpEngine {
    pub(crate) fn new(route: String) -> Self {
        let command = config::resolve(&route);
        Self::with_resolution(route, command)
    }

    #[cfg(test)]
    fn with_command(route: String, argv: Result<Vec<String>>) -> Self {
        Self::with_resolution(route, argv.map(|argv| (argv, None)))
    }

    fn with_resolution(route: String, command: Result<(Vec<String>, Option<String>)>) -> Self {
        Self {
            route,
            runtime: AsyncSafeRuntime::new_current_thread(),
            command,
            thinking: Mutex::default(),
            file: Mutex::new(None),
            live: Mutex::new(None),
            cancel: Mutex::new(CancellationToken::new()),
            #[cfg(unix)]
            family_turn: family_bridge::FamilyTurnState::default(),
            #[cfg(unix)]
            family_observer: None,
            #[cfg(unix)]
            family_sender: None,
            #[cfg(unix)]
            own_summary: std::sync::Arc::default(),
        }
    }

    #[cfg(unix)]
    pub(crate) fn with_family_controllers(
        mut self,
        link: std::sync::Arc<crate::supervisor_link::SupervisorLink>,
        active_session_id: String,
        worker_token: String,
    ) -> Self {
        self.family_observer = Some(crate::agent_messaging::LinkAgentObserveController::new(
            std::sync::Arc::clone(&link),
            active_session_id.clone(),
            std::sync::Arc::clone(&self.own_summary),
            None,
        ));
        self.family_sender = Some(crate::agent_messaging::LinkAgentMessageController::new(
            link,
            active_session_id,
            worker_token,
            std::sync::Arc::clone(&self.own_summary),
            None,
        ));
        self
    }

    async fn connect(&self, cancel: &CancellationToken) -> Result<LiveSession> {
        let (argv, model_id) = self
            .command
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let file = self
            .file
            .lock()
            .unwrap()
            .clone()
            .context("ACP child has no Prime session file")?;
        let saved = read_binding(&file)?;
        let cwd = std::env::current_dir()?;
        let cwd_string = cwd
            .to_str()
            .context("ACP requires a UTF-8 working directory")?;
        let mut connection = Connection::start(argv, &cwd)?;
        let hello = connection
            .call(
                "initialize",
                json!({
                    "protocolVersion":1, "clientCapabilities":{},
                    "clientInfo":{"name":"prime-agent","version":env!("CARGO_PKG_VERSION")}
                }),
                cancel,
                |_| true,
            )
            .await?;
        ensure!(
            hello["protocolVersion"] == 1,
            "ACP did not negotiate ACP v1"
        );
        #[cfg(unix)]
        let bridge = self
            .family_sender
            .as_ref()
            .map(|_| family_bridge::FamilyBridge::bind())
            .transpose()?;
        #[cfg(unix)]
        let mcp_servers = bridge
            .as_ref()
            .map(family_bridge::FamilyBridge::server_config)
            .transpose()?
            .into_iter()
            .collect::<Vec<_>>();
        #[cfg(not(unix))]
        let mcp_servers = Vec::<Value>::new();
        #[cfg(unix)]
        let announce_family = saved.is_none() && bridge.is_some();
        // Keep Claude ACP children on project/local settings so user-global
        // interactive plugins (such as single-tool wrappers) do not hide native
        // coding tools or Prime's session-local `prime_family` MCP tools.
        let session_meta = (hello.pointer("/agentInfo/name").and_then(Value::as_str)
            == Some("@agentclientprotocol/claude-agent-acp"))
        .then(|| {
            json!({
                "claudeCode": {
                    "options": {
                        "settingSources": ["project", "local"]
                    }
                }
            })
        });
        let (session, state) = if let Some(binding) = saved {
            ensure!(
                binding.route == self.route,
                "saved ACP session uses a different route"
            );
            let can_load = hello
                .pointer("/agentCapabilities/loadSession")
                .and_then(Value::as_bool)
                == Some(true);
            let can_resume = hello
                .pointer("/agentCapabilities/sessionCapabilities/resume")
                .is_some_and(Value::is_object);
            let method = if can_resume {
                "session/resume"
            } else if can_load {
                "session/load"
            } else {
                bail!(
                    "this ACP agent cannot resume the saved conversation; spawn a new child explicitly"
                );
            };
            // Prime already has its own display transcript. Do not render the
            // remote replay as new output or replay any old user prompts.
            let mut params = json!({
                "sessionId":binding.session, "cwd":cwd_string, "mcpServers":mcp_servers
            });
            if let Some(meta) = &session_meta {
                params["_meta"] = meta.clone();
            }
            let resumed = connection.call(method, params, cancel, |_| true).await?;
            if let Some(session_id) = resumed.get("sessionId") {
                ensure!(
                    session_id.as_str() == Some(&binding.session),
                    "ACP returned a different session ID when reopening the saved conversation"
                );
            }
            (binding.session, resumed)
        } else {
            let mut params = json!({
                "cwd":cwd_string, "mcpServers":mcp_servers
            });
            if let Some(meta) = &session_meta {
                params["_meta"] = meta.clone();
            }
            let created = connection
                .call("session/new", params, cancel, |_| true)
                .await?;
            let session = created["sessionId"]
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= ID_BYTES)
                .context("ACP returned no usable session id")?
                .to_string();
            // Commit before the first prompt: a reconnect must never replay a
            // task merely because its answer was lost.
            save_binding(
                &file,
                &Binding {
                    route: self.route.clone(),
                    session: session.clone(),
                },
            )?;
            (session, created)
        };
        if let Some(mode_id) = negotiated_mode(connection.permission_mode, &state)? {
            connection
                .call(
                    "session/set_mode",
                    json!({"sessionId":session,"modeId":mode_id}),
                    cancel,
                    |_| true,
                )
                .await
                .with_context(|| format!("ACP could not select permission mode {mode_id:?}"))?;
        }
        let thought_level = if state["configOptions"]
            .as_array()
            .is_some_and(|opts| opts.iter().any(|opt| opt["id"] == "thought_level"))
        {
            match *self.thinking.lock().unwrap() {
                Some(ModelThinkingLevel::Minimal | ModelThinkingLevel::Low) => Some("low"),
                Some(ModelThinkingLevel::Medium) => Some("medium"),
                Some(ModelThinkingLevel::High) => Some("high"),
                Some(ModelThinkingLevel::Xhigh | ModelThinkingLevel::Max) => Some("xhigh"),
                Some(ModelThinkingLevel::Off) | None => None,
            }
        } else {
            None
        };
        for (id, value) in [
            ("model", model_id.as_deref()),
            ("thought_level", thought_level),
        ] {
            if let Some(value) = value {
                connection
                    .call(
                        "session/set_config_option",
                        json!({"sessionId":session,"configId":id,"value":value}),
                        cancel,
                        |_| true,
                    )
                    .await
                    .with_context(|| format!("ACP could not select {id} {value:?}"))?;
            }
        }
        Ok(LiveSession {
            supports_images: hello
                .pointer("/agentCapabilities/promptCapabilities/image")
                .and_then(Value::as_bool)
                == Some(true),
            connection,
            session,
            #[cfg(unix)]
            announce_family,
            #[cfg(unix)]
            bridge,
        })
    }

    fn assistant(&self, text: &str, stop: StopReason, error: Option<&str>) -> Value {
        json!({
            "role":"assistant", "api":"acp", "provider":"acp", "model":self.route,
            "content":[{"type":"text","text":text}], "usage":Usage::default(),
            "stopReason":stop, "errorMessage":error, "timestamp":crate::util::now_ms()
        })
    }
}

impl SessionEngine for AcpEngine {
    fn is_acp_child(&self) -> bool {
        true
    }

    fn configure_create_model(&self, selection: EngineModelSelection) {
        self.configure_model(selection);
    }

    fn configure_model(&self, selection: EngineModelSelection) {
        if let Some(thinking) = selection.thinking {
            *self.thinking.lock().unwrap() = Some(thinking);
        }
    }

    fn effective_thinking_level(&self) -> Option<String> {
        self.thinking
            .lock()
            .unwrap()
            .map(|level| level.wire_name().to_string())
    }

    fn creation_model(&self) -> Option<(String, String)> {
        Some(("acp".to_string(), self.route.clone()))
    }

    fn model_identity(&self) -> (Option<String>, Option<String>) {
        (Some("acp".to_string()), Some(self.route.clone()))
    }

    fn model_metadata(&self) -> Option<Value> {
        Some(
            json!({"id":self.route,"provider":"acp","reasoning":false,"name":format!("ACP: {}",self.route)}),
        )
    }

    #[cfg(unix)]
    fn set_session_summary(&self, summary: Value) {
        *self.own_summary.lock().unwrap() = Some(summary);
    }

    fn set_session_file(&self, path: PathBuf) {
        *self.file.lock().unwrap() = Some(path);
    }

    fn teardown_for_replacement(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let session = self.live.lock().unwrap().take();
        Box::pin(async move {
            if let Some(mut session) = session {
                session.connection.close().await;
            }
        })
    }

    fn abort_in_flight_turn(&self) {
        self.cancel.lock().unwrap().cancel();
    }

    #[cfg(unix)]
    fn progress_note(&self) -> Option<String> {
        self.family_turn.progress_note()
    }

    fn run_prompt(
        &self,
        _prompt_index: usize,
        request: PromptRequest,
        aborted: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) {
        let token = CancellationToken::new();
        *self.cancel.lock().unwrap() = token.clone();
        #[cfg(unix)]
        self.family_turn.reset_turn();
        #[cfg(unix)]
        let parent_target = request
            .custom_message
            .as_ref()
            .filter(|_| request.agent_message_id.is_some())
            .and_then(|row| {
                let from = row.pointer("/details/from")?;
                (row["customType"] == "agent_message"
                    && self.family_sender.as_ref()?.is_parent(from))
                .then(|| from["activeSessionId"].as_str())?
                .map(str::to_owned)
            });
        let message = request.message;
        if aborted() {
            self.abort_in_flight_turn();
        }
        let row_blocks = |text: &str, images: &[pa_agent::types::ImageContent]| {
            let mut blocks = vec![json!({"type":"text","text":text})];
            blocks.extend(
                images
                    .iter()
                    .map(|img| json!({"type":"image","data":img.data,"mimeType":img.mime_type})),
            );
            blocks
        };
        let user_row = |text: &str, blocks: &[Value]| {
            let content = if blocks.len() == 1 {
                json!(text)
            } else {
                json!(blocks)
            };
            EngineEvent::UserMessage(
                json!({"role":"user","content":content,"timestamp":crate::util::now_ms()}),
            )
        };
        let mut prompt = row_blocks(&message, &request.images);
        let accepted = request
            .custom_message
            .map_or_else(|| user_row(&message, &prompt), EngineEvent::CustomMessage);
        if !emit(accepted) || token.is_cancelled() {
            self.abort_in_flight_turn();
            emit(EngineEvent::DoneAborted);
            return;
        }
        for row in &request.batch {
            let blocks = row_blocks(&row.text, &row.images);
            if !emit(user_row(&row.text, &blocks)) {
                token.cancel();
            }
            prompt.extend(blocks);
        }
        let mut output = TurnOutput::default();
        let result = (|| -> Result<Value> {
            let runtime = self
                .runtime
                .as_ref()
                .map_err(|err| anyhow::anyhow!("ACP runtime: {err}"))?;
            let mut live = self.live.lock().unwrap();
            let mut session = match live.take() {
                Some(session) => session,
                None => runtime.block_on(self.connect(&token))?,
            };
            if !session.supports_images
                && (!request.images.is_empty()
                    || request.batch.iter().any(|row| !row.images.is_empty()))
            {
                *live = Some(session);
                bail!("This ACP adapter does not support image prompts");
            }
            let response = runtime.block_on(async {
                // Setup can take long enough for Stop to win. Consult the
                // worker flag as well as the token before attempting dispatch.
                ensure!(!aborted(), "ACP prompt cancelled before dispatch");
                #[cfg(unix)]
                if std::mem::take(&mut session.announce_family) {
                    prompt[0]["text"] = json!(format!("[Prime Agent subagent context: You are running as a named Prime Agent subagent. You have the `prime_family` MCP server with tools `list_agents`, `send_agent_message` (to message your parent or siblings), `recent_messages`, and `progress_note` (to report brief in-flight status); if MCP tools are deferred in your runtime, load them via ToolSearch for `prime_family`.]\n\n{message}"));
                }
                let call = session.connection.call(
                    "session/prompt",
                    json!({"sessionId":session.session, "prompt":prompt}),
                    &token,
                    |event| match event {
                        PromptEvent::Update(update) => output.accept(self, update, emit),
                        PromptEvent::PermissionDeclined(tool) => {
                            let native_id = tool["toolCallId"]
                                .as_str()
                                .filter(|id| !id.is_empty() && id.len() <= ID_BYTES);
                            let title = observed_title(tool)
                                .or_else(|| native_id.and_then(|id| output.known_title(id)));
                            output.declined_permissions.push(match (title, native_id) {
                                (Some(title), _) => format!("{title:?}"),
                                (None, Some(id)) => format!("ACP tool ID {id:?}"),
                                (None, None) => "unnamed ACP tool".to_string(),
                            });
                            true
                        }
                    },
                );
                #[cfg(unix)]
                if let (Some(bridge), Some(sender), Some(observer)) = (&session.bridge, &self.family_sender, &self.family_observer) {
                    tokio::pin!(call);
                    return tokio::select! {
                        biased;
                        result = &mut call => result,
                        result = bridge.serve(sender, observer, &self.family_turn, &token) => {
                            result?;
                            // Accept stopped on cancellation. Let transport finish session/cancel.
                            call.await
                        }
                    };
                }
                call.await
            });
            if response.is_ok() {
                *live = Some(session);
            } else {
                runtime.block_on(session.connection.close());
            }
            response
        })();
        let stopped = aborted();
        let (stop, error) = if token.is_cancelled() || stopped {
            (StopReason::Aborted, None)
        } else {
            match result {
                Ok(response) => match response["stopReason"].as_str() {
                    Some("end_turn") if output.answer.trim().is_empty() => {
                        let base = "ACP agent ended the turn without returning assistant text";
                        let error = if output.declined_permissions.is_empty() {
                            match output
                                .last_tool
                                .as_ref()
                                .map(|tool| (tool.title.as_deref(), tool.terminal))
                            {
                                Some((Some(title), Some(status))) => {
                                    format!("{base}; last ACP tool: {title:?} ({status})")
                                }
                                Some((Some(title), None)) => {
                                    format!("{base}; last ACP tool: {title:?}")
                                }
                                Some((None, Some(status))) => {
                                    format!("{base}; last ACP tool status: {status}")
                                }
                                Some((None, None)) | None => base.to_string(),
                            }
                        } else {
                            let tools = output.declined_permissions.join(", ");
                            format!(
                                "{base}; Prime declined permission for {tools} (ACP outcome: cancelled)"
                            )
                        };
                        (StopReason::Error, Some(error))
                    }
                    Some("end_turn") => (StopReason::Stop, None),
                    Some("max_tokens") => (StopReason::Length, None),
                    Some("cancelled") => (StopReason::Aborted, None),
                    Some(reason @ ("refusal" | "max_turn_requests")) => {
                        (StopReason::Error, Some(format!("ACP stopped: {reason}")))
                    }
                    _ => (
                        StopReason::Error,
                        Some("ACP returned an unrecognized stop reason".to_string()),
                    ),
                },
                Err(error) => (StopReason::Error, Some(format!("{error:#}"))),
            }
        };
        for (_, ActiveTool { id, .. }) in output.active_tools.drain() {
            emit(EngineEvent::ToolExecutionEnd {
                tool_call_id: id,
                result: json!({"content":[]}),
                is_error: true,
            });
        }
        if !output.answer.trim().is_empty() && !output.declined_permissions.is_empty() {
            output.answer.push_str("\n\n[Blocked by ACP permission: ");
            output
                .answer
                .push_str(&output.declined_permissions.join(", "));
            output.answer.push(']');
        }
        #[cfg(unix)]
        if let (Some(sender), Ok(runtime), Some(input)) = (
            self.family_sender.as_ref(),
            self.runtime.as_ref(),
            follow_up_relay(
                parent_target.as_deref(),
                &self.family_turn,
                stop,
                &output.answer,
                error.as_deref(),
            ),
        ) {
            if let Err(err) = runtime.block_on(
                sender.send_agent_message_cancellable(input, &|| token.is_cancelled() || aborted()),
            ) {
                eprintln!("Could not relay ACP follow-up to parent: {err:#}");
            }
        }
        let answer = self.assistant(&output.answer, stop, error.as_deref());
        if !output.open {
            emit(EngineEvent::AssistantUpdate {
                message: AssistantSnapshot::Wire(self.assistant("", StopReason::Stop, None)),
                stream_event: Some(json!({"type":"start"})),
            });
        }
        emit(EngineEvent::AssistantMessage(answer));
        emit(if stop == StopReason::Aborted {
            EngineEvent::DoneAborted
        } else {
            EngineEvent::Done(error.map_or(Ok(()), Err))
        });
    }

    fn run_side_question(
        &self,
        _request: SideQuestionRequest,
        _signal: &pa_agent::abort::AbortSignal,
        _sink: &pa_core::session_engine::side_question::SideQuestionSink,
    ) -> SideQuestionOutcome {
        SideQuestionOutcome::Failed {
            answer: String::new(),
            error: "ACP children do not support side questions".into(),
        }
    }

    fn run_compaction(
        &self,
        _request: CompactionRequest,
        _signal: &pa_agent::abort::AbortSignal,
    ) -> CompactionOutcome {
        CompactionOutcome::Failed {
            error: "ACP owns external conversation compaction".into(),
        }
    }

    fn run_branch_summary(
        &self,
        _request: BranchSummaryRequest,
        _signal: &pa_agent::abort::AbortSignal,
    ) -> BranchSummaryOutcome {
        BranchSummaryOutcome::Failed {
            error: "ACP owns external conversation branches".into(),
        }
    }

    fn rebuild_session_context(
        &self,
        _branch_entries: Vec<pa_types::session::FileEntry>,
        _goal_reload: pa_core::session_engine::goal_driver::GoalBranchReload,
    ) -> Result<()> {
        // The only caller permitted to rebuild this backend is worker
        // recovery. The ACP transcript, not Prime's rendered copy, is context.
        Ok(())
    }
}

#[derive(Default)]
struct TurnOutput {
    answer: String,
    open: bool,
    active_tools: HashMap<String, ActiveTool>,
    declined_permissions: Vec<String>,
    last_tool: Option<ObservedTool>,
}

struct ActiveTool {
    id: String,
    title: Option<String>,
}

struct ObservedTool {
    native_id: String,
    title: Option<String>,
    terminal: Option<&'static str>,
}

fn observed_title(tool: &Value) -> Option<&str> {
    let title = ["title", "kind"].into_iter().find_map(|key| {
        tool[key]
            .as_str()
            .map(str::trim)
            .filter(|label| !label.is_empty())
    })?;
    Some(&title[..title.floor_char_boundary(title.len().min(160))])
}

impl TurnOutput {
    fn known_title(&self, native_id: &str) -> Option<&str> {
        self.active_tools
            .get(native_id)
            .and_then(|tool| tool.title.as_deref())
            .or_else(|| {
                self.last_tool
                    .as_ref()
                    .filter(|tool| tool.native_id == native_id)
                    .and_then(|tool| tool.title.as_deref())
            })
    }

    fn accept(
        &mut self,
        engine: &AcpEngine,
        update: &Value,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) -> bool {
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk")
                if update.pointer("/content/type") == Some(&json!("text")) =>
            {
                let Some(chunk) = update.pointer("/content/text").and_then(Value::as_str) else {
                    return true;
                };
                let room = ANSWER_BYTES.saturating_sub(self.answer.len());
                let chunk = &chunk[..chunk.floor_char_boundary(chunk.len().min(room))];
                if chunk.is_empty() {
                    return true;
                }
                let chunk_start = if self.open { self.answer.len() } else { 0 };
                self.answer.push_str(chunk);
                if !self.open {
                    if self.answer.trim().is_empty() {
                        return true;
                    }
                    self.open = true;
                    if !emit(EngineEvent::AssistantUpdate {
                        message: AssistantSnapshot::Wire(engine.assistant(
                            "",
                            StopReason::Stop,
                            None,
                        )),
                        stream_event: Some(json!({"type":"start"})),
                    }) {
                        return false;
                    }
                }
                let chunk = &self.answer[chunk_start..];
                emit(EngineEvent::AssistantUpdate {
                    message: AssistantSnapshot::Wire(engine.assistant(
                        &self.answer,
                        StopReason::Stop,
                        None,
                    )),
                    stream_event: Some(json!({"type":"text_delta","contentIndex":0,"delta":chunk})),
                })
            }
            Some("tool_call" | "tool_call_update") => {
                let Some(native_id) = update["toolCallId"]
                    .as_str()
                    .filter(|id| id.len() <= ID_BYTES)
                else {
                    return true;
                };
                let terminal = match update["status"].as_str() {
                    Some("completed") => Some("completed"),
                    Some("failed") => Some("failed"),
                    _ => None,
                };
                let title = observed_title(update);
                self.last_tool = Some(ObservedTool {
                    native_id: native_id.to_string(),
                    title: title
                        .or_else(|| self.known_title(native_id))
                        .map(str::to_string),
                    terminal,
                });
                if let (Some(tool), Some(title)) = (self.active_tools.get_mut(native_id), title) {
                    tool.title = Some(title.to_string());
                }
                // IDs rendered and keyed in Prime are ours, not external data.
                if update["sessionUpdate"] == "tool_call"
                    && self.active_tools.len() < 128
                    && !self.active_tools.contains_key(native_id)
                {
                    let id = format!("acp-{}", uuid::Uuid::new_v4());
                    self.active_tools.insert(
                        native_id.to_string(),
                        ActiveTool {
                            id: id.clone(),
                            title: title.map(str::to_string),
                        },
                    );
                    let title = title.unwrap_or("ACP tool");
                    if !emit(EngineEvent::ToolExecutionStart {
                        tool_call_id: id,
                        tool_name: "acp".to_string(),
                        args: json!({"title":title}),
                    }) {
                        return false;
                    }
                }
                if let Some((status, ActiveTool { id, .. })) = terminal.and_then(|status| {
                    self.active_tools
                        .remove(native_id)
                        .map(|tool| (status, tool))
                }) {
                    let mut summary = String::new();
                    for text in update["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|item| {
                            item.pointer("/content/text")
                                .or_else(|| item.get("text"))
                                .and_then(Value::as_str)
                        })
                        .filter(|text| !text.is_empty())
                    {
                        if !summary.is_empty() {
                            summary.push('\n');
                        }
                        let remaining = TOOL_RESULT_BYTES - summary.len();
                        summary
                            .push_str(&text[..text.floor_char_boundary(remaining.min(text.len()))]);
                        if text.len() >= remaining {
                            break;
                        }
                    }
                    if summary.is_empty() && !update["rawOutput"].is_null() {
                        let raw = &update["rawOutput"];
                        let encoded;
                        let text = if let Some(text) = raw.as_str() {
                            text
                        } else {
                            encoded = raw.to_string();
                            &encoded
                        };
                        summary.push_str(
                            &text[..text.floor_char_boundary(TOOL_RESULT_BYTES.min(text.len()))],
                        );
                    }
                    let content = if summary.is_empty() {
                        vec![]
                    } else {
                        vec![json!({"type":"text","text":summary})]
                    };
                    return emit(EngineEvent::ToolExecutionEnd {
                        tool_call_id: id,
                        result: json!({"content":content}),
                        is_error: status == "failed",
                    });
                }
                true
            }
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests;
