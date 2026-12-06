//! External child turns over ACP v1. The ordinary worker still owns
//! admission, messages, persistence, notifications, roster and collect.
#[cfg(unix)]
pub(crate) mod parent_bridge;
mod transport;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{bail, ensure, Context, Result};
use pa_types::ai::{StopReason, Usage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::async_safe_runtime::AsyncSafeRuntime;
use crate::engine::{
    AssistantSnapshot, BranchSummaryOutcome, BranchSummaryRequest, CompactionOutcome,
    CompactionRequest, EngineEvent, PromptRequest, SessionEngine, SideQuestionOutcome,
    SideQuestionRequest,
};
use transport::{Connection, PromptEvent};

pub(crate) const DELIVERY_OPERATION: &str = "acp_delivery";
pub(crate) const DELIVERY_UNCERTAIN: &str = "ACP delivery is uncertain after the worker stopped. Prime did not retry it. Check the native conversation or send a fresh instruction here.";

pub(crate) const ROUTE_ENV: &str = "PRIME_AGENT_INTERNAL_ACP_ROUTE";
use pa_types::daemon::launch_env::ACP_COMMANDS_ENV;

fn valid_route(route: &str) -> bool {
    !route.is_empty()
        && route.len() <= 192
        && route.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:@".contains(&byte))
        })
}

fn parse_commands(raw: &str) -> Result<std::collections::BTreeMap<String, Vec<String>>> {
    let commands: std::collections::BTreeMap<String, Vec<String>> = serde_json::from_str(raw)
        .with_context(|| {
            format!("{ACP_COMMANDS_ENV} must be a JSON object mapping routes to argv arrays")
        })?;
    for (route, argv) in &commands {
        ensure!(
            valid_route(route),
            "Invalid ACP route ID {route:?} in {ACP_COMMANDS_ENV}"
        );
        ensure!(
            argv.first().is_some_and(|bin| Path::new(bin).is_absolute())
                && argv.iter().all(|arg| !arg.contains('\0')),
            "ACP route {route:?} in {ACP_COMMANDS_ENV} must have an absolute executable and valid argv"
        );
    }
    Ok(commands)
}

pub(crate) fn configured_commands() -> Result<std::collections::BTreeMap<String, Vec<String>>> {
    match std::env::var(ACP_COMMANDS_ENV) {
        Ok(raw) => parse_commands(&raw),
        Err(std::env::VarError::NotPresent) => Ok(Default::default()),
        Err(error) => Err(error).with_context(|| format!("could not read {ACP_COMMANDS_ENV}")),
    }
}

pub(crate) fn command_for(route: &str) -> Result<Vec<String>> {
    configured_commands()?.remove(route).with_context(|| {
         format!("ACP route {route:?} is not configured. Set {ACP_COMMANDS_ENV} before starting the Prime daemon.")
     })
}

const ANSWER_BYTES: usize = 192 * 1024;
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

pub(crate) const REPLY_PREFIX: &str = "[prime-parent-reply ";
pub(crate) const QUESTION_PREFIX: &str = "[Prime question: ";

