use futures_util::StreamExt;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

use xiaoo_api::chat::AgentId;
use xiaoo_api::interaction::{InteractionRequest, InteractionResponse};
use xiaoo_shared::plan::{SpawnSubagentMetadata, TodoSnapshotItem, TodoSnapshotUpdate};

use crate::app_state::{sandbox_display_name, AppState};
use crate::chat::{Message, ToolExecutionStatus, ToolExecutionUpdate};
use crate::interaction_prompt::UserPromptResult;
use crate::remote_sessions_service::record_remote_session;
use crate::session_gateway::SessionTurnUpdate;
use xiaoo_shared::config_identity::ConfigFileIdentity;
use xiaoo_shared::daemon_protocol::response::GatewayHealthResponse;
use xiaoo_shared::gateway::{
    RuntimeCancelRequest, RuntimeCloseRequest, RuntimeDetachRequest, RuntimeHeartbeatRequest,
    RuntimeInteractionRequest, RuntimeOpenRequest, RuntimeTurnRequest, TurnOutcome,
    RUNTIME_CONFLICT_KIND,
};

// TUI-side HTTP timeouts live in `crate::gateway_api::http_timeouts` so the
// shared crate does not carry TUI-only configuration.
use crate::gateway_api::http_timeouts::{
    EXIT_RPC_TIMEOUT, HEARTBEAT_RPC_TIMEOUT, OPEN_RPC_TIMEOUT, POST_JSON_SAFETY_TIMEOUT,
};

use super::interaction_convert::{build_prompt_request, map_response};
use super::runtime::GatewayRuntime;

/// Outcomes of a periodic `/runtimes/heartbeat` call from the TUI.
#[derive(Debug)]
pub enum HeartbeatError {
    /// Another TUI holds the lease. When `stale == Some(true)` the recorded
    /// holder is itself presumed dead and the caller may reclaim via
    /// `open_remote_session_with_record` instead of flagging a takeover.
    /// `stale` is `None` on parse failure (treated as `Some(false)` so a
    /// parse regression never widens the reclaim bypass).
    TakenOver { detail: String, stale: Option<bool> },
    /// Transient transport failure (network down, daemon restart, 5xx). The
    /// App ignores these — the next tick retries. A long outage eventually
    /// resolves as `TakenOver` (lease expired + acquired) or recovery.
    Network(String),
}

#[derive(Clone, Debug)]
pub struct RemoteRuntimeConfig {
    pub base_url: String,
    pub bearer_token_env: Option<String>,
}

/// SSE event consumed by the TUI from `/api/v1/runtimes/input`.
///
/// Wire-contract mirror of the daemon's `SseStreamEvent`. Two other models
/// track the same wire format: `RuntimeSseEvent` in
/// `crates/protocol/src/sse.rs` (protocol-crate consumers) and the daemon's
/// own serializer (separate repository). Any field/event change must be
/// kept in sync across all three; unknown fields and unknown event types
/// are tolerated so older TUIs keep working against newer daemons.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RemoteSseEvent {
    TurnStart {
        agent_id: String,
        turn: u32,
    },
    TextDelta {
        #[serde(default)]
        agent_id: Option<String>,
        delta: String,
        snapshot: String,
    },
    ThinkingDelta {
        #[serde(default)]
        agent_id: Option<String>,
        delta: String,
        snapshot: String,
    },
    ToolResult {
        #[serde(default)]
        agent_id: Option<String>,
        call_id: String,
        tool_name: String,
        output_preview: String,
        is_error: bool,
        /// Args JSON preview for tool card rendering; `#[serde(default)]`
        /// keeps backward compat with older daemons that omitted it.
        #[serde(default)]
        args_preview: String,
    },
    /// Per-call file change delta precomputed by the daemon. The TUI applies
    /// it directly to its session-diff tracker via `apply_remote_delta`,
    /// mirroring what the local-mode computation would have produced.
    ToolFileChange {
        call_id: String,
        file_path: String,
        additions: u32,
        deletions: u32,
    },
    /// Plan snapshot precomputed by the daemon from the `todo_write` tool's
    /// args. The TUI applies it directly to `state.plan_state`, mirroring
    /// what the local-mode `todo_snapshot_from_tool_args` would produce.
    PlanUpdate {
        title: String,
        items: Vec<TodoSnapshotItem>,
    },
    /// Subagent lane metadata precomputed by the daemon from the
    /// `spawn_subagent` tool's args + output. The TUI creates/updates the
    /// subagent lane directly, mirroring what the local-mode
    /// `parse_spawn_subagent_metadata_from_args` would produce.
    SubagentSpawn {
        agent_id: String,
        parent_agent_id: Option<String>,
        title: String,
        description: String,
        task_goal: String,
    },
    /// Tool-lifecycle event forwarded by the daemon. `agent_id` routes
    /// the update to the root message list or a subagent lane.
    ToolCall {
        agent_id: String,
        call_id: String,
        tool_name: String,
        #[serde(default)]
        args_preview: String,
        status: ToolCallStatus,
        #[serde(default)]
        detail: String,
    },
    /// Per-agent loop-end marker so the TUI clears `is_running` on the
    /// matching lane. Daemons may attach summary fields
    /// (`turn_count` / `total_tokens` / `stop_reason`) to the wire payload;
    /// they are unknown fields here and silently ignored (the TUI reads the
    /// summary via its own `loop_summary` sink instead).
    LoopEnd {
        agent_id: String,
    },
    InteractionRequested {
        request: InteractionRequest,
    },
    Done {
        #[allow(dead_code)]
        reply: String,
        #[allow(dead_code)]
        raw_reply: String,
        #[allow(dead_code)]
        conversation_id: String,
        #[serde(rename = "runtime_id", alias = "session_id")]
        #[allow(dead_code)]
        session_id: String,
        #[allow(dead_code)]
        turn_count: u32,
        total_tokens: usize,
        prompt_tokens: u64,
        /// Absent on older daemons — treated as fresh.
        #[serde(default)]
        prompt_tokens_stale: bool,
        completion_tokens: u64,
        #[serde(default)]
        reasoning_tokens: u64,
        #[serde(default)]
        cached_tokens: u64,
        estimated_input_tokens: u64,
        messages: Vec<xiaoo_api::chat::ChatMessage>,
        /// Root turn's terminal kind; empty on old daemons.
        #[serde(default)]
        turn_outcome: String,
        #[serde(default)]
        actions: Vec<xiaoo_api::chat::HookAction>,
    },
    Error {
        error: String,
    },
    Cancelled {
        #[serde(rename = "runtime_id", alias = "session_id")]
        session_id: String,
    },
    /// Catch-all for unknown event types (e.g. from a newer daemon).
    /// `parse_sse_frame` logs and skips these; `#[serde(other)]` keeps
    /// the catch-all in sync with new variants automatically.
    #[serde(other)]
    Unknown,
}

/// Wire-format mirror of the daemon-side `ToolCallStatus`. Kept
/// independent so the TUI does not depend on the daemon binary.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ToolCallStatus {
    Running,
    Completed,
    Failed,
    Denied,
}

