//! External child turns over Petal ACP v1. The ordinary worker still owns
//! admission, messages, persistence, notifications, roster and collect.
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
use transport::Connection;

pub(crate) const ROUTE_ENV: &str = "PRIME_AGENT_INTERNAL_PETAL_ROUTE";
const ANSWER_BYTES: usize = 192 * 1024;
const ID_BYTES: usize = 1024;

#[derive(Serialize, Deserialize)]
pub(crate) struct Binding {
    pub(crate) route: String,
    session: String,
}

pub(crate) fn read_binding(path: &Path) -> Result<Option<Binding>> {
    let path = path.with_extension("petal.json");
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("could not read Prime's Petal session binding"),
    };
    let mut bytes = Vec::new();
    file.take(4097).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 4096, "invalid Petal session binding size");
    let binding: Binding =
        serde_json::from_slice(&bytes).context("invalid Petal session binding")?;
    ensure!(
        !binding.session.is_empty() && binding.session.len() <= ID_BYTES,
        "invalid saved Petal session id"
    );
    Ok(Some(binding))
}

fn save_binding(path: &Path, binding: &Binding) -> Result<()> {
    let path = path.with_extension("petal.json");
    let temporary = path.with_extension(format!("petal-{}.tmp", uuid::Uuid::new_v4()));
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
    result.context("could not save Prime's Petal session binding")
}

struct LiveSession {
    connection: Connection,
    session: String,
}

pub(crate) struct PetalEngine {
    route: String,
    runtime: Result<AsyncSafeRuntime>,
    executable: Option<PathBuf>,
    config: Option<PathBuf>,
    file: Mutex<Option<PathBuf>>,
    live: Mutex<Option<LiveSession>>,
    cancel: Mutex<CancellationToken>,
}

impl PetalEngine {
    pub(crate) fn new(route: String) -> Self {
        let executable = pa_core::kernel::rlm_runtime::configured_petal_routes()
            .contains(&route)
            .then(|| std::env::var_os("PRIME_AGENT_PETAL_BIN").map(PathBuf::from))
            .flatten();
        Self {
            route,
            runtime: AsyncSafeRuntime::new_current_thread(),
            executable,
            config: std::env::var_os("PRIME_AGENT_PETAL_CONFIG").map(PathBuf::from),
            file: Mutex::new(None),
            live: Mutex::new(None),
            cancel: Mutex::new(CancellationToken::new()),
        }
    }

    async fn connect(&self, cancel: &CancellationToken) -> Result<LiveSession> {
        let bin = self.executable.as_deref().context(
            "enable the route in PRIME_AGENT_PETAL_ROUTES and set PRIME_AGENT_PETAL_BIN",
        )?;
        let file = self
            .file
            .lock()
            .unwrap()
            .clone()
            .context("Petal child has no Prime session file")?;
        let saved = read_binding(&file)?;
        let cwd = std::env::current_dir()?;
        let cwd_string = cwd
            .to_str()
            .context("Petal requires a UTF-8 working directory")?;
        let mut connection = Connection::start(bin, &self.route, &cwd, self.config.as_deref())?;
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
            "Petal did not negotiate ACP v1"
        );
        let session = if let Some(binding) = saved {
            ensure!(
                binding.route == self.route,
                "saved Petal session uses a different route"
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
                bail!("this Petal adapter cannot resume the saved conversation; spawn a new child explicitly");
            };
            // Prime already has its own display transcript. Do not render the
            // remote replay as new output or replay any old user prompts.
            connection
                .call(
                    method,
                    json!({
                        "sessionId":binding.session, "cwd":cwd_string, "mcpServers":[]
                    }),
                    cancel,
                    |_| true,
                )
                .await?;
            binding.session
        } else {
            let created = connection
                .call(
                    "session/new",
                    json!({
                        "cwd":cwd_string, "mcpServers":[]
                    }),
                    cancel,
                    |_| true,
                )
                .await?;
            let session = created["sessionId"]
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= ID_BYTES)
                .context("Petal returned no usable session id")?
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
        Ok(LiveSession {
            connection,
            session,
        })
    }

    fn assistant(&self, text: &str, stop: StopReason, error: Option<&str>) -> Value {
        json!({
            "role":"assistant", "api":"acp", "provider":"petal", "model":self.route,
            "content":[{"type":"text","text":text}], "usage":Usage::default(),
            "stopReason":stop, "errorMessage":error, "timestamp":crate::util::now_ms()
        })
    }
}

impl SessionEngine for PetalEngine {
    fn creation_model(&self) -> Option<(String, String)> {
        Some(("petal".to_string(), self.route.clone()))
    }