pub(crate) fn is_parent_question(message: &str) -> bool {
    message
        .strip_prefix(QUESTION_PREFIX)
        .and_then(|text| text.split_once("]\n"))
        .is_some_and(|(id, _)| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

#[derive(Default)]
struct AskState {
    pending: Option<ParentAsk>,
    // Closing this gate before cancellation prevents new asks in the Stop window.
    open: bool,
}

struct ParentAsk {
    id: String,
    parent: String,
    sent: bool,
    yielded: bool,
}

impl AskState {
    fn take_reply(&mut self, sender: &str, message: &str) -> Option<String> {
        let (id, answer) = message.strip_prefix(REPLY_PREFIX)?.split_once("]\n")?;
        if answer.trim().is_empty()
            || !self
                .pending
                .as_ref()
                .is_some_and(|ask| ask.yielded && ask.parent == sender && ask.id == id)
        {
            return None;
        }
        self.pending.take();
        Some(answer.to_string())
    }
}

struct LiveSession {
    connection: Connection,
    session: String,
    #[cfg(unix)]
    bridge: Option<parent_bridge::ParentBridge>,
}

pub(crate) struct AcpEngine {
    route: String,
    runtime: Result<AsyncSafeRuntime>,
    argv: Result<Vec<String>>,
    file: Mutex<Option<PathBuf>>,
    live: Mutex<Option<LiveSession>>,
    cancel: Mutex<CancellationToken>,
    ask: Mutex<AskState>,
    #[cfg(unix)]
    parent_sender: Option<crate::agent_messaging::LinkAgentMessageController>,
    #[cfg(unix)]
    own_summary: std::sync::Arc<Mutex<Option<Value>>>,
}

impl AcpEngine {
    pub(crate) fn new(route: String) -> Self {
        let argv = command_for(&route);
        Self::with_command(route, argv)
    }

    fn with_command(route: String, argv: Result<Vec<String>>) -> Self {
        Self {
            route,
            runtime: AsyncSafeRuntime::new_current_thread(),
            argv,
            file: Mutex::new(None),
            live: Mutex::new(None),
            cancel: Mutex::new(CancellationToken::new()),
            ask: Mutex::new(AskState::default()),
            #[cfg(unix)]
            parent_sender: None,
            #[cfg(unix)]
            own_summary: Default::default(),
        }
    }

    #[cfg(unix)]
    pub(crate) fn with_parent_sender(
        mut self,
        link: std::sync::Arc<crate::supervisor_link::SupervisorLink>,
        active_session_id: String,
        worker_token: String,
    ) -> Self {
        self.parent_sender = Some(crate::agent_messaging::LinkAgentMessageController::new(
            link,
            active_session_id,
            worker_token,
            std::sync::Arc::clone(&self.own_summary),
            None,
        ));
        self
    }

    async fn connect(&self, cancel: &CancellationToken) -> Result<LiveSession> {
        let argv = self
            .argv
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
            .parent_sender
            .as_ref()
            .map(|_| parent_bridge::ParentBridge::bind(&hello))
            .transpose()?;
        #[cfg(unix)]
        let mcp_servers = bridge
            .as_ref()
            .map(parent_bridge::ParentBridge::server_config)
            .transpose()?
            .into_iter()
            .collect::<Vec<_>>();
        #[cfg(not(unix))]
        let mcp_servers = Vec::<Value>::new();
        let session = if let Some(binding) = saved {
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
            let resumed = connection
                .call(
                    method,
                    json!({
                        "sessionId":binding.session, "cwd":cwd_string, "mcpServers":mcp_servers
                    }),
                    cancel,
                    |_| true,
                )
                .await?;
            if let Some(session_id) = resumed.get("sessionId") {
                ensure!(
                    session_id.as_str() == Some(&binding.session),
                    "ACP returned a different session ID when reopening the saved conversation"
                );
            }
            binding.session
        } else {
            let created = connection
                .call(
                    "session/new",
                    json!({
                        "cwd":cwd_string, "mcpServers":mcp_servers
                    }),
                    cancel,
                    |_| true,
                )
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
            session
        };
        #[cfg(unix)]
        if let Some(bridge) = &bridge {
            connection.parent_permission = bridge.permission(&session);
        }
        Ok(LiveSession {
            connection,
            session,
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
        let mut ask = self.ask.lock().unwrap();
        *ask = AskState::default();
        self.cancel.lock().unwrap().cancel();
    }

    fn waiting_for_parent(&self) -> bool {
        self.ask
            .lock()
            .unwrap()
            .pending
            .as_ref()
            .is_some_and(|ask| ask.yielded)
    }

    fn progress_note(&self) -> Option<String> {
        self.waiting_for_parent()
            .then(|| "Waiting for parent reply".to_string())
    }

    fn run_prompt(
        &self,
        _prompt_index: usize,
        request: PromptRequest,
        aborted: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) {
        let token = CancellationToken::new();
        let already_aborted = aborted();
        let mut message = request.message;
        {
            let mut ask = self.ask.lock().unwrap();
            *self.cancel.lock().unwrap() = token.clone();
            if already_aborted {
                token.cancel();
            }
            let parent_message = request
                .custom_message
                .as_ref()
                .and_then(|row| (row["customType"] == "agent_message").then_some(&row["details"]));
            let tagged = parent_message
                .and_then(|details| details["message"].as_str())
                .filter(|text| text.starts_with(REPLY_PREFIX));
            if let Some(tagged) = tagged {
                let sender = parent_message
                    .and_then(|details| details.pointer("/from/activeSessionId"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if let Some(answer) = (!token.is_cancelled())
                    .then(|| ask.take_reply(sender, tagged))
                    .flatten()
                {
                    message = format!("[answer from parent]\n\n{answer}");
                } else {
                    drop(ask);
                    // The normal queue owns delivery; a stale tagged reply is not a new ACP prompt.
                    if let Some(row) = request.custom_message {
                        emit(EngineEvent::CustomMessage(row));
                    }
                    emit(EngineEvent::Done(Ok(())));
                    return;
                }
            } else if ask.pending.is_some() && parent_message.is_some() {
                drop(ask);
                if let Some(row) = request.custom_message {
                    emit(EngineEvent::CustomMessage(row));
                }
                emit(EngineEvent::Done(Ok(())));
                return;
            } else {
                // A direct operator prompt overrides a wait.
                ask.pending = None;
            }
            ask.open = !token.is_cancelled();
        }
        if aborted() {
            self.abort_in_flight_turn();
        }
        let accepted = request.custom_message.map_or_else(
            || {
                EngineEvent::UserMessage(json!({
                    "role":"user","content":message,"timestamp":crate::util::now_ms()
                }))
            },
            EngineEvent::CustomMessage,
        );
        if !emit(accepted) || token.is_cancelled() {
            self.abort_in_flight_turn();
            emit(EngineEvent::DoneAborted);
            return;
        }
        let mut prompt = vec![json!({"type":"text","text":message})];
        for row in &request.batch {
            prompt.push(json!({"type":"text","text":row.text}));
            if !emit(EngineEvent::UserMessage(json!({
                "role":"user","content":row.text,"timestamp":crate::util::now_ms()
            }))) {
                token.cancel();
            }
        }
        let mut output = TurnOutput::default();
        let result = (|| -> Result<Value> {
            ensure!(
                request.images.is_empty() && request.batch.iter().all(|row| row.images.is_empty()),
                "ACP subagents currently accept text only"
            );
            let runtime = self
                .runtime
                .as_ref()
                .map_err(|err| anyhow::anyhow!("ACP runtime: {err}"))?;
            let mut live = self.live.lock().unwrap();
            let mut session = match live.take() {
                Some(session) => session,
                None => runtime.block_on(self.connect(&token))?,
            };
            let response = runtime.block_on(async {
                // Setup can take long enough for Stop to win. Consult the
                // worker flag as well as the token before attempting dispatch.
                ensure!(!aborted(), "ACP prompt cancelled before dispatch");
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
                            output.declined_permission = Some(match (title, native_id) {
                                (Some(title), _) => format!(" for {title:?}"),
                                (None, Some(id)) => format!(" for ACP tool ID {id:?}"),
                                (None, None) => String::new(),
                            });
                            true
                        }
                    },
                );
                #[cfg(unix)]
                if let (Some(bridge), Some(sender)) = (&session.bridge, &self.parent_sender) {
                    return tokio::select! {
                        biased;
                        result = call => result,
                        result = bridge.serve(sender, &self.ask, &token) => {
                            result?;
                            bail!("ACP parent message bridge stopped unexpectedly");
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
        let yielded = {
            let mut ask = self.ask.lock().unwrap();
            ask.open = false;
            let clean_yield = !stopped
                && !token.is_cancelled()
                && result
                    .as_ref()
                    .is_ok_and(|response| response["stopReason"] == "end_turn")
                && ask.pending.as_ref().is_some_and(|ask| ask.sent);
            if clean_yield {
                ask.pending.as_mut().expect("pending ask checked").yielded = true;
            } else {
                ask.pending = None;
            }
            clean_yield
        };
        let (stop, error) = if token.is_cancelled() || stopped {
            (StopReason::Aborted, None)
        } else {
            match result {
                Ok(response) => match response["stopReason"].as_str() {
                    Some("end_turn") if output.answer.trim().is_empty() => {
                        let base = "ACP agent ended the turn without returning assistant text";
                        let error = if let Some(tool) = &output.declined_permission {
                            format!(
                                "{base}; Prime declined permission{tool} (ACP outcome: cancelled)"
                            )
                        } else {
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
        if yielded {
            emit(EngineEvent::Done(Ok(())));
            return;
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
    declined_permission: Option<String>,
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
    let title = tool["title"]
        .as_str()
        .filter(|title| !title.trim().is_empty())?;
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
                if engine
                    .ask
                    .lock()
                    .unwrap()
                    .pending
                    .as_ref()
                    .is_some_and(|ask| ask.sent)
                {
                    // A successful ask, not the adapter's wording, owns the
                    // outcome. The worker's run-end closes any earlier stream.
                    return true;
                }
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
                    let title = update["title"].as_str().unwrap_or("ACP tool");
                    let title = &title[..title.floor_char_boundary(title.len().min(160))];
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
                    return emit(EngineEvent::ToolExecutionEnd {
                        tool_call_id: id,
                        result: json!({"content":[]}),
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