const REMOTE_TOOL_COMPLETED: &str = "remote tool completed";
const REMOTE_TOOL_FAILED: &str = "remote tool failed";
const REMOTE_TOOL_DENIED: &str = "denied by policy";
const REMOTE_DEFAULT_AGENT_ID: &str = "cli-agent";

impl GatewayRuntime {
    pub fn configure_remote(
        &mut self,
        state: &mut AppState,
        base_url: String,
        bearer_token_env: Option<String>,
    ) {
        let base_url = normalize_base_url(&base_url);
        self.remote = Some(RemoteRuntimeConfig {
            base_url: base_url.clone(),
            bearer_token_env,
        });
        self.remote_session_open = false;
        // New session gets a fresh attach lease; clear any stale takeover
        // flag so the first submission after `/remote <url>` is not rejected.
        state.session_taken_over = false;
        // The workspace pin belongs to a previous connection's session;
        // nothing is open yet, so drop it (the pin-less fallback shows the
        // local cwd).
        state.remote_workspace_root = None;
        state
            .status_panel
            .set_backend(format!("Remote: {base_url}"));
        state.status_panel.set_remote_workspace(&base_url);
        // The remote SSE protocol does not yet publish RAM-A health. Do not
        // imply that memory is disabled merely because this TUI cannot see it.
        state.status_panel.memory_status = crate::status_panel::MemoryStatus::Unknown;
    }

    pub async fn connect_remote(
        &mut self,
        state: &mut AppState,
        base_url: String,
        bearer_token_env: Option<String>,
    ) -> Result<String, String> {
        let base_url = normalize_base_url(&base_url);
        self.check_remote_config_match(state, &base_url, bearer_token_env.as_deref())
            .await?;
        self.configure_remote(state, base_url.clone(), bearer_token_env);
        Ok(format!("Remote connected: {base_url}"))
    }

    /// Entry guard for remote mode: health check plus the same-config
    /// comparison. The session-switch path (`apply_remote_session_switch`)
    /// can enter remote mode without [`Self::connect_remote`], so it calls
    /// this first; on rejection the local state stays untouched.
    pub async fn check_remote_config_match(
        &self,
        state: &AppState,
        base_url: &str,
        bearer_token_env: Option<&str>,
    ) -> Result<(), String> {
        let base_url = normalize_base_url(base_url);
        let token = resolve_bearer_token(bearer_token_env)?;
        let health_body = self.remote_health_body(&base_url, token.as_deref()).await?;
        verify_remote_config_match(
            state.config_identity.as_ref(),
            &state.config_path,
            &health_body,
        )
    }

    /// GET `{base_url}/api/v1/health`, mapping transport failures,
    /// non-2xx statuses, and body-read failures to `Err`. Read failures
    /// must keep their own message: an empty-body fallback would make
    /// `verify_remote_config_match` misreport a timeout or read error
    /// as an unparsable (rejected) health response.
    async fn remote_health_body(
        &self,
        base_url: &str,
        token: Option<&str>,
    ) -> Result<String, String> {
        let mut request = self.http_client.get(format!("{base_url}/api/v1/health"));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request
            .send()
            .await
            .map_err(|error| format!("remote health check failed: {error}"))?;
        if !response.status().is_success() {
            return Err(format!(
                "remote health check failed: HTTP {}",
                response.status()
            ));
        }
        read_response_text_strict(response)
            .await
            .map_err(|error| format!("remote health check failed: {error}"))
    }

    pub async fn disconnect_remote(&mut self, state: &mut AppState) -> Result<(), String> {
        // Detach this TUI's lease before clearing local state, so the daemon
        // doesn't keep the session "held by us" for the 45 s staleness window
        // (which would block another TUI's `/sessions` pickup meanwhile).
        if self.remote.is_some() && self.remote_session_open {
            let session_id = state.session_id.clone();
            self.detach_remote_session_bounded(&session_id, "disconnect_remote")
                .await;
        }
        self.remote = None;
        self.remote_session_open = false;
        // Takeover flag and workspace pin belong to the abandoned remote
        // session; clear both so local mode works after `/remote off`.
        state.session_taken_over = false;
        state.remote_workspace_root = None;
        state
            .status_panel
            .set_backend(sandbox_display_name(&state.agent_config.operation_backend));
        state.sync_workspace_display();
        state.status_panel.memory_status = self.session_gateway.current_memory_status();
        Ok(())
    }

    pub async fn remote_status(&self, state: &AppState) -> String {
        let Some(remote) = self.remote.as_ref() else {
            return format!(
                "Backend: {}",
                sandbox_display_name(&state.agent_config.operation_backend)
            );
        };

        let token = match resolve_bearer_token(remote.bearer_token_env.as_deref()) {
            Ok(token) => token,
            Err(error) => return format!("Backend: Remote {}\nHealth: {error}", remote.base_url),
        };
        let client = self.http_client.clone();
        let mut request = client.get(format!("{}/api/v1/health", remote.base_url));
        if let Some(token) = token.as_ref() {
            request = request.bearer_auth(token);
        }
        let health = match request.send().await {
            Ok(response) if response.status().is_success() => "ok".to_string(),
            Ok(response) => format!("HTTP {}", response.status()),
            Err(error) => error.to_string(),
        };
        format!(
            "Backend: Remote {}\nSession: {}\nSession open: {}\nHealth: {}",
            remote.base_url, state.session_id, self.remote_session_open, health
        )
    }

    pub fn remote_base_url(&self) -> Option<&str> {
        self.remote.as_ref().map(|remote| remote.base_url.as_str())
    }

    /// Whether `base_url` is the daemon this runtime is configured for
    /// (normalized, so session-record noise cannot defeat the comparison).
    pub fn connected_to(&self, base_url: &str) -> bool {
        let normalized = normalize_base_url(base_url);
        self.remote_base_url() == Some(normalized.as_str())
    }