    fn model_identity(&self) -> (Option<String>, Option<String>) {
        (Some("petal".to_string()), Some(self.route.clone()))
    }

    fn model_metadata(&self) -> Option<Value> {
        Some(
            json!({"id":self.route,"provider":"petal","reasoning":false,"name":format!("Petal: {}",self.route)}),
        )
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

    fn run_prompt(
        &self,
        _prompt_index: usize,
        request: PromptRequest,
        aborted: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) {
        let token = CancellationToken::new();
        *self.cancel.lock().unwrap() = token.clone();
        if aborted() {
            token.cancel();
        }
        let accepted = request.custom_message.map_or_else(
            || {
                EngineEvent::UserMessage(json!({
                    "role":"user","content":request.message,"timestamp":crate::util::now_ms()
                }))
            },
            EngineEvent::CustomMessage,
        );
        if !emit(accepted) || token.is_cancelled() {
            emit(EngineEvent::DoneAborted);
            return;
        }
        let mut prompt = vec![json!({"type":"text","text":request.message})];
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
                "Petal subagents currently accept text only"
            );
            let runtime = self
                .runtime
                .as_ref()
                .map_err(|err| anyhow::anyhow!("Petal runtime: {err}"))?;
            let mut live = self.live.lock().unwrap();
            let mut session = match live.take() {
                Some(session) => session,
                None => runtime.block_on(self.connect(&token))?,
            };
            let response = runtime.block_on(session.connection.call(
                "session/prompt",
                json!({"sessionId":session.session, "prompt":prompt}),
                &token,
                |update| output.accept(self, update, emit),
            ));
            if response.is_ok() {
                *live = Some(session);
            } else {
                runtime.block_on(session.connection.close());
            }
            response
        })();
        let (stop, error) = if token.is_cancelled() || aborted() {
            (StopReason::Aborted, None)
        } else {
            match result {
                Ok(response) => match response["stopReason"].as_str() {
                    Some("end_turn") => (StopReason::Stop, None),
                    Some("max_tokens") => (StopReason::Length, None),
                    Some("cancelled") => (StopReason::Aborted, None),
                    Some(reason @ ("refusal" | "max_turn_requests")) => {
                        (StopReason::Error, Some(format!("Petal stopped: {reason}")))
                    }
                    _ => (
                        StopReason::Error,
                        Some("Petal returned an unrecognized stop reason".to_string()),
                    ),
                },
                Err(error) => (StopReason::Error, Some(format!("{error:#}"))),
            }
        };
        for (_, id) in output.active_tools.drain() {
            emit(EngineEvent::ToolExecutionEnd {
                tool_call_id: id,
                result: json!({"content":[]}),
                is_error: true,
            });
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
            error: "Petal children do not support side questions".into(),
        }
    }

    fn run_compaction(
        &self,
        _request: CompactionRequest,
        _signal: &pa_agent::abort::AbortSignal,
    ) -> CompactionOutcome {
        CompactionOutcome::Failed {
            error: "Petal owns external conversation compaction".into(),
        }
    }

    fn run_branch_summary(
        &self,
        _request: BranchSummaryRequest,
        _signal: &pa_agent::abort::AbortSignal,
    ) -> BranchSummaryOutcome {
        BranchSummaryOutcome::Failed {
            error: "Petal owns external conversation branches".into(),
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
    active_tools: HashMap<String, String>,
}

impl TurnOutput {
    fn accept(
        &mut self,
        engine: &PetalEngine,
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
                if !self.open {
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
                self.answer.push_str(chunk);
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
                let status = update["status"].as_str().unwrap_or("pending");
                // IDs rendered and keyed in Prime are ours, not external data.
                if update["sessionUpdate"] == "tool_call"
                    && self.active_tools.len() < 128
                    && !self.active_tools.contains_key(native_id)
                {
                    let id = format!("petal-{}", uuid::Uuid::new_v4());
                    self.active_tools.insert(native_id.to_string(), id.clone());
                    let title = update["title"].as_str().unwrap_or("Petal tool");
                    let title = &title[..title.floor_char_boundary(title.len().min(160))];
                    if !emit(EngineEvent::ToolExecutionStart {
                        tool_call_id: id,
                        tool_name: "petal".to_string(),
                        args: json!({"title":title}),
                    }) {
                        return false;
                    }
                }
                if let Some(id) = matches!(status, "completed" | "failed")
                    .then(|| self.active_tools.remove(native_id))
                    .flatten()
                {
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
