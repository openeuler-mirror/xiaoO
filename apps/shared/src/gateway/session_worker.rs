use crate::builtin_agent_roles::PLAN_AGENT_ID;
use crate::gateway::{
    AppRuntimeFactory, AppRuntimeFactoryError, ResolvedSessionRuntime, SessionRecord,
    SessionRuntimeBuildInput, SessionServiceError,
};
use agent_contracts::backend::OperationBackend;
use agent_contracts::{ChannelFileSender, InteractionHandle, LoopEventSink};
use agent_types::common::ids::AgentId;
use agent_types::events::{LoopEndSummary, ToolResultEvent};
use agent_types::interaction::{InteractionRequest, InteractionResponse};
use agent_types::ReasoningEffort;
use async_trait::async_trait;
use memory::{MemoryManager, MemorySnapshot};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tool::ToolSpecSnapshot;
use xiaoo_api::runtime::{
    LoopStateSnapshot, LoopStopRule, RuntimeInput, RuntimeOutput, RuntimeState,
};

pub(crate) struct SessionWorkerInput {
    pub controlled: bool,
    pub runtime_input: SessionRuntimeBuildInput,
    pub resolved_runtime: ResolvedSessionRuntime,
    pub session: SessionRecord,
    pub agent_id: AgentId,
    pub operation_backend: Arc<dyn OperationBackend>,
    pub user_message: String,
    pub append_user_message: bool,
    pub reasoning_effort: ReasoningEffort,
    pub loop_event_sink_override: Option<Arc<dyn LoopEventSink>>,
    pub interaction_handle_override: Option<Arc<dyn InteractionHandle>>,
    pub channel_file_sender_override: Option<Arc<dyn ChannelFileSender>>,
    pub cancellation_token: Option<CancellationToken>,
    pub command_context: Option<agent_types::chat::CommandContext>,
}

pub(crate) struct SessionWorkerResult {
    pub loop_result: RuntimeOutput,
    pub loop_state: LoopStateSnapshot,
    pub memory_snapshot: MemorySnapshot,
    pub tool_manifest: Arc<[ToolSpecSnapshot]>,
}

pub(crate) struct SessionWorker;