    pub(super) async fn start_remote_turn(
        &mut self,
        state: &mut AppState,
        prompt: String,
        append_user_message: bool,
        command_context: Option<xiaoo_api::chat::CommandContext>,
        chain_depth: usize,
    ) -> Result<(), String> {
        let remote = self
            .remote
            .clone()
            .ok_or_else(|| "remote backend is not configured".to_string())?;
        let token = resolve_bearer_token(remote.bearer_token_env.as_deref())?;
        let client = self.http_client.clone();
        let client_id = self.client_id.clone();

        if !self.remote_session_open {
            let workspace_hint = remote_open_workspace_hint(state);
            let hinted = workspace_hint.is_some();
            let open_request = self.remote_session_open_request(state, workspace_hint)?;
            let record =
                match post_open_request(&client, &remote, token.as_deref(), &open_request).await {
                    Ok(record) => record,
                    // Retry only when a cwd hint was actually offered: without
                    // one the request is already restore-shaped, and the 409
                    // (skills / manifest conflict, or a workspace mismatch
                    // another client caused) is deterministic — an identical
                    // re-send would just re-fail after another open timeout.
                    Err(RemoteOpenError::BootstrapConflict(error)) if hinted => {
                        // `remote_session_open == false` does not imply a new
                        // session: a `/sessions` switch whose first open timed
                        // out also lands here. Retry once with restore
                        // semantics so the daemon keeps the session's own
                        // binding instead of rejecting the cwd hint forever.
                        tracing::warn!(
                            session_id = %state.session_id,
                            error = %error,
                            "workspace-hinted open hit an already-bound session; \
                             retrying without a workspace hint"
                        );
                        let restore_request = self.remote_session_open_request(state, None)?;
                        post_open_request(&client, &remote, token.as_deref(), &restore_request)
                            .await
                            .map_err(|error| error.to_string())?
                    }
                    Err(error) => return Err(error.to_string()),
                };
            self.remote_session_open = true;
            state.bind_remote_workspace(record.runtime.workspace_root);
        }

        let turn_request =
            self.remote_turn_request(state, prompt.clone(), command_context, chain_depth)?;

        state.chat_state.stick_to_bottom = true;
        // Remote dispatches synchronously from the event loop — write directly.
        if let Ok(mut turn_clock) = self.turn_clock.lock() {
            turn_clock.set_dispatch(std::time::Instant::now());
        }
        self.first_token_latency_recorded = false;
        if append_user_message {
            state.chat_state.messages.push(Message::user(prompt));
            state.chat_state.input.reset();
        }
        let _ = record_remote_session(
            &state.session_id,
            &remote.base_url,
            remote.bearer_token_env.clone(),
            state
                .chat_state
                .messages
                .iter()
                .find(|message| message.role == crate::chat::MessageRole::User)
                .map(|message| message.content.as_str()),
        );
        state.chat_state.is_loading = true;
        state
            .chat_state
            .messages
            .push(Message::assistant_streaming());
        self.stream_message_index = Some(state.chat_state.messages.len().saturating_sub(1));
        self.stream_reveal_buffer.clear();
        self.pending_stream_done = None;
        // A previous turn may still be draining after an Esc cancel; its
        // receiver is replaced below, so make sure the new turn's updates
        // are processed normally (not swallowed by the drain guard).
        self.draining_after_cancel = false;

        let (updates_tx, updates_rx) = unbounded_channel();
        let (interaction_tx, interaction_rx) = unbounded_channel();
        self.interaction_reply_tx = Some(interaction_tx);
        self.stream_rx = Some(updates_rx);

        tokio::spawn(async move {
            run_remote_stream(
                client,
                remote,
                token,
                client_id,
                turn_request,
                updates_tx,
                interaction_rx,
            )
            .await;
        });

        Ok(())
    }

    /// `POST /api/v1/runtimes/close` — destroy the session on the daemon.
    /// Returns `Err` on transport / non-2xx so the caller can surface the
    /// failure instead of falsely reporting success. `remote_session_open`
    /// is only cleared on success: on failure the daemon may still hold the
    /// session (and our lease on it), so a subsequent `disconnect_remote`
    /// still needs to detach.
    pub async fn close_remote_session(
        &mut self,
        state: &mut AppState,
        session_id: &str,
    ) -> Result<(), String> {
        let Some(remote) = self.remote.clone() else {
            return Ok(());
        };
        let Ok(token) = resolve_bearer_token(remote.bearer_token_env.as_deref()) else {
            return Ok(());
        };
        let client = self.http_client.clone();
        let result = post_json(
            &client,
            &remote,
            token.as_deref(),
            "/api/v1/runtimes/close",
            &RuntimeCloseRequest {
                session_id: session_id.to_string(),
                client_id: Some(self.client_id.clone()),
            },
        )
        .await;
        if result.is_ok() {
            self.remote_session_open = false;
            // The session and its bound workspace are gone; drop the pin
            // and show the placeholder again.
            state.remote_workspace_root = None;
            state.status_panel.set_remote_workspace(&remote.base_url);
        }
        result.map_err(|error| error.to_string())
    }

    /// `POST /api/v1/runtimes/detach` — release this TUI's attach lease on
    /// `session_id` without destroying the session or its backend (used by
    /// exit / `/new` / `/remote off`). Awaits the HTTP call so callers'
    /// `tokio::time::timeout` wrappers bound the wait; errors surface as
    /// `String` but never block shutdown (callers log and continue).
    pub async fn detach_remote_session(&self, session_id: &str) -> Result<(), String> {
        let Some(remote) = self.remote.clone() else {
            return Ok(());
        };
        let Ok(token) = resolve_bearer_token(remote.bearer_token_env.as_deref()) else {
            return Ok(());
        };
        let client = self.http_client.clone();
        let session_id = session_id.to_string();
        post_json(
            &client,
            &remote,
            token.as_deref(),
            "/api/v1/runtimes/detach",
            &RuntimeDetachRequest {
                session_id,
                client_id: Some(self.client_id.clone()),
            },
        )
        .await
        .map_err(|error| error.to_string())
    }

    /// Detach bounded by [`EXIT_RPC_TIMEOUT`] so an unreachable daemon cannot
    /// freeze the TUI event loop. Errors are logged (with `context` to identify
    /// the caller path) and swallowed — every caller treats detach as
    /// best-effort.
    pub(crate) async fn detach_remote_session_bounded(&self, session_id: &str, context: &str) {
        match tokio::time::timeout(EXIT_RPC_TIMEOUT, self.detach_remote_session(session_id)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(error = %error, context = %context, "remote session detach failed");
            }
            Err(_) => {
                tracing::warn!(
                    context = %context,
                    timeout = ?EXIT_RPC_TIMEOUT,
                    "remote session detach timed out"
                );
            }
        }
    }

    /// `POST /api/v1/runtimes/heartbeat` — renew this TUI's attach lease,
    /// called every 15 s by the App's event loop. Returns `Ok(())` while the
    /// caller is still the holder, or `Err(TakenOver)` when the daemon reports
    /// another TUI holds the lease (the App then sets
    /// `state.session_taken_over = true` and refuses further submissions).
    pub async fn heartbeat_remote_session(&self, session_id: &str) -> Result<(), HeartbeatError> {
        let Some(remote) = self.remote.as_ref() else {
            return Ok(());
        };
        let token = resolve_bearer_token(remote.bearer_token_env.as_deref())
            .map_err(HeartbeatError::Network)?;
        let client = self.http_client.clone();
        let url = format!("{}/api/v1/runtimes/heartbeat", remote.base_url);
        let mut request = client.post(url).json(&RuntimeHeartbeatRequest {
            session_id: session_id.to_string(),
            client_id: Some(self.client_id.clone()),
            client_pid: Some(std::process::id()),
            client_hostname: self.client_hostname.clone(),
        });
        if let Some(token) = token.as_deref() {
            request = request.bearer_auth(token);
        }
        // Bound send by 3 s so an unreachable daemon cannot freeze the
        // event loop; the 15 s interval leaves a comfortable retry budget.
        let response = match tokio::time::timeout(HEARTBEAT_RPC_TIMEOUT, request.send()).await {
            Ok(Ok(response)) => response,
            Ok(Err(e)) => return Err(HeartbeatError::Network(e.to_string())),
            Err(_) => {
                return Err(HeartbeatError::Network(format!(
                    "heartbeat timed out after {HEARTBEAT_RPC_TIMEOUT:?}"
                )));
            }
        };
        if response.status() == StatusCode::NO_CONTENT {
            return Ok(());
        }
        if response.status() == StatusCode::CONFLICT {
            // Daemon says another TUI holds the lease. Parse the same 409
            // body shape as `/runtimes/open` so we can surface `stale`: a
            // stale lease means the recorded holder is presumed dead and the
            // caller may reclaim via `open_remote_session_with_record`.
            let body = read_response_text_bounded(response).await;
            let parsed = parse_session_attached_body(&body);
            let detail = format_remote_attached_error(&parsed);
            tracing::warn!(
                session_id = %session_id,
                status = %StatusCode::CONFLICT,
                stale = ?parsed.stale,
                holder_client_id = ?parsed.holder_client_id,
                "heartbeat rejected: session taken over by another client"
            );
            return Err(HeartbeatError::TakenOver {
                detail,
                stale: parsed.stale,
            });
        }
        let status = response.status();
        let body = read_response_text_bounded(response).await;
        tracing::warn!(
            session_id = %session_id,
            status = %status,
            body = %body,
            "heartbeat failed with non-2xx, non-409 status"
        );
        Err(HeartbeatError::Network(format!("HTTP {status} {body}")))
    }

    /// Calls `/api/v1/runtimes/open` for the current `state.session_id` and
    /// returns the parsed `SessionRecord`. Idempotent on the daemon side:
    /// if the session already exists, the daemon returns it (with messages
    /// intact) so the TUI can restore context after a switch. Sets
    /// `remote_session_open = true` on success.
    ///
    /// The open request never names a workspace: an existing session keeps
    /// its daemon-bound root (the client-cwd hint is reserved for the
    /// new-session open in `start_remote_turn`).
    ///
    /// On 409 (`SessionAttachedByAnotherClient`) the error string carries a
    /// user-readable hint; the caller decides whether to auto-retry (stale
    /// lease → safe to take over) or surface the error.
    pub async fn open_remote_session_with_record(
        &mut self,
        state: &mut crate::app_state::AppState,
    ) -> Result<crate::gateway::SessionRecord, String> {
        let remote = self
            .remote
            .clone()
            .ok_or_else(|| "remote backend is not configured".to_string())?;
        let token = resolve_bearer_token(remote.bearer_token_env.as_deref())?;
        let client = self.http_client.clone();
        let open_request = self.remote_session_open_request(state, None)?;
        let record = post_open_request(&client, &remote, token.as_deref(), &open_request)
            .await
            .map_err(|error| error.to_string())?;
        self.remote_session_open = true;
        Ok(record)
    }

    pub fn cancel_remote_turn(&self, session_id: String) {
        let Some(remote) = self.remote.clone() else {
            return;
        };
        let Ok(token) = resolve_bearer_token(remote.bearer_token_env.as_deref()) else {
            return;
        };
        let client = self.http_client.clone();
        let client_id = self.client_id.clone();
        tokio::spawn(async move {
            // The cancel RPC is the ONLY signal that reaches the daemon-side
            // agent loop (the local token clone is meaningless in remote
            // mode), and the TUI already renders the turn as cancelled the
            // moment Esc is pressed — so a lost/delayed POST silently turns
            // the session outcome into "complete". Retry transient failures
            // (transport errors, 5xx, 429); a definitive 4xx rejection is
            // logged and surfaced, never retried.
            let mut attempt = 1u32;
            loop {
                let result = post_json(
                    &client,
                    &remote,
                    token.as_deref(),
                    "/api/v1/runtimes/cancel",
                    &RuntimeCancelRequest {
                        session_id: session_id.clone(),
                        client_id: Some(client_id.clone()),
                    },
                )
                .await;
                match result {
                    Ok(()) => return,
                    Err(error) => {
                        if attempt >= CANCEL_RPC_MAX_ATTEMPTS || is_permanent_rpc_error(&error) {
                            tracing::warn!(
                                session_id = %session_id,
                                attempt,
                                error = %error,
                                "cancel turn RPC failed; daemon-side turn may complete instead of cancelling"
                            );
                            return;
                        }
                        tracing::debug!(
                            session_id = %session_id,
                            attempt,
                            error = %error,
                            "cancel turn RPC failed with a transient error; retrying"
                        );
                        attempt += 1;
                        tokio::time::sleep(CANCEL_RPC_RETRY_DELAY).await;
                    }
                }
            }
        });
    }

    /// Build an open request; `workspace` is the hint for a *new* session —
    /// `None` keeps an existing session's daemon-side binding.
    fn remote_session_open_request(
        &self,
        state: &AppState,
        workspace: Option<PathBuf>,
    ) -> Result<RuntimeOpenRequest, String> {
        let sender_id = super::runtime_request::resolve_agent_id(None, None, &state.agent_config)?;
        Ok(RuntimeOpenRequest {
            session_id: state.session_id.clone(),
            conversation_id: state.session_id.clone(),
            sender_id,
            entry: super::runtime_request::tui_entry_context(
                state,
                self.remote.as_ref().map(|remote| remote.base_url.clone()),
            ),
            channel: None,
            channel_instance_id: None,
            llm: Some(super::runtime_request::remote_llm_config_from_state(state)),
            workspace,
            skills: None,
            client_id: Some(state.client_id.clone()),
            client_pid: Some(std::process::id()),
            client_hostname: self.client_hostname.clone(),
        })
    }

    fn remote_turn_request(
        &self,
        state: &AppState,
        text: String,
        command_context: Option<xiaoo_api::chat::CommandContext>,
        chain_depth: usize,
    ) -> Result<RuntimeTurnRequest, String> {
        let sender_id = super::runtime_request::resolve_agent_id(None, None, &state.agent_config)?;
        Ok(RuntimeTurnRequest {
            session_id: state.session_id.clone(),
            entry: super::runtime_request::tui_entry_context(
                state,
                self.remote.as_ref().map(|r| r.base_url.clone()),
            ),
            channel: None,
            message_id: None,
            conversation_id: state.session_id.clone(),
            sender_id,
            text,
            channel_instance_id: None,
            channel_identity_prompt: None,
            reply_to_message_id: None,
            root_message_id: None,
            mentions: Vec::new(),
            reasoning_effort: Some(state.reasoning_effort),
            llm: Some(super::runtime_request::remote_llm_config_from_state(state)),
            workspace: None,
            skills: None,
            command_context,
            chain_depth,
            client_id: Some(state.client_id.clone()),
        })
    }
}

/// Workspace hint a *new* remote session's open request may carry: the
/// client cwd, so remote tools operate where the user launched the TUI
/// (matching local mode). Suppressed when the config pins the agent's
/// workspace (explicit daemon-side intent wins) or the daemon runs the e2b
/// backend (there the field doubles as the sandbox bootstrap source and
/// stays unset for now).
fn remote_open_workspace_hint(state: &AppState) -> Option<PathBuf> {
    if state.agent_config.daemon_uses_e2b_backend() {
        return None;
    }
    // `.ok()` is fine: `resolve_agent_id` runs again (and propagates its
    // error) while building the request this hint rides on.
    let agent_id =
        super::runtime_request::resolve_agent_id(None, None, &state.agent_config).ok()?;
    if state.agent_config.agent_workspace_is_pinned(&agent_id) {
        return None;
    }
    // A relative path (the `current_dir()` failure fallback ".") would be
    // canonicalized to the daemon's own cwd — withhold it.
    if !state.workspace.is_absolute() {
        return None;
    }
    Some(state.workspace.clone())
}