impl SessionWorker {
    pub async fn run(
        mut input: SessionWorkerInput,
    ) -> Result<SessionWorkerResult, SessionServiceError> {
        let is_root_lane = input.agent_id == input.session.runtime.agent_id;
        let mut resolved = input.resolved_runtime;
        if !is_root_lane {
            resolved.bindings.interaction_handle = input.interaction_handle_override.clone();
            resolved.bindings.pending_user_messages = None;
            if let Some(override_sender) = input.channel_file_sender_override.clone() {
                resolved.bindings.channel_file_sender = Some(override_sender);
            }
            resolved.bindings.loop_event_sink = merge_loop_event_sinks(
                resolved.bindings.loop_event_sink.clone(),
                input.loop_event_sink_override.clone(),
            );
        } else {
            // Merge overrides: override takes precedence.
            if let Some(override_handle) = input.interaction_handle_override.clone() {
                resolved.bindings.interaction_handle = Some(override_handle);
            }
            if let Some(override_sender) = input.channel_file_sender_override.clone() {
                resolved.bindings.channel_file_sender = Some(override_sender);
            }
            resolved.bindings.loop_event_sink = merge_loop_event_sinks(
                resolved.bindings.loop_event_sink.clone(),
                input.loop_event_sink_override.clone(),
            );
        }

        // All lane inputs come from one consistent session snapshot. Move
        // them out before constructing the runtime instead of cloning the
        // session and reading each field again under separate locks.
        let session_id = input.session.session_id.clone();
        let (previous, memory, manifest) = if is_root_lane {
            (
                input.session.loop_state.take(),
                input.session.memory_snapshot.take(),
                input.session.runtime.tool_manifest.take(),
            )
        } else {
            let lane = input
                .session
                .agents
                .get_mut(&input.agent_id.0)
                .ok_or_else(|| SessionServiceError::CoreRun {
                    message: format!("missing lane state for agent '{}'", input.agent_id),
                })?;
            (
                lane.loop_state.take(),
                lane.memory_snapshot.take(),
                lane.tool_manifest.take(),
            )
        };
        let cancel = input.cancellation_token.clone().unwrap_or_default();
        // Root lanes with an external cancel token wrap their interaction
        // handle so a parked `ask` (e.g. the bash tool blocked on a
        // dyn-sandbox AUTH_REQ permission prompt, or `ask_user_question`)
        // unparks the moment the turn is cancelled. Without this, the agent
        // loop sits inside `InteractionHandle::ask` — which never observes
        // the cancel token — so an Esc-cancelled turn only reached
        // `decide()` (and the `cancelled` session outcome) after the
        // interaction timed out (default 600 s) or never at all.
        if is_root_lane {
            if let (Some(handle), Some(turn_cancel)) = (
                resolved.bindings.interaction_handle.clone(),
                input.cancellation_token.clone(),
            ) {
                resolved.bindings.interaction_handle = Some(Arc::new(
                    CancelAwareInteractionHandle::new(handle, turn_cancel),
                ));
            }
        }
        let mut loop_state = previous
            .map(|snapshot| RuntimeState::from_snapshot(snapshot, cancel.clone()))
            .unwrap_or_else(|| RuntimeState::new_with_cancel(session_id.clone(), cancel));

        // Share message storage with runtime_view
        let messages = loop_state.messages_arc();
        let assembly = AppRuntimeFactory::build(
            &resolved,
            &input.session,
            messages,
            manifest,
            input.operation_backend.clone(),
            input.cancellation_token.clone(),
            input.controlled,
        )
        .await?;
        drop(input.session);
        let tool_manifest = assembly.tool_manifest.clone();

        let memory_manager = match memory {
            Some(snapshot) => MemoryManager::from_snapshot(snapshot),
            None => {
                let memory_session_id = if is_root_lane {
                    session_id.clone()
                } else {
                    input.agent_id.0.clone()
                };
                MemoryManager::new(memory_session_id, current_time_ms()).map_err(|error| {
                    SessionServiceError::Memory {
                        message: error.to_string(),
                    }
                })?
            }
        };

        let mut loop_input = RuntimeInput::new(input.user_message)
            .with_agent_id(input.agent_id.clone())
            .with_visible_tools(assembly.visible_tools.clone())
            .with_reasoning_effort(input.reasoning_effort);
        if !input.append_user_message {
            loop_input = loop_input.resume_without_user_message();
        }
        if is_root_lane {
            loop_input.checkpoint_driver = resolved.bindings.checkpoint_driver.clone();
        }
        loop_input.command_context = input.command_context.clone();
        if input.runtime_input.entry.runtime_profile_id.as_deref() == Some(PLAN_AGENT_ID) {
            loop_input = loop_input.with_stop_rules([LoopStopRule::AfterSuccessfulTool {
                tool_name: "todo_write".to_string(),
            }]);
        }
        if let Some(loop_event_sink) = resolved.bindings.loop_event_sink.clone() {
            loop_input = loop_input.with_event_sink(loop_event_sink);
        }
        if let Some(runtime_view) = assembly.runtime_view.clone() {
            loop_input = loop_input.with_runtime_view(runtime_view);
        }
        if let Some(pending_user_messages) = resolved.bindings.pending_user_messages.clone() {
            loop_input = loop_input.with_pending_user_messages(pending_user_messages);
        }

        let loop_result = assembly.runtime.run(&mut loop_state, loop_input).await;
        let shutdown_result = assembly.shutdown().await;
        // Success, suspension and failure all publish exactly the same history
        // in the loop and memory snapshots. Drop the mutable loop before returning.
        let snapshot = loop_state.into_snapshot();
        let memory_snapshot =
            memory_manager.into_synced_snapshot(Arc::clone(&snapshot.messages), current_time_ms());

        let loop_result = match loop_result {
            Ok(loop_result) => loop_result,
            Err(error) => {
                tracing::warn!(
                    session_id = %session_id,
                    agent_id = %input.agent_id,
                    error = %error,
                    messages_count = snapshot.messages.len(),
                    "agent loop failed, preserving partial state for recovery"
                );

                if let Err(shutdown_error) = shutdown_result {
                    tracing::warn!(
                        session_id = %session_id,
                        agent_id = %input.agent_id,
                        shutdown_error = %shutdown_error,
                        "runtime shutdown failed after loop error"
                    );
                }

                return Err(SessionServiceError::CoreRunWithState {
                    message: error.to_string(),
                    partial_loop_state: Box::new(snapshot),
                    partial_memory_snapshot: Box::new(memory_snapshot),
                    tool_manifest,
                });
            }
        };

        if let Err(error) = shutdown_result {
            tracing::warn!(
                session_id = %session_id,
                agent_id = %input.agent_id,
                shutdown_error = %error,
                messages_count = snapshot.messages.len(),
                "runtime shutdown failed after successful loop, preserving state for recovery"
            );
            // The agent loop already completed successfully, so the loop state
            // contains the full message history for this turn. Return it as
            // `CoreRunWithState` (instead of the stateless `RuntimeShutdown`)
            // so `run_root_turn`'s error handler persists it — otherwise the
            // next turn loses all context.
            return Err(SessionServiceError::CoreRunWithState {
                message: format!("runtime shutdown failed: {error}"),
                partial_loop_state: Box::new(snapshot),
                partial_memory_snapshot: Box::new(memory_snapshot),
                tool_manifest,
            });
        }

        Ok(SessionWorkerResult {
            loop_result,
            loop_state: snapshot,
            memory_snapshot,
            tool_manifest,
        })
    }
}