/// Discriminates the daemon's workspace/skills re-bind 409 from the
/// attach-lease 409: a structured `kind` marker when the body has one,
/// else a text fallback for older daemons. Fails safe to `Attached`
/// (the error surfaces unchanged either way).
const BOOTSTRAP_CONFLICT_MARKER: &str = "already bound to workspace";

fn is_bootstrap_conflict_error(body: &str) -> bool {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        if let Some(kind) = value.get("kind").and_then(serde_json::Value::as_str) {
            return kind == RUNTIME_CONFLICT_KIND;
        }
    }
    body.contains(BOOTSTRAP_CONFLICT_MARKER)
}

/// Typed open failures; each variant carries the formatted user-readable
/// message so callers branch on what the daemon said.
#[derive(Debug)]
enum RemoteOpenError {
    /// 409 workspace/skills re-bind rejection; a caller that offered a
    /// workspace hint may retry once without it.
    BootstrapConflict(String),
    /// 409 attach-lease takeover guard — another client holds the session.
    Attached(String),
    /// Transport, timeout, non-409 status, or unparsable body.
    Other(String),
}

impl std::fmt::Display for RemoteOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BootstrapConflict(message) | Self::Attached(message) | Self::Other(message) => {
                f.write_str(message)
            }
        }
    }
}

/// POST `/api/v1/runtimes/open` and parse the `SessionRecord` reply;
/// shared by every open entry point so timeout and 409 handling cannot
/// drift apart.
async fn post_open_request(
    client: &reqwest::Client,
    remote: &RemoteRuntimeConfig,
    token: Option<&str>,
    open_request: &RuntimeOpenRequest,
) -> Result<crate::gateway::SessionRecord, RemoteOpenError> {
    let url = format!("{}/api/v1/runtimes/open", remote.base_url);
    let mut request = client.post(url).json(open_request);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    // Bound send by 15 s — `open` may involve backend provisioning (e.g.
    // leasing an e2b sandbox), but must not hang on the OS's 75 s+ TCP
    // timeout when the daemon is unreachable.
    let response = match tokio::time::timeout(OPEN_RPC_TIMEOUT, request.send()).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            return Err(RemoteOpenError::Other(format!(
                "remote open failed: {error}"
            )))
        }
        Err(_) => {
            return Err(RemoteOpenError::Other(format!(
                "remote open timed out after {OPEN_RPC_TIMEOUT:?}"
            )))
        }
    };
    let status = response.status();
    if status == StatusCode::CONFLICT {
        let body = read_response_text_bounded(response).await;
        if is_bootstrap_conflict_error(&body) {
            return Err(RemoteOpenError::BootstrapConflict(format!(
                "remote open failed: HTTP {status} {body}"
            )));
        }
        // Attach-lease conflict: relay the parsed holder/stale info.
        let parsed = parse_session_attached_body(&body);
        return Err(RemoteOpenError::Attached(format_remote_attached_error(
            &parsed,
        )));
    }
    if !status.is_success() {
        let body = read_response_text_bounded(response).await;
        return Err(RemoteOpenError::Other(format!(
            "remote open failed: HTTP {status} {body}"
        )));
    }
    response
        .json()
        .await
        .map_err(|error| RemoteOpenError::Other(format!("failed to parse session record: {error}")))
}

async fn run_remote_stream(
    client: reqwest::Client,
    remote: RemoteRuntimeConfig,
    token: Option<String>,
    client_id: String,
    turn_request: RuntimeTurnRequest,
    updates_tx: UnboundedSender<SessionTurnUpdate>,
    mut interaction_rx: UnboundedReceiver<UserPromptResult>,
) {
    let url = format!("{}/api/v1/runtimes/input", remote.base_url);
    let mut request = client.post(url).json(&turn_request);
    if let Some(token) = token.as_ref() {
        request = request.bearer_auth(token);
    }
    let response = match request.send().await {
        Ok(response) => response,
        Err(error) => {
            let _ = updates_tx.send(SessionTurnUpdate::Err(error.to_string()));
            return;
        }
    };
    if !response.status().is_success() {
        let status = response.status();
        let body = read_response_text_bounded(response).await;
        let _ = updates_tx.send(SessionTurnUpdate::Err(format!(
            "remote input failed: HTTP {status} {body}"
        )));
        return;
    }

    let mut stream = response.bytes_stream();
    let mut buffer = String::new();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => {
                let _ = updates_tx.send(SessionTurnUpdate::Err(error.to_string()));
                return;
            }
        };
        buffer.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(frame) = take_sse_frame(&mut buffer) {
            match parse_sse_frame(&frame) {
                Ok(Some(event)) => {
                    handle_remote_event(
                        event,
                        RemoteEventCtx {
                            client: &client,
                            remote: &remote,
                            token: token.as_deref(),
                            client_id: &client_id,
                            session_id: &turn_request.session_id,
                        },
                        &updates_tx,
                        &mut interaction_rx,
                    )
                    .await;
                }
                Ok(None) => {}
                Err(error) => {
                    let _ = updates_tx.send(SessionTurnUpdate::Err(error));
                    return;
                }
            }
        }
    }
}

/// Shared connection context for `handle_remote_event`: the HTTP client, the
/// resolved remote runtime, and the lease identity of the turn it belongs to.
struct RemoteEventCtx<'a> {
    client: &'a reqwest::Client,
    remote: &'a RemoteRuntimeConfig,
    token: Option<&'a str>,
    client_id: &'a str,
    session_id: &'a str,
}

async fn handle_remote_event(
    event: RemoteSseEvent,
    ctx: RemoteEventCtx<'_>,
    updates_tx: &UnboundedSender<SessionTurnUpdate>,
    interaction_rx: &mut UnboundedReceiver<UserPromptResult>,
) {
    let RemoteEventCtx {
        client,
        remote,
        token,
        client_id,
        session_id,
    } = ctx;
    match event {
        RemoteSseEvent::TurnStart { agent_id, turn } => {
            let _ = updates_tx.send(SessionTurnUpdate::TurnStart {
                agent_id: AgentId(agent_id),
                turn,
            });
        }
        RemoteSseEvent::TextDelta {
            agent_id,
            delta,
            snapshot,
        } => {
            if delta.is_empty() && snapshot.is_empty() {
                let _ = updates_tx.send(SessionTurnUpdate::SetAssistantContent {
                    agent_id: AgentId(agent_id.unwrap_or_else(|| "cli-agent".to_string())),
                    text: String::new(),
                });
                return;
            }
            let _ = updates_tx.send(SessionTurnUpdate::AppendAssistantContent {
                agent_id: AgentId(agent_id.unwrap_or_else(|| "cli-agent".to_string())),
                delta,
            });
        }
        RemoteSseEvent::ThinkingDelta {
            agent_id,
            delta,
            snapshot,
        } => {
            if delta.is_empty() && snapshot.is_empty() {
                let _ = updates_tx.send(SessionTurnUpdate::SetAssistantThinking {
                    agent_id: AgentId(agent_id.unwrap_or_else(|| "cli-agent".to_string())),
                    text: String::new(),
                });
                return;
            }
            let _ = updates_tx.send(SessionTurnUpdate::AppendAssistantThinking {
                agent_id: AgentId(agent_id.unwrap_or_else(|| "cli-agent".to_string())),
                delta,
            });
        }
        RemoteSseEvent::ToolResult {
            agent_id,
            call_id,
            tool_name,
            output_preview,
            is_error,
            args_preview,
        } => {
            let _ = updates_tx.send(SessionTurnUpdate::Tool {
                agent_id: AgentId(agent_id.unwrap_or_else(|| REMOTE_DEFAULT_AGENT_ID.to_string())),
                update: ToolExecutionUpdate {
                    call_id,
                    tool: tool_name,
                    summary: if is_error {
                        REMOTE_TOOL_FAILED.to_string()
                    } else {
                        REMOTE_TOOL_COMPLETED.to_string()
                    },
                    args_preview,
                    command_preview: None,
                    command: None,
                    detail: output_preview,
                    status: if is_error {
                        ToolExecutionStatus::Failed
                    } else {
                        ToolExecutionStatus::Completed
                    },
                    exit_code: None,
                    duration_ms: None,
                    file_change: None,
                },
            });
        }
        RemoteSseEvent::ToolFileChange {
            call_id,
            file_path,
            additions,
            deletions,
        } => {
            let _ = updates_tx.send(SessionTurnUpdate::ToolFileChange {
                call_id,
                delta: crate::chat::FileChangeDelta {
                    file_path,
                    additions,
                    deletions,
                },
            });
        }
        RemoteSseEvent::PlanUpdate { title, items } => {
            let _ = updates_tx.send(SessionTurnUpdate::PlanUpdate {
                snapshot: TodoSnapshotUpdate { title, items },
            });
        }
        RemoteSseEvent::SubagentSpawn {
            agent_id,
            parent_agent_id,
            title,
            description,
            task_goal,
        } => {
            let _ = updates_tx.send(SessionTurnUpdate::SubagentSpawn {
                metadata: SpawnSubagentMetadata {
                    agent_id,
                    parent_agent_id,
                    title,
                    description,
                    task_goal,
                },
            });
        }
        RemoteSseEvent::ToolCall {
            agent_id,
            call_id,
            tool_name,
            args_preview,
            status,
            detail,
        } => {
            // Convert the lifecycle event into a `ToolExecutionUpdate`
            // and let the shared apply_tool_update /
            // apply_subagent_tool_update drive the tool-card state machine.
            let (summary, exec_status) = match status {
                ToolCallStatus::Running => (String::new(), ToolExecutionStatus::Running),
                ToolCallStatus::Completed => (
                    REMOTE_TOOL_COMPLETED.to_string(),
                    ToolExecutionStatus::Completed,
                ),
                ToolCallStatus::Failed => {
                    (REMOTE_TOOL_FAILED.to_string(), ToolExecutionStatus::Failed)
                }
                ToolCallStatus::Denied => {
                    (REMOTE_TOOL_DENIED.to_string(), ToolExecutionStatus::Failed)
                }
            };
            let update = ToolExecutionUpdate {
                call_id,
                tool: tool_name,
                summary,
                args_preview,
                command_preview: None,
                command: None,
                detail,
                status: exec_status,
                exit_code: None,
                duration_ms: None,
                file_change: None,
            };
            let _ = updates_tx.send(SessionTurnUpdate::Tool {
                agent_id: AgentId(agent_id),
                update,
            });
        }
        RemoteSseEvent::LoopEnd { agent_id } => {
            // Forward the per-agent loop-end marker so the TUI clears
            // `is_running` on the matching lane.
            let _ = updates_tx.send(SessionTurnUpdate::LoopEnd {
                agent_id: AgentId(agent_id),
            });
        }
        RemoteSseEvent::Unknown => {
            // Filtered by `parse_sse_frame` before dispatch; kept for
            // match exhaustiveness.
        }
        RemoteSseEvent::InteractionRequested { request } => {
            let prompt = build_prompt_request(&request);
            let _ = updates_tx.send(SessionTurnUpdate::InteractionPrompt(prompt.clone()));
            while let Some(result) = interaction_rx.recv().await {
                if result.request_id != prompt.request_id {
                    continue;
                }
                let response = map_response(&request, result)
                    .unwrap_or_else(|| InteractionResponse::unanswered(&request));
                let _ = post_json(
                    client,
                    remote,
                    token,
                    "/api/v1/runtimes/interaction",
                    &RuntimeInteractionRequest {
                        session_id: session_id.to_string(),
                        response,
                        // Pass through `client_id` so the daemon's lease
                        // guard on /interaction can attribute the response
                        // to this TUI's lease.
                        client_id: Some(client_id.to_string()),
                    },
                )
                .await;
                break;
            }
        }
        RemoteSseEvent::Done {
            total_tokens,
            prompt_tokens,
            prompt_tokens_stale,
            completion_tokens,
            reasoning_tokens,
            cached_tokens,
            estimated_input_tokens,
            messages,
            turn_outcome,
            actions,
            ..
        } => {
            // Send HookActions BEFORE Done: `poll_stream_updates` clears
            // `stream_rx` on `Done` and exits the receive loop, so any update
            // sent after `Done` would sit undrained in the channel buffer
            // (actions would be silently dropped).
            if !actions.is_empty() {
                let _ = updates_tx.send(SessionTurnUpdate::HookActions(actions));
            }
            // An empty tag means a daemon predating the field.
            let parsed_turn_outcome = TurnOutcome::from_tag(&turn_outcome);
            if parsed_turn_outcome.is_none() && !turn_outcome.is_empty() {
                tracing::warn!(
                    turn_outcome = %turn_outcome,
                    "TUI: daemon reported an unknown turn_outcome tag; treating it as unreported"
                );
            }
            let _ = updates_tx.send(SessionTurnUpdate::Done {
                prompt_tokens,
                prompt_tokens_stale,
                completion_tokens,
                reasoning_tokens,
                total_tokens: total_tokens as u64,
                cached_tokens,
                estimated_input_tokens,
                messages,
                turn_outcome: parsed_turn_outcome,
            });
        }
        RemoteSseEvent::Error { error } => {
            let _ = updates_tx.send(SessionTurnUpdate::Err(error));
        }
        RemoteSseEvent::Cancelled { session_id } => {
            let _ = updates_tx.send(SessionTurnUpdate::Err(format!(
                "remote turn cancelled for session {session_id}"
            )));
        }
    }
}

fn normalize_base_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

fn resolve_bearer_token(env_name: Option<&str>) -> Result<Option<String>, String> {
    let Some(env_name) = env_name.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let value = std::env::var(env_name)
        .map_err(|_| format!("remote bearer token env var {env_name} is not set"))?;
    if value.trim().is_empty() {
        return Err(format!("remote bearer token env var {env_name} is empty"));
    }
    Ok(Some(value))
}