#[derive(Clone)]
struct FanoutLoopEventSink {
    sinks: Vec<Arc<dyn LoopEventSink>>,
}

impl LoopEventSink for FanoutLoopEventSink {
    fn on_turn_start(&self, agent_id: &AgentId, turn: u32) {
        for sink in &self.sinks {
            sink.on_turn_start(agent_id, turn);
        }
    }

    fn on_assistant_message(&self, agent_id: &AgentId, text: &str) {
        for sink in &self.sinks {
            sink.on_assistant_message(agent_id, text);
        }
    }

    fn on_assistant_reasoning(&self, agent_id: &AgentId, text: &str) {
        for sink in &self.sinks {
            sink.on_assistant_reasoning(agent_id, text);
        }
    }

    fn on_tool_result(&self, agent_id: &AgentId, event: &ToolResultEvent) {
        for sink in &self.sinks {
            sink.on_tool_result(agent_id, event);
        }
    }

    fn on_loop_end(&self, agent_id: &AgentId, summary: &LoopEndSummary) {
        for sink in &self.sinks {
            sink.on_loop_end(agent_id, summary);
        }
    }
}

pub(crate) fn merge_loop_event_sinks(
    primary: Option<Arc<dyn LoopEventSink>>,
    secondary: Option<Arc<dyn LoopEventSink>>,
) -> Option<Arc<dyn LoopEventSink>> {
    match (primary, secondary) {
        (None, None) => None,
        (Some(sink), None) | (None, Some(sink)) => Some(sink),
        (Some(primary), Some(secondary)) => Some(Arc::new(FanoutLoopEventSink {
            sinks: vec![primary, secondary],
        })),
    }
}

/// Turn-cancellation-aware decorator around an [`InteractionHandle`].
///
/// The agent loop only observes its cancel token at `llm_call` entry and in
/// `decide()`; tool execution futures (including a bash command parked on a
/// sandbox permission prompt via `ask`) never see it. Wrapping the root
/// lane's interaction handle makes any in-flight `ask` resolve as soon as
/// the turn's cancel token fires: the pending entry is released via
/// `abort_pending` and a deny-style response is returned so the tool call
/// finishes, letting the loop reach `decide()` and terminate with
/// `AgentOutcome::Cancelled` promptly.
struct CancelAwareInteractionHandle {
    inner: Arc<dyn InteractionHandle>,
    cancel: CancellationToken,
}

impl CancelAwareInteractionHandle {
    fn new(inner: Arc<dyn InteractionHandle>, cancel: CancellationToken) -> Self {
        Self { inner, cancel }
    }
}

#[async_trait]
impl InteractionHandle for CancelAwareInteractionHandle {
    async fn ask(&self, request: &InteractionRequest) -> InteractionResponse {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => {
                // Drop-then-abort mirrors the supervisor's subagent
                // interaction timeout path: `inner.ask` is cancelled by the
                // `select!`, and any external pending state it registered
                // (e.g. an SSE interaction store entry) is released so a
                // late user reply is not swallowed by a stale entry.
                self.inner.abort_pending(request).await;
                InteractionResponse::unanswered(request)
            }
            response = self.inner.ask(request) => response,
        }
    }

    fn has_builtin_timeout(&self) -> bool {
        self.inner.has_builtin_timeout()
    }

    async fn abort_pending(&self, request: &InteractionRequest) {
        self.inner.abort_pending(request).await;
    }
}

impl From<AppRuntimeFactoryError> for SessionServiceError {
    fn from(value: AppRuntimeFactoryError) -> Self {
        Self::RuntimeBuild {
            message: value.to_string(),
        }
    }
}

fn current_time_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
#[path = "../../../../tests/unit/shared/gateway/session_worker_test.rs"]
mod tests;