/// Core of the `/remote` same-config constraint (rationale in
/// `config_identity`): compare the daemon's startup identity from the
/// health body against the TUI's startup snapshot — both judge "config
/// as loaded", what drives the open/turn overrides, not what is on disk
/// at connect time.
///
/// Compatibility: only daemons whose health JSON parses but predates
/// `config_sha256` reporting pass through. Any other body fails closed:
/// every daemon version answers this route with JSON, so a 200 carrying
/// something else means a proxy or a different HTTP service sits at the
/// URL — letting it through would silently skip the check and resurface
/// the confusing merge errors this guard exists to prevent. Bodies that
/// cannot be read at all are rejected earlier by `remote_health_body`.
fn verify_remote_config_match(
    local: Option<&ConfigFileIdentity>,
    local_config_path: &std::path::Path,
    health_body: &str,
) -> Result<(), String> {
    let health = serde_json::from_str::<GatewayHealthResponse>(health_body).map_err(|error| {
        format!(
            "remote health response is not the expected health JSON ({error}); \
             the URL may point at a proxy or another HTTP service instead of \
             an xiaoo daemon (body starts with: {})",
            body_preview(health_body),
        )
    })?;
    // Host first: pointing at a daemon on another server is the more
    // fundamental mistake, and its error should not be masked by a config
    // digest that would almost certainly differ too.
    verify_same_host(
        health.host_identity.as_deref(),
        xiaoo_shared::host_identity::local_host_identity().as_deref(),
    )?;
    let Some(daemon_sha256) = health.config_sha256 else {
        return Ok(());
    };
    // Fail closed: no startup identity would bypass the comparison.
    // Normal startups always have one (`require_tui_bootstrap_config`),
    // so name the remedy instead of a bare "cannot verify".
    let Some(local) = local else {
        return Err(format!(
            "cannot verify config match: the TUI has no config identity for this session \
             (no config file was loaded from {}); put the same content as the daemon's \
             config there and restart the TUI, then reconnect",
            local_config_path.display()
        ));
    };
    let daemon = ConfigFileIdentity {
        path: health
            .config_path
            .clone()
            .unwrap_or_else(|| "<unknown>".to_string()),
        sha256: daemon_sha256,
    };
    // Digest-only equality: same content under different paths passes
    // (see ConfigFileIdentity's PartialEq).
    if local != &daemon {
        return Err(format!(
            "config mismatch: TUI {} (sha256 {}) vs daemon {} (sha256 {}); \
             must use the same config file — both sides hash the config they \
             loaded at startup, so after making both files identical, restart \
             the daemon (and the TUI if its config file changed after it \
             started) and reconnect",
            local.path,
            digest_prefix(&local.sha256),
            daemon.path,
            digest_prefix(&daemon.sha256),
        ));
    }
    Ok(())
}

/// Core of the `/remote` same-host constraint (rationale in
/// `xiaoo_shared::host_identity`): the daemon reports the identity of the
/// machine it runs on; the TUI resolves its own with the same rules and
/// refuses to enter remote mode on mismatch. `None` on the daemon side is
/// an old daemon predating `host_identity` reporting — pass through.
/// `None` locally fails closed: without a local identity the comparison
/// cannot run, and letting it through would silently skip the check.
fn verify_same_host(daemon: Option<&str>, local: Option<&str>) -> Result<(), String> {
    let Some(daemon_host) = daemon else {
        return Ok(());
    };
    let Some(local_host) = local else {
        return Err(
            "cannot verify same-host: this machine's identity (/etc/machine-id or \
             hostname) could not be resolved; refusing to enter remote mode"
                .to_string(),
        );
    };
    if local_host != daemon_host {
        return Err(format!(
            "daemon runs on a different host (local={local_host}, daemon={daemon_host}); \
             /remote requires xiaoo and xiaoo-daemon on the same server — for \
             multi-node deployment use xGovernor instead \
             (https://atomgit.com/openeuler/xGovernor)"
        ));
    }
    Ok(())
}

/// Digest prefix for error messages; daemon-supplied digests can be
/// shorter than 8 chars, where slicing would panic.
fn digest_prefix(digest: &str) -> &str {
    digest.get(..8).unwrap_or(digest)
}

/// Whitespace-collapsed, bounded preview of a health body for error
/// messages: a 200 that is not the daemon's JSON is typically a proxy
/// or portal HTML page, and a full dump would drown the diagnosis.
fn body_preview(body: &str) -> String {
    const MAX_CHARS: usize = 120;
    let compact = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = compact.chars();
    let head = chars.by_ref().take(MAX_CHARS).collect::<String>();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

/// Structured error for [`post_json`]: distinguishes a definitive daemon
/// rejection (HTTP status preserved) from transient transport failures, so
/// callers like the cancel-RPC retry loop can classify without re-parsing
/// formatted strings. `Display` keeps the historical message shapes
/// (`error.to_string()` for transport, `HTTP POST {path} timed out after
/// {timeout:?}`, `HTTP {status} {body}`) so logs and caller-facing strings
/// stay stable.
#[derive(Debug)]
enum PostJsonError {
    /// The request failed before a response arrived (connection refused,
    /// DNS, TLS, ...). Transient — worth retrying.
    Transport(String),
    /// [`POST_JSON_SAFETY_TIMEOUT`] fired before a response arrived.
    /// Transient — worth retrying.
    Timeout {
        path: String,
        timeout: std::time::Duration,
    },
    /// The daemon answered with a non-success status. Most 4xx are
    /// permanent rejections; 5xx, 429 (rate limit) and 408 (request
    /// timeout) are transient.
    Http { status: StatusCode, body: String },
}

impl std::fmt::Display for PostJsonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(message) => f.write_str(message),
            Self::Timeout { path, timeout } => {
                write!(f, "HTTP POST {path} timed out after {timeout:?}")
            }
            Self::Http { status, body } => write!(f, "HTTP {status} {body}"),
        }
    }
}

impl std::error::Error for PostJsonError {}

async fn post_json<T: Serialize + ?Sized>(
    client: &reqwest::Client,
    remote: &RemoteRuntimeConfig,
    token: Option<&str>,
    path: &str,
    body: &T,
) -> Result<(), PostJsonError> {
    let mut request = client
        .post(format!("{}{}", remote.base_url, path))
        .json(body);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    // Safety-net bound so no `post_json` caller can hang on an unreachable
    // daemon. Tighter caller-side timeouts (e.g. `close_sessions`'s 5 s) fire
    // first; this is the last line of defense.
    let response = match tokio::time::timeout(POST_JSON_SAFETY_TIMEOUT, request.send()).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => return Err(PostJsonError::Transport(error.to_string())),
        Err(_) => {
            return Err(PostJsonError::Timeout {
                path: path.to_string(),
                timeout: POST_JSON_SAFETY_TIMEOUT,
            })
        }
    };
    if response.status().is_success() {
        Ok(())
    } else {
        let status = response.status();
        let body = read_response_text_bounded(response).await;
        Err(PostJsonError::Http { status, body })
    }
}

/// Max attempts for the fire-and-forget cancel RPC in
/// `GatewayRuntime::cancel_remote_turn` (1 initial + 2 retries).
const CANCEL_RPC_MAX_ATTEMPTS: u32 = 3;
/// Delay between cancel RPC retries.
const CANCEL_RPC_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(250);

/// Whether a `post_json` error is a definitive daemon rejection that retrying
/// cannot change: any 4xx except 429 (rate limit) and 408 (request timeout —
/// the standard remedy is to repeat the request). Transport errors, timeouts
/// and 5xx are transient.
fn is_permanent_rpc_error(error: &PostJsonError) -> bool {
    match error {
        PostJsonError::Transport(_) | PostJsonError::Timeout { .. } => false,
        PostJsonError::Http { status, .. } => {
            status.is_client_error() && status.as_u16() != 429 && status.as_u16() != 408
        }
    }
}

/// Parse the 409 body emitted by `map_session_error` for a
/// `SessionAttachedByAnotherClient` response, extracting the structured
/// fields (`holder_client_id`, `holder_hostname`, `holder_pid`, `stale`).
/// If the daemon later evolves the shape, missing fields are reported as
/// `None` and `format_remote_attached_error` falls back to the raw body —
/// callers are never blocked by a parse regression.
struct SessionAttachedInfo {
    raw: String,
    holder_client_id: Option<String>,
    holder_hostname: Option<String>,
    holder_pid: Option<u32>,
    stale: Option<bool>,
}

fn parse_session_attached_body(body: &str) -> SessionAttachedInfo {
    let raw = body.to_string();
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(body) else {
        return SessionAttachedInfo {
            raw,
            holder_client_id: None,
            holder_hostname: None,
            holder_pid: None,
            stale: None,
        };
    };
    // `kind` is the contract marker; if absent or mismatched, surface the
    // raw body rather than guessing.
    let kind = parsed.get("kind").and_then(|v| v.as_str());
    if kind != Some("session_attached_by_another_client") {
        return SessionAttachedInfo {
            raw,
            holder_client_id: None,
            holder_hostname: None,
            holder_pid: None,
            stale: None,
        };
    }
    SessionAttachedInfo {
        raw,
        holder_client_id: parsed
            .get("holder_client_id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        holder_hostname: parsed
            .get("holder_hostname")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string()),
        holder_pid: parsed
            .get("holder_pid")
            .and_then(|v| v.as_u64())
            .and_then(|n| u32::try_from(n).ok()),
        stale: parsed.get("stale").and_then(|v| v.as_bool()),
    }
}

fn format_remote_attached_error(info: &SessionAttachedInfo) -> String {
    // Prefer the full `cid@host (pid=…)` triple, fall back to just `cid`,
    // fall back to nothing.
    let holder_line = match (
        &info.holder_client_id,
        &info.holder_hostname,
        info.holder_pid,
    ) {
        (Some(cid), Some(host), Some(pid)) => {
            format!("\n  Held by: {cid}@{host} (pid={pid})")
        }
        (Some(cid), _, _) => format!("\n  Held by: {cid}"),
        _ => String::new(),
    };
    // `None` surfaces the raw body so the user sees what the daemon returned
    // instead of a guessed hint.
    let stale_hint = match info.stale {
        Some(true) => "\nThe lease is stale (the holder appears to have crashed). \
             Re-running /sessions or /remote should succeed automatically."
            .to_string(),
        Some(false) => "\nThe lease is still live. Stop the other xiaoo process, \
             then re-run `/remote <url>` — or switch to a different session \
             via /sessions."
            .to_string(),
        None => format!("\nRaw error: {}", info.raw),
    };
    format!(
        "Remote session is currently attached to another xiaoo process.\
         {holder_line}{stale_hint}"
    )
}

/// Per-call timeout for reading an HTTP response *body* (error / status
/// line text). `Response::text()` reads the body stream without an upper
/// bound, so a wedged / malicious daemon could stream bytes forever and
/// freeze the event loop. Error bodies are small (<1 KiB typically), so 2 s
/// is a generous upper bound.
const RESPONSE_BODY_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Read a response body as text, bounded by [`RESPONSE_BODY_READ_TIMEOUT`],
/// with read failures and timeouts propagated as `Err`. Callers that must
/// not mistake an unreadable body for absent content (the health probe
/// feeding the same-config check) use this directly.
async fn read_response_text_strict(response: reqwest::Response) -> Result<String, String> {
    match tokio::time::timeout(RESPONSE_BODY_READ_TIMEOUT, response.text()).await {
        Ok(Ok(text)) => Ok(text),
        Ok(Err(error)) => Err(format!("response body read failed: {error}")),
        Err(_) => Err(format!(
            "response body read timed out after {RESPONSE_BODY_READ_TIMEOUT:?} \
             (daemon may be streaming an unbounded body)"
        )),
    }
}

/// Read a response body as text, bounded by [`RESPONSE_BODY_READ_TIMEOUT`].
/// Returns the empty string on timeout / read error so callers'
/// `format!("HTTP {status} {body}")` paths keep working without per-call-site
/// error plumbing (the `send()` timeout already surfaces the "daemon
/// unreachable" case; a body-read timeout is best-effort).
async fn read_response_text_bounded(response: reqwest::Response) -> String {
    match read_response_text_strict(response).await {
        Ok(text) => text,
        Err(error) => {
            tracing::warn!(error = %error, "response body read failed; using empty body");
            String::new()
        }
    }
}

fn take_sse_frame(buffer: &mut String) -> Option<String> {
    let index = buffer.find("\n\n")?;
    let frame = buffer[..index].to_string();
    buffer.drain(..index + 2);
    Some(frame)
}

fn parse_sse_frame(frame: &str) -> Result<Option<RemoteSseEvent>, String> {
    let mut data_lines = Vec::new();
    for line in frame.lines() {
        let line = line.trim_end_matches('\r');
        if line.starts_with(':') || line.is_empty() {
            continue;
        }
        if let Some(data) = line.strip_prefix("data:") {
            data_lines.push(data.trim_start());
        }
    }
    if data_lines.is_empty() {
        return Ok(None);
    }
    let data = data_lines.join("\n");
    // Single typed parse in the common case. Fall back to a Value parse
    // only to distinguish "missing type tag" (skip) from real JSON errors,
    // and to extract the type name for the unknown-variant debug log.
    match serde_json::from_str::<RemoteSseEvent>(&data) {
        Ok(RemoteSseEvent::Unknown) => {
            let type_name = serde_json::from_str::<serde_json::Value>(&data)
                .ok()
                .and_then(|v| v.get("type").and_then(|t| t.as_str()).map(str::to_owned))
                .unwrap_or_default();
            tracing::debug!(
                sse_event_type = %type_name,
                "ignoring unknown SSE event type (likely from a newer daemon); \
                 see docs/remote_tui.md for the event catalogue"
            );
            Ok(None)
        }
        Ok(event) => Ok(Some(event)),
        Err(error) => {
            let value: serde_json::Value =
                serde_json::from_str(&data).map_err(|e| e.to_string())?;
            if value.get("type").is_none() {
                return Ok(None);
            }
            Err(error.to_string())
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/endside/gateway_api/remote_test.rs"]
mod tests;
