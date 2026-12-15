use crate::daemon_config::ResolvedMcpServerConfig;
use crate::httpserver::rate_limit::RateLimitConfig;
use axum::{
    body::{to_bytes, Body, BodyDataStream, Bytes},
    extract::{ConnectInfo, Request, State},
    http::{header, Extensions, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::Response,
    Router,
};
use futures_util::stream::Stream;
use rmcp::transport::streamable_http_server::{
    session::local::{LocalSessionManager, SessionConfig},
    StreamableHttpServerConfig, StreamableHttpService,
};
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{
        Implementation, Meta, ProgressNotificationParam, ProgressToken, ProtocolVersion,
        ServerCapabilities, ServerInfo,
    },
    tool, tool_handler, tool_router, Json, Peer, RoleServer, ServerHandler,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use xiaoo_api::chat::AgentId;
use xiaoo_api::events::{LoopEndSummary, LoopEventSink, ToolResultEvent};
use xiaoo_shared::append_error_log_block;
use xiaoo_shared::error_log_path;
use xiaoo_shared::gateway::{
    AppTurnRequest, AppTurnResult, GatewayEntryContext, GatewayEntryKind, SessionControlPlane,
    SessionLifecycleStatus, SessionRecord, SessionService, SessionStore,
};

const CHATBOT_INSTANCE_ID: &str = "chatbot";
const AGENT_INSTANCE_ID: &str = "agent";
const AGENT_POLL_AFTER_MS: u64 = 30_000;
const COMPLETED_OPERATIONS_PER_SESSION: usize = 16;
const COMPLETED_OPERATION_RETENTION: Duration = Duration::from_secs(10 * 60);
/// 操作记录缺失或注册表锁中毒时写进错误块的 session 占位;空串会让
/// "Session ID: " 行在日志里读起来像被截断,而不是"查不到"。
const UNKNOWN_OPERATION_SESSION_ID: &str = "<unknown>";

#[derive(Clone)]
struct McpRuntimeState {
    session_service: Arc<dyn SessionService>,
    session_store: Arc<dyn SessionStore>,
    chatbot_workspace: PathBuf,
    agent_role: Option<String>,
    agent_operations: Arc<AgentOperationRegistry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum McpEndpoint {
    Chatbot,
    Agent,
}

impl McpEndpoint {
    fn instance_id(self) -> &'static str {
        match self {
            Self::Chatbot => CHATBOT_INSTANCE_ID,
            Self::Agent => AGENT_INSTANCE_ID,
        }
    }

    fn session_prefix(self) -> &'static str {
        match self {
            Self::Chatbot => "mcp_chat_",
            Self::Agent => "mcp_agent_",
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ChatInput {
    /// The user message to answer.
    message: String,
    /// xiaoO application session ID returned by a previous call.
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AgentInput {
    /// The user message or task for the xiaoO agent.
    message: String,
    /// xiaoO application session ID returned by a previous call.
    #[serde(default)]
    session_id: Option<String>,
    /// Absolute, existing, readable directory. Required for a new session.
    #[serde(default)]
    workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AgentStatusInput {
    /// Operation ID returned by agent.
    operation_id: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
struct McpUsage {
    /// Input tokens reported for this turn.
    #[schemars(schema_with = "nonnegative_integer_schema")]
    prompt_tokens: u64,
    /// Visible output tokens: provider completion tokens minus reasoning
    /// tokens (zero reasoning reported means all completion is visible).
    #[schemars(schema_with = "nonnegative_integer_schema")]
    completion_tokens: u64,
    /// Reasoning/thinking tokens for this turn (zero when unreported).
    #[schemars(schema_with = "nonnegative_integer_schema")]
    reasoning_tokens: u64,
    /// Sum of reported input and output tokens (includes reasoning).
    #[schemars(schema_with = "nonnegative_integer_schema")]
    total_tokens: u64,
    /// Locally estimated input tokens when provider usage is incomplete.
    #[schemars(schema_with = "nonnegative_integer_schema")]
    estimated_input_tokens: u64,
}

impl McpUsage {
    /// Build from turn result fields, applying opencode accounting:
    /// visible output only; reasoning tokens are reported separately.
    fn from_turn_result(result: &AppTurnResult) -> Self {
        Self {
            prompt_tokens: result.prompt_tokens,
            completion_tokens: result.visible_completion_tokens(),
            reasoning_tokens: result.reasoning_tokens,
            total_tokens: result.total_tokens,
            estimated_input_tokens: result.estimated_input_tokens,
        }
    }
}

fn nonnegative_integer_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "integer",
        "minimum": 0
    })
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
struct McpTurnOutput {
    /// xiaoO application session ID. Pass it to the next call to continue.
    session_id: String,
    /// True when this call created the application session.
    created: bool,
    /// User-visible assistant reply.
    reply: String,
    /// Turn outcome: complete, max_turns_reached, budget_exhausted, or cancelled.
    outcome: String,
    /// Token accounting for this turn.
    usage: McpUsage,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum AgentOperationPhase {
    Queued,
    Running,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
struct AgentRunningSnapshot {
    /// Whether the operation is waiting to start or actively running.
    phase: AgentOperationPhase,
    /// Current root-agent model turn, when execution has started.
    #[schemars(schema_with = "optional_nonnegative_integer_schema")]
    current_turn: Option<u32>,
    /// Latest visible text snapshot from the current or previous root-agent turn.
    last_text: Option<String>,
    /// Unix timestamp of the most recent snapshot update.
    #[schemars(schema_with = "nonnegative_integer_schema")]
    updated_at_ms: u64,
}

fn optional_nonnegative_integer_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": ["integer", "null"],
        "minimum": 0
    })
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
struct AgentOperationOutput {
    operation_id: String,
    session_id: String,
    created: bool,
    #[serde(flatten)]
    detail: AgentOperationDetail,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
enum AgentOperationDetail {
    Running {
        #[schemars(schema_with = "nonnegative_integer_schema")]
        poll_after_ms: u64,
        snapshot: AgentRunningSnapshot,
    },
    Done {
        reply: String,
        outcome: String,
        usage: Option<McpUsage>,
        error: Option<String>,
    },
}

struct AgentOperationRegistry {
    inner: Mutex<AgentOperationRegistryInner>,
}

#[derive(Default)]
struct AgentOperationRegistryInner {
    operations: HashMap<String, AgentOperationRecord>,
    active_by_session: HashMap<String, String>,
    completed_by_session: HashMap<String, VecDeque<String>>,
}

struct AgentOperationRecord {
    operation_id: String,
    session_id: String,
    workspace: PathBuf,
    created: bool,
    state: AgentOperationState,
    cancellation_token: Option<CancellationToken>,
    completion_tx: watch::Sender<bool>,
    next_poll_at: Instant,
    completed_at: Option<Instant>,
}

enum AgentOperationState {
    Running(AgentRunningSnapshot),
    Done {
        reply: String,
        outcome: String,
        usage: Option<McpUsage>,
        error: Option<String>,
    },
}

#[derive(Clone)]
struct ActiveAgentOperation {
    operation_id: String,
    workspace: PathBuf,
}

enum AgentStatusPoll {
    Ready(AgentOperationOutput),
    Wait {
        completion_rx: watch::Receiver<bool>,
        delay: Duration,
    },
}

impl Default for AgentOperationRegistry {
    fn default() -> Self {
        Self {
            inner: Mutex::new(AgentOperationRegistryInner::default()),
        }
    }
}

impl AgentOperationRegistry {
    fn active_for_session(&self, session_id: &str) -> Option<ActiveAgentOperation> {
        let inner = self.inner.lock().ok()?;
        let operation_id = inner.active_by_session.get(session_id)?;
        let record = inner.operations.get(operation_id)?;
        Some(ActiveAgentOperation {
            operation_id: operation_id.clone(),
            workspace: record.workspace.clone(),
        })
    }

    fn register(
        &self,
        session_id: String,
        workspace: PathBuf,
        created: bool,
    ) -> Result<(String, CancellationToken, AgentOperationOutput), String> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "agent operation registry is unavailable".to_string())?;
        if let Some(operation_id) = inner.active_by_session.get(&session_id) {
            return Err(format!(
                "session `{session_id}` is busy; poll agent_status with operation_id `{operation_id}`"
            ));
        }

        let operation_id = format!("mcp_op_{}", uuid::Uuid::new_v4());
        let cancellation_token = CancellationToken::new();
        let (completion_tx, _completion_rx) = watch::channel(false);
        let snapshot = AgentRunningSnapshot {
            phase: AgentOperationPhase::Queued,
            current_turn: None,
            last_text: None,
            updated_at_ms: current_time_ms(),
        };
        let output = AgentOperationOutput {
            operation_id: operation_id.clone(),
            session_id: session_id.clone(),
            created,
            detail: AgentOperationDetail::Running {
                poll_after_ms: AGENT_POLL_AFTER_MS,
                snapshot: snapshot.clone(),
            },
        };
        inner.operations.insert(
            operation_id.clone(),
            AgentOperationRecord {
                operation_id: operation_id.clone(),
                session_id: session_id.clone(),
                workspace,
                created,
                state: AgentOperationState::Running(snapshot),
                cancellation_token: Some(cancellation_token.clone()),
                completion_tx,
                next_poll_at: Instant::now() + Duration::from_millis(AGENT_POLL_AFTER_MS),
                completed_at: None,
            },
        );
        inner
            .active_by_session
            .insert(session_id, operation_id.clone());
        Ok((operation_id, cancellation_token, output))
    }

    fn poll(&self, operation_id: &str) -> Result<AgentStatusPoll, String> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "agent operation registry is unavailable".to_string())?;
        let record = inner
            .operations
            .get_mut(operation_id)
            .ok_or_else(|| format!("unknown or expired operation_id `{operation_id}`"))?;
        if matches!(record.state, AgentOperationState::Done { .. }) {
            return Ok(AgentStatusPoll::Ready(record.output()));
        }

        let now = Instant::now();
        if now >= record.next_poll_at {
            record.next_poll_at = now + Duration::from_millis(AGENT_POLL_AFTER_MS);
            return Ok(AgentStatusPoll::Ready(record.output()));
        }
        Ok(AgentStatusPoll::Wait {
            completion_rx: record.completion_tx.subscribe(),
            delay: record.next_poll_at.saturating_duration_since(now),
        })
    }

    fn mark_running(&self, operation_id: &str, turn: u32) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let Some(record) = inner.operations.get_mut(operation_id) else {
            return;
        };
        let AgentOperationState::Running(snapshot) = &mut record.state else {
            return;
        };
        snapshot.phase = AgentOperationPhase::Running;
        snapshot.current_turn = Some(turn);
        snapshot.updated_at_ms = current_time_ms();
    }

    fn update_last_text(&self, operation_id: &str, text: &str) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let Some(record) = inner.operations.get_mut(operation_id) else {
            return;
        };
        let AgentOperationState::Running(snapshot) = &mut record.state else {
            return;
        };
        snapshot.last_text = Some(text.to_string());
        snapshot.updated_at_ms = current_time_ms();
    }

    fn reap_expired_completed(&self, retention: Duration) -> usize {
        let Ok(mut inner) = self.inner.lock() else {
            return 0;
        };
        let now = Instant::now();
        let expired_ids: HashSet<String> = inner
            .operations
            .iter()
            .filter_map(|(operation_id, record)| {
                record.completed_at.and_then(|completed_at| {
                    (now.saturating_duration_since(completed_at) >= retention)
                        .then(|| operation_id.clone())
                })
            })
            .collect();
        if expired_ids.is_empty() {
            return 0;
        }

        for operation_id in &expired_ids {
            inner.operations.remove(operation_id);
        }
        inner.completed_by_session.retain(|_, operation_ids| {
            operation_ids.retain(|operation_id| !expired_ids.contains(operation_id));
            !operation_ids.is_empty()
        });
        expired_ids.len()
    }

    fn complete_success(&self, operation_id: &str, result: AppTurnResult) {
        let usage = McpUsage::from_turn_result(&result);
        self.complete(
            operation_id,
            result.visible_reply,
            result.outcome.as_tag().to_string(),
            Some(usage),
            None,
        );
    }

    async fn complete_failure(&self, operation_id: &str, error: String) {
        let (reply, session_id, current_turn) = match self.inner.lock() {
            Ok(inner) => match inner.operations.get(operation_id) {
                Some(record) => {
                    let current_turn = match &record.state {
                        AgentOperationState::Running(snapshot) => snapshot.current_turn,
                        AgentOperationState::Done { .. } => None,
                    };
                    (
                        last_operation_text(record),
                        record.session_id.clone(),
                        current_turn,
                    )
                }
                None => (None, UNKNOWN_OPERATION_SESSION_ID.to_string(), None),
            },
            Err(_) => (None, UNKNOWN_OPERATION_SESSION_ID.to_string(), None),
        };
        let log_operation_id = operation_id.to_string();
        let logged_error = error.clone();
        let suffix = tokio::task::spawn_blocking(move || {
            let log_path = error_log_path();
            write_operation_error_log(
                &log_path,
                &log_operation_id,
                &session_id,
                current_turn,
                &logged_error,
            )
            .map(|()| {
                format!(
                    "; details: {} (operation_id: {})",
                    log_path.display(),
                    log_operation_id
                )
            })
        })
        .await
        .ok()
        .flatten();
        let error = match suffix {
            Some(suffix) => format!("{error}{suffix}"),
            None => error,
        };
        self.complete(
            operation_id,
            reply.unwrap_or_default(),
            "failed".to_string(),
            None,
            Some(error),
        );
    }

    fn complete(
        &self,
        operation_id: &str,
        reply: String,
        outcome: String,
        usage: Option<McpUsage>,
        error: Option<String>,
    ) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let Some(record) = inner.operations.get_mut(operation_id) else {
            return;
        };
        let session_id = record.session_id.clone();
        record.state = AgentOperationState::Done {
            reply,
            outcome,
            usage,
            error,
        };
        record.cancellation_token = None;
        record.completed_at = Some(Instant::now());
        let _ = record.completion_tx.send(true);
        if inner.active_by_session.get(&session_id).map(String::as_str) == Some(operation_id) {
            inner.active_by_session.remove(&session_id);
        }
        let completed = inner.completed_by_session.entry(session_id).or_default();
        completed.push_back(operation_id.to_string());
        let mut expired = Vec::new();
        while completed.len() > COMPLETED_OPERATIONS_PER_SESSION {
            if let Some(expired_id) = completed.pop_front() {
                expired.push(expired_id);
            }
        }
        for expired_id in expired {
            inner.operations.remove(&expired_id);
        }
    }
}

impl AgentOperationRecord {
    fn output(&self) -> AgentOperationOutput {
        let detail = match &self.state {
            AgentOperationState::Running(snapshot) => AgentOperationDetail::Running {
                poll_after_ms: AGENT_POLL_AFTER_MS,
                snapshot: snapshot.clone(),
            },
            AgentOperationState::Done {
                reply,
                outcome,
                usage,
                error,
            } => AgentOperationDetail::Done {
                reply: reply.clone(),
                outcome: outcome.clone(),
                usage: usage.clone(),
                error: error.clone(),
            },
        };
        AgentOperationOutput {
            operation_id: self.operation_id.clone(),
            session_id: self.session_id.clone(),
            created: self.created,
            detail,
        }
    }
}

fn last_operation_text(record: &AgentOperationRecord) -> Option<String> {
    match &record.state {
        AgentOperationState::Running(snapshot) => snapshot.last_text.clone(),
        AgentOperationState::Done { reply, .. } => Some(reply.clone()),
    }
}

/// 把 MCP agent 操作失败的完整错误链落盘到共享 error.log(块头
/// `source=mcp_agent_operation`),块框架与权限策略由共享写入器统一,
/// 与 llm-client 的 `llm_stream_error` 块保持同一约定,运维按
/// operation_id 检索即可关联 LLM 侧的 x-request-id 等结构化诊断。
/// 仅在实际写入成功时返回 `Some`,失败话术不会指向一个缺失报告的
/// 文件。
fn write_operation_error_log(
    log_path: &Path,
    operation_id: &str,
    session_id: &str,
    current_turn: Option<u32>,
    error: &str,
) -> Option<()> {
    let mut lines = vec![
        "[Operation]".to_string(),
        format!("Operation ID: {operation_id}"),
        format!("Session ID: {session_id}"),
    ];
    lines.push(match current_turn {
        Some(turn) => format!("Current Turn: {turn}"),
        None => "Current Turn: <not started>".to_string(),
    });
    lines.push(String::new());
    lines.push("[Error]".to_string());
    lines.push(error.to_string());
    let body = lines.join("\n");
    match append_error_log_block(log_path, "mcp_agent_operation", &body) {
        Ok(()) => Some(()),
        Err(e) => {
            tracing::error!("Failed to write MCP operation error log: {e}");
            None
        }
    }
}

async fn poll_agent_operation(
    operations: &AgentOperationRegistry,
    operation_id: &str,
) -> Result<AgentOperationOutput, String> {
    loop {
        match operations.poll(operation_id)? {
            AgentStatusPoll::Ready(output) => return Ok(output),
            AgentStatusPoll::Wait {
                mut completion_rx,
                delay,
            } => {
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    changed = completion_rx.changed() => {
                        if changed.is_err() {
                            return Err(format!(
                                "operation `{operation_id}` became unavailable while waiting"
                            ));
                        }
                    }
                }
            }
        }
    }
}

#[derive(Clone)]
struct ChatbotMcpServer {
    state: McpRuntimeState,
    tool_router: ToolRouter<Self>,
}

impl ChatbotMcpServer {
    fn new(state: McpRuntimeState) -> Self {
        Self {
            state,
            tool_router: Self::tool_router(),
        }
    }
}

#[tool_router]
impl ChatbotMcpServer {
    #[tool(
        name = "chat",
        description = "Ask a web-only xiaoO chatbot. It can use web_search and webfetch, but has no file, shell, skill, plugin, planning, or subagent access. Omit session_id to start; reuse the returned session_id to continue."
    )]
    async fn chat(
        &self,
        Parameters(input): Parameters<ChatInput>,
        meta: Meta,
        peer: Peer<RoleServer>,
        cancellation_token: CancellationToken,
    ) -> Result<Json<McpTurnOutput>, String> {
        let workspace = self.state.chatbot_workspace.clone();
        run_mcp_turn(
            &self.state,
            McpTurnInput {
                endpoint: McpEndpoint::Chatbot,
                message: input.message,
                supplied_session_id: input.session_id,
                supplied_workspace: Some(workspace),
            },
            meta,
            peer,
            cancellation_token,
        )
        .await
        .map(Json)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for ChatbotMcpServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::V_2025_11_25)
            .with_server_info(Implementation::new(
                "xiaoo-chatbot",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(
                "Web-only chatbot endpoint. Call chat with message and no session_id to create a conversation. The result returns session_id; pass it unchanged on later calls to continue. This endpoint cannot access local files or run commands.",
            )
    }
}

#[derive(Clone)]
struct AgentMcpServer {
    state: McpRuntimeState,
    tool_router: ToolRouter<Self>,
}

impl AgentMcpServer {
    fn new(state: McpRuntimeState) -> Self {
        Self {
            state,
            tool_router: Self::tool_router(),
        }
    }
}

#[tool_router]
impl AgentMcpServer {
    #[tool(
        name = "agent",
        description = "Start a full local xiaoO Core agent operation with file, shell, skill, plugin, and subagent capabilities, then return immediately. A new session requires an absolute existing workspace. The result is running with an operation_id; poll agent_status until state is done before starting another operation in the same session."
    )]
    async fn agent(
        &self,
        Parameters(input): Parameters<AgentInput>,
    ) -> Result<Json<AgentOperationOutput>, String> {
        let workspace = input.workspace.as_deref().map(PathBuf::from);
        start_mcp_agent_operation(&self.state, input.message, input.session_id, workspace)
            .await
            .map(Json)
    }

    #[tool(
        name = "agent_status",
        description = "Poll an operation returned by agent. The server enforces the poll_after_ms interval: an early request waits until the next poll is due, or returns sooner when the operation finishes. When state is running, do not call again before poll_after_ms; last_text is only the latest root-agent turn snapshot. When state is done, use reply as the complete result."
    )]
    async fn agent_status(
        &self,
        Parameters(input): Parameters<AgentStatusInput>,
    ) -> Result<Json<AgentOperationOutput>, String> {
        let operation_id = input.operation_id.trim();
        if operation_id.is_empty() {
            return Err("operation_id must not be empty".to_string());
        }
        poll_agent_operation(&self.state.agent_operations, operation_id)
            .await
            .map(Json)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for AgentMcpServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::V_2025_11_25)
            .with_server_info(Implementation::new(
                "xiaoo-agent",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(
                "Full local agent endpoint. Call agent with message plus an absolute existing workspace and no session_id to create a session. agent returns immediately with state=running and an operation_id. Wait at least poll_after_ms, then call agent_status until state=done; the server also holds early status requests until the interval elapses or the operation finishes. Never treat running.snapshot.last_text as final; only done.reply is complete. Do not call agent again for the same session until the current operation is done. Reuse the returned session_id for later operations; workspace may then be omitted, or must match the original binding. The agent runs with the daemon Unix user's effective permissions.",
            )
    }
}

pub fn create_mcp_router(
    config: ResolvedMcpServerConfig,
    session_service: Arc<dyn SessionService>,
    session_control_plane: Arc<dyn SessionControlPlane>,
    session_store: Arc<dyn SessionStore>,
    rate_limit: Option<RateLimitConfig>,
    local_base_url: String,
    enable_access_log: bool,
) -> Router {
    let agent_operations = Arc::new(AgentOperationRegistry::default());
    spawn_idle_reaper(
        session_store.clone(),
        session_control_plane,
        agent_operations.clone(),
        config.idle_timeout_secs,
        config.reaper_interval_secs,
    );
    let state = McpRuntimeState {
        session_service,
        session_store,
        chatbot_workspace: config.chatbot_workspace,
        agent_role: config.agent_role,
        agent_operations,
    };

    let mut session_config = SessionConfig::default();
    session_config.keep_alive = match config.session_keepalive_secs {
        0 => None,
        secs => Some(Duration::from_secs(secs)),
    };
    // chatbot / agent 各持独立 session map（跨面隔离 404），仅共享此配置。
    let new_session_manager = || {
        let mut manager = LocalSessionManager::default();
        manager.session_config = session_config.clone();
        Arc::new(manager)
    };

    let chatbot_state = state.clone();
    let chatbot_service: StreamableHttpService<ChatbotMcpServer, LocalSessionManager> =
        StreamableHttpService::new(
            move || Ok(ChatbotMcpServer::new(chatbot_state.clone())),
            new_session_manager(),
            StreamableHttpServerConfig::default()
                .disable_allowed_hosts()
                .with_sse_keep_alive(None),
        );
    let agent_state = state;
    let agent_service: StreamableHttpService<AgentMcpServer, LocalSessionManager> =
        StreamableHttpService::new(
            move || Ok(AgentMcpServer::new(agent_state.clone())),
            new_session_manager(),
            StreamableHttpServerConfig::default()
                .disable_allowed_hosts()
                .with_sse_keep_alive(None),
        );

    let allowed_origins: Arc<HashSet<String>> =
        Arc::new(config.allowed_origins.into_iter().collect());
    let chatbot_auth = McpEndpointAuth {
        bearer_token: Arc::from(config.chatbot_token),
        allowed_origins: allowed_origins.clone(),
    };
    let agent_auth = McpEndpointAuth {
        bearer_token: Arc::from(config.agent_token),
        allowed_origins,
    };

    let auto_init_client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let chatbot_auto_init = AutoInitState {
        client: auto_init_client.clone(),
        local_base_url: local_base_url.clone(),
        endpoint_path: "/mcp/chatbot",
        session_cache: Arc::new(Mutex::new(None)),
        handshake_lock: Arc::new(tokio::sync::Mutex::new(())),
    };
    let agent_auto_init = AutoInitState {
        client: auto_init_client,
        local_base_url,
        endpoint_path: "/mcp/agent",
        session_cache: Arc::new(Mutex::new(None)),
        handshake_lock: Arc::new(tokio::sync::Mutex::new(())),
    };

    let chatbot_router = mcp_endpoint_router(
        Router::new().nest_service("/mcp/chatbot", chatbot_service),
        chatbot_auto_init,
        chatbot_auth,
        enable_access_log,
    );
    let agent_router = mcp_endpoint_router(
        Router::new().nest_service("/mcp/agent", agent_service),
        agent_auto_init,
        agent_auth,
        enable_access_log,
    );

    let router = Router::new().merge(chatbot_router).merge(agent_router);
    match rate_limit.and_then(|config| config.governor_layer()) {
        Some(layer) => router.layer(layer),
        None => router,
    }
}

/// 组装单个 MCP 端点的中间件链（从外到内）：鉴权 → 自动握手 → 访问日志 → 服务。
/// 访问日志放在鉴权层内侧：未授权请求不值得为其缓冲最多 8MB 的请求体，
/// 401/403 的拒绝记录由 `authorize_mcp` 的 warn 日志承担。
fn mcp_endpoint_router(
    endpoint: Router,
    auto_init: AutoInitState,
    auth: McpEndpointAuth,
    enable_access_log: bool,
) -> Router {
    let endpoint = if enable_access_log {
        endpoint.layer(middleware::from_fn(access_log_mcp))
    } else {
        endpoint
    };
    endpoint
        .layer(middleware::from_fn_with_state(
            auto_init,
            auto_initialize_mcp,
        ))
        .layer(middleware::from_fn_with_state(auth, authorize_mcp))
}

fn spawn_idle_reaper(
    session_store: Arc<dyn SessionStore>,
    session_control_plane: Arc<dyn SessionControlPlane>,
    agent_operations: Arc<AgentOperationRegistry>,
    idle_timeout_secs: u64,
    reaper_interval_secs: u64,
) {
    tokio::spawn(async move {
        let mut interval =
            tokio::time::interval(std::time::Duration::from_secs(reaper_interval_secs));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            let expired_operations =
                agent_operations.reap_expired_completed(COMPLETED_OPERATION_RETENTION);
            if expired_operations > 0 {
                tracing::debug!(
                    expired_operations,
                    "removed expired completed MCP agent operations"
                );
            }
            // idle=0 永不回收；操作记录回收须继续，故检查置于其后。
            if idle_timeout_secs == 0 {
                continue;
            }
            let now_ms = current_time_ms();
            let idle_before_ms = now_ms.saturating_sub(idle_timeout_secs.saturating_mul(1_000));
            for record in session_store.list_all().await {
                if record.entry.kind != Some(GatewayEntryKind::Mcp)
                    || record.status != SessionLifecycleStatus::Idle
                    || record.updated_at_ms > idle_before_ms
                {
                    continue;
                }
                match session_control_plane
                    .hibernate_idle_session(&record.session_id, idle_before_ms)
                    .await
                {
                    Ok(Some(_)) => tracing::info!(
                        session_id = %record.session_id,
                        "hibernated idle MCP runtime; application session record retained"
                    ),
                    Ok(None) => {}
                    Err(error) => tracing::warn!(
                        session_id = %record.session_id,
                        error = %error,
                        "failed to hibernate idle MCP runtime"
                    ),
                }
            }
        }
    });
}

fn current_time_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Inbound MCP turn payload plus the caller-supplied session overrides.
struct McpTurnInput {
    endpoint: McpEndpoint,
    message: String,
    supplied_session_id: Option<String>,
    supplied_workspace: Option<PathBuf>,
}

async fn run_mcp_turn(
    state: &McpRuntimeState,
    input: McpTurnInput,
    meta: Meta,
    peer: Peer<RoleServer>,
    cancellation_token: CancellationToken,
) -> Result<McpTurnOutput, String> {
    let McpTurnInput {
        endpoint,
        message,
        supplied_session_id,
        supplied_workspace,
    } = input;
    let prepared = prepare_mcp_turn(
        state,
        endpoint,
        message,
        supplied_session_id,
        supplied_workspace,
    )
    .await?;
    let progress = meta
        .get_progress_token()
        .map(|token| Arc::new(McpProgressSink::new(peer, token)));
    let event_sink = progress.map(|sink| sink as Arc<dyn LoopEventSink>);
    let result = state
        .session_service
        .run_turn_with_interaction(
            prepared.request,
            event_sink,
            None,
            None,
            Some(cancellation_token),
            None,
        )
        .await
        .map_err(|error| error.to_string())?;

    Ok(turn_output(prepared.session_id, prepared.created, result))
}

struct PreparedMcpTurn {
    session_id: String,
    created: bool,
    workspace: PathBuf,
    request: AppTurnRequest,
}

async fn prepare_mcp_turn(
    state: &McpRuntimeState,
    endpoint: McpEndpoint,
    message: String,
    supplied_session_id: Option<String>,
    supplied_workspace: Option<PathBuf>,
) -> Result<PreparedMcpTurn, String> {
    let message = message.trim();
    if message.is_empty() {
        return Err("message must not be empty".to_string());
    }

    let (session_id, created, workspace, runtime_profile_id) =
        match normalize_session_id(supplied_session_id)? {
            Some(session_id) => {
                let record = state
                    .session_store
                    .load(&session_id)
                    .await
                    .ok_or_else(|| format!("unknown session_id `{session_id}`"))?;
                let workspace = validate_existing_session(
                    endpoint,
                    &record,
                    supplied_workspace.as_deref(),
                    &state.chatbot_workspace,
                )?;
                let runtime_profile_id = record.entry.runtime_profile_id.clone();
                (session_id, false, workspace, runtime_profile_id)
            }
            None => {
                let workspace = validate_new_workspace(
                    endpoint,
                    supplied_workspace.as_deref(),
                    &state.chatbot_workspace,
                )?;
                let runtime_profile_id = match endpoint {
                    McpEndpoint::Chatbot => None,
                    McpEndpoint::Agent => state.agent_role.clone(),
                };
                (
                    format!("{}{}", endpoint.session_prefix(), uuid::Uuid::new_v4()),
                    true,
                    workspace,
                    runtime_profile_id,
                )
            }
        };
    let request = AppTurnRequest {
        session_id: session_id.clone(),
        entry: GatewayEntryContext {
            kind: Some(GatewayEntryKind::Mcp),
            instance_id: Some(endpoint.instance_id().to_string()),
            runtime_profile_id,
            build_tags: Vec::new(),
        },
        channel: None,
        message_id: None,
        conversation_id: session_id.clone(),
        sender_id: "mcp-user".to_string(),
        text: message.to_string(),
        channel_instance_id: None,
        channel_identity_prompt: None,
        reply_to_message_id: None,
        root_message_id: None,
        mentions: Vec::new(),
        reasoning_effort: None,
        llm: None,
        workspace: Some(workspace.clone()),
        skills: None,
        command_context: None,
        chain_depth: 0,
        // MCP server is a daemon-internal caller. It calls
        // `session_service.run_turn()` directly (not via the HTTP router's
        // `require_lease_holder`), and the SessionActor's pop-time check
        // allows anonymous (`None`) callers through, so MCP-initiated turns
        // run even when `XIAOO_ENFORCE_LEASE=on`. If MCP turns ever need to
        // be gated by single-writer enforcement, assign a `daemon:mcp`
        // principal here so the pop-time check bypasses explicitly (matching
        // cron / hook / channel ingress).
        client_id: None,
    };

    Ok(PreparedMcpTurn {
        session_id,
        created,
        workspace,
        request,
    })
}

async fn start_mcp_agent_operation(
    state: &McpRuntimeState,
    message: String,
    supplied_session_id: Option<String>,
    supplied_workspace: Option<PathBuf>,
) -> Result<AgentOperationOutput, String> {
    let normalized_session_id = normalize_session_id(supplied_session_id.clone())?;
    if let Some(session_id) = normalized_session_id.as_deref() {
        if let Some(active) = state.agent_operations.active_for_session(session_id) {
            validate_active_agent_workspace(
                supplied_workspace.as_deref(),
                active.workspace.as_path(),
            )?;
            return Err(format!(
                "session `{session_id}` is busy; poll agent_status with operation_id `{}`",
                active.operation_id
            ));
        }
    }

    let prepared = prepare_mcp_turn(
        state,
        McpEndpoint::Agent,
        message,
        normalized_session_id,
        supplied_workspace,
    )
    .await?;
    let (operation_id, cancellation_token, initial_output) = state.agent_operations.register(
        prepared.session_id.clone(),
        prepared.workspace,
        prepared.created,
    )?;
    let progress_sink: Arc<dyn LoopEventSink> = Arc::new(AgentOperationProgressSink::new(
        state.agent_operations.clone(),
        operation_id.clone(),
    ));
    let session_service = state.session_service.clone();
    let request = prepared.request;
    let worker = tokio::spawn(async move {
        session_service
            .run_turn_with_interaction(
                request,
                Some(progress_sink),
                None,
                None,
                Some(cancellation_token),
                None,
            )
            .await
    });
    let operations = state.agent_operations.clone();
    tokio::spawn(async move {
        match worker.await {
            Ok(Ok(result)) => operations.complete_success(&operation_id, result),
            Ok(Err(error)) => {
                let detail = error.to_string();
                tracing::warn!(
                    operation_id = %operation_id,
                    error = %detail,
                    "background MCP agent operation failed"
                );
                operations.complete_failure(&operation_id, detail).await;
            }
            Err(error) => {
                tracing::error!(
                    operation_id = %operation_id,
                    error = %error,
                    "background MCP agent operation terminated unexpectedly"
                );
                operations
                    .complete_failure(
                        &operation_id,
                        "agent operation terminated unexpectedly".to_string(),
                    )
                    .await;
            }
        }
    });
    Ok(initial_output)
}

fn turn_output(session_id: String, created: bool, result: AppTurnResult) -> McpTurnOutput {
    let usage = McpUsage::from_turn_result(&result);
    McpTurnOutput {
        session_id,
        created,
        reply: result.visible_reply,
        outcome: result.outcome.as_tag().to_string(),
        usage,
    }
}

fn normalize_session_id(session_id: Option<String>) -> Result<Option<String>, String> {
    match session_id {
        None => Ok(None),
        Some(value) => {
            let value = value.trim();
            if value.is_empty() {
                Err("session_id must not be empty when provided".to_string())
            } else {
                Ok(Some(value.to_string()))
            }
        }
    }
}

fn validate_new_workspace(
    endpoint: McpEndpoint,
    supplied: Option<&Path>,
    chatbot_workspace: &Path,
) -> Result<PathBuf, String> {
    match endpoint {
        McpEndpoint::Chatbot => Ok(chatbot_workspace.to_path_buf()),
        McpEndpoint::Agent => {
            let workspace = supplied.ok_or_else(|| {
                "workspace is required when creating an agent session".to_string()
            })?;
            canonicalize_agent_workspace(workspace)
        }
    }
}

fn validate_active_agent_workspace(supplied: Option<&Path>, bound: &Path) -> Result<(), String> {
    let Some(supplied) = supplied else {
        return Ok(());
    };
    let supplied = canonicalize_agent_workspace(supplied)?;
    if supplied != bound {
        return Err(format!(
            "workspace conflicts with the session binding: expected {}, got {}",
            bound.display(),
            supplied.display()
        ));
    }
    Ok(())
}

fn validate_existing_session(
    endpoint: McpEndpoint,
    record: &SessionRecord,
    supplied_workspace: Option<&Path>,
    chatbot_workspace: &Path,
) -> Result<PathBuf, String> {
    if record.entry.kind != Some(GatewayEntryKind::Mcp)
        || record.entry.instance_id.as_deref() != Some(endpoint.instance_id())
    {
        return Err(format!(
            "session_id `{}` belongs to a different endpoint",
            record.session_id
        ));
    }
    if record.status == SessionLifecycleStatus::Closed {
        return Err(format!("session_id `{}` is closed", record.session_id));
    }

    let bound = record
        .runtime
        .workspace_root
        .canonicalize()
        .map_err(|error| {
            format!(
                "bound workspace {} is unavailable: {error}",
                record.runtime.workspace_root.display()
            )
        })?;
    match endpoint {
        McpEndpoint::Chatbot => {
            if bound != chatbot_workspace {
                return Err("chatbot session workspace binding is invalid".to_string());
            }
        }
        McpEndpoint::Agent => {
            if let Some(supplied) = supplied_workspace {
                let supplied = canonicalize_agent_workspace(supplied)?;
                if supplied != bound {
                    return Err(format!(
                        "workspace conflicts with session binding {}",
                        bound.display()
                    ));
                }
            }
        }
    }
    Ok(bound)
}

fn canonicalize_agent_workspace(workspace: &Path) -> Result<PathBuf, String> {
    if !workspace.is_absolute() {
        return Err(format!(
            "workspace must be an absolute path: {}",
            workspace.display()
        ));
    }
    // Same wording as `daemon_runtime::canonicalize_workspace_dir`: the path has to
    // exist on the daemon host, and saying so keeps the whole error chain consistent.
    let canonical = workspace.canonicalize().map_err(|error| {
        format!(
            "workspace {} does not exist on the daemon host: {error}",
            workspace.display()
        )
    })?;
    if !canonical.is_dir() {
        return Err(format!(
            "workspace {} on the daemon host is not a directory",
            canonical.display()
        ));
    }
    std::fs::read_dir(&canonical).map_err(|error| {
        format!(
            "workspace {} on the daemon host is not readable: {error}",
            canonical.display()
        )
    })?;
    Ok(canonical)
}

struct AgentOperationProgressSink {
    operations: Arc<AgentOperationRegistry>,
    operation_id: String,
    root_agent_id: Mutex<Option<String>>,
}

impl AgentOperationProgressSink {
    fn new(operations: Arc<AgentOperationRegistry>, operation_id: String) -> Self {
        Self {
            operations,
            operation_id,
            root_agent_id: Mutex::new(None),
        }
    }

    fn is_root_agent(&self, agent_id: &AgentId) -> bool {
        self.root_agent_id
            .lock()
            .map(|root| root.as_deref() == Some(agent_id.0.as_str()))
            .unwrap_or(false)
    }
}

impl LoopEventSink for AgentOperationProgressSink {
    fn on_turn_start(&self, agent_id: &AgentId, turn: u32) {
        let is_root = {
            let Ok(mut root) = self.root_agent_id.lock() else {
                return;
            };
            if root.is_none() {
                *root = Some(agent_id.0.clone());
            }
            root.as_deref() == Some(agent_id.0.as_str())
        };
        if is_root {
            self.operations.mark_running(&self.operation_id, turn);
        }
    }

    fn on_assistant_message(&self, agent_id: &AgentId, text: &str) {
        if self.is_root_agent(agent_id) {
            self.operations.update_last_text(&self.operation_id, text);
        }
    }

    fn on_assistant_reasoning(&self, _agent_id: &AgentId, _text: &str) {}

    fn on_tool_result(&self, _agent_id: &AgentId, _event: &ToolResultEvent) {}

    fn on_loop_end(&self, _agent_id: &AgentId, _summary: &LoopEndSummary) {}
}

struct McpProgressSink {
    peer: Peer<RoleServer>,
    token: ProgressToken,
    progress: AtomicU64,
    last_snapshot_len: Mutex<HashMap<String, usize>>,
}

impl McpProgressSink {
    fn new(peer: Peer<RoleServer>, token: ProgressToken) -> Self {
        Self {
            peer,
            token,
            progress: AtomicU64::new(0),
            last_snapshot_len: Mutex::new(HashMap::new()),
        }
    }

    fn notify(&self, message: String) {
        let progress = self.progress.fetch_add(1, Ordering::SeqCst) + 1;
        let peer = self.peer.clone();
        let token = self.token.clone();
        tokio::spawn(async move {
            let _ = peer
                .notify_progress(
                    ProgressNotificationParam::new(token, progress as f64).with_message(message),
                )
                .await;
        });
    }
}

impl LoopEventSink for McpProgressSink {
    fn on_turn_start(&self, agent_id: &AgentId, turn: u32) {
        if let Ok(mut lengths) = self.last_snapshot_len.lock() {
            lengths.insert(agent_id.0.clone(), 0);
        }
        self.notify(format!("turn_started:{turn}"));
    }

    fn on_assistant_message(&self, agent_id: &AgentId, text: &str) {
        let delta = {
            let Ok(mut lengths) = self.last_snapshot_len.lock() else {
                return;
            };
            let previous = *lengths.get(&agent_id.0).unwrap_or(&0);
            lengths.insert(agent_id.0.clone(), text.len());
            if previous >= text.len() || !text.is_char_boundary(previous) {
                return;
            }
            text[previous..].to_string()
        };
        self.notify(format!("text_delta:{delta}"));
    }

    fn on_assistant_reasoning(&self, _agent_id: &AgentId, _text: &str) {}

    fn on_tool_result(&self, _agent_id: &AgentId, event: &ToolResultEvent) {
        let status = if event.is_error {
            "failed"
        } else {
            "succeeded"
        };
        self.notify(format!("tool:{}:{status}", event.tool_name));
    }

    fn on_loop_end(&self, _agent_id: &AgentId, _summary: &LoopEndSummary) {}
}

#[derive(Clone)]
struct McpEndpointAuth {
    bearer_token: Arc<str>,
    allowed_origins: Arc<HashSet<String>>,
}

async fn authorize_mcp(
    State(auth): State<McpEndpointAuth>,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let path = request.uri().path().to_string();
    let has_auth = request.headers().get(header::AUTHORIZATION).is_some();

    // 非 UTF-8 的 Origin 维持硬拒绝（fail closed）：读都读不出来的来源
    // 不能悄悄混过白名单，且日志要能和“来源不在白名单”区分开。
    let mut origin: Option<&str> = None;
    if let Some(raw_origin) = request.headers().get(header::ORIGIN) {
        let origin_str = match raw_origin.to_str() {
            Ok(origin_str) => origin_str,
            Err(_) => {
                tracing::warn!(
                    endpoint = %path,
                    "mcp request rejected: non-utf8 origin header (403)"
                );
                return Err(StatusCode::FORBIDDEN);
            }
        };
        if !auth.allowed_origins.contains(origin_str) {
            tracing::warn!(
                endpoint = %path,
                origin = %origin_str,
                "mcp request rejected: origin not allowed (403)"
            );
            return Err(StatusCode::FORBIDDEN);
        }
        origin = Some(origin_str);
    }

    let authorized = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .map(|token| token == auth.bearer_token.as_ref())
        .unwrap_or(false);
    if !authorized {
        tracing::warn!(
            endpoint = %path,
            has_auth_header = has_auth,
            origin = ?origin,
            "mcp request rejected: invalid or missing bearer token (401)"
        );
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(next.run(request).await)
}

/// 兼容跳过 initialize 的客户端：无 session id 的非 initialize 请求，
/// 先自动向同端点发一次 initialize 拿 session id，注入请求头后转发。
///
/// - session id 不写回响应头：此类客户端不能被假定会处理 404 并重新
///   握手，会话生命周期由本中间件全权管理；
/// - session id 按 endpoint 缓存复用，免握手请求不会各自新建无人回收的
///   SDK 会话；缓存会话已消失（404）时清缓存补握手；
/// - 补握手按 endpoint 串行化（拿锁后双检缓存），否则并发拨号各建会话，
///   只有最后一个进缓存，其余泄漏；
/// - GET（SSE 流）/DELETE（终止会话）没有补握手语义，放行；
/// - 补握手失败时降级为原样转发，由下游返回既有错误。
#[derive(Clone)]
struct AutoInitState {
    client: reqwest::Client,
    local_base_url: String,
    endpoint_path: &'static str,
    session_cache: Arc<Mutex<Option<String>>>,
    /// 串行化补握手拨号，避免并发拨号各自建会话泄漏。
    handshake_lock: Arc<tokio::sync::Mutex<()>>,
}

const AUTO_INIT_BODY_LIMIT: usize = 8 * 1024 * 1024;

fn cached_session(state: &AutoInitState) -> Option<String> {
    state
        .session_cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

fn store_cached_session(state: &AutoInitState, session_id: &str) {
    *state
        .session_cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(session_id.to_owned());
}

fn clear_cached_session(state: &AutoInitState) {
    *state
        .session_cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

fn is_initialize_request(body_bytes: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(body_bytes)
        .ok()
        .and_then(|value| {
            value
                .get("method")
                .and_then(|method| method.as_str())
                .map(|method| method == "initialize")
        })
        .unwrap_or(false)
}

/// 向同端点发一次 initialize；成功返回 (session id, 合法头值)，失败返回
/// None 由调用方降级转发。
async fn dial_initialize(
    client: &reqwest::Client,
    init_url: &str,
    auth_header: Option<HeaderValue>,
    endpoint: &'static str,
) -> Option<(String, HeaderValue)> {
    let init_body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": "auto-init",
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "auto-initialize", "version": "1.0"}
        }
    });
    let mut init_req = client
        .post(init_url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(&init_body);
    if let Some(auth) = auth_header {
        init_req = init_req.header(header::AUTHORIZATION, auth);
    }
    let session = match init_req.send().await {
        Ok(resp) => resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .and_then(|sid| HeaderValue::from_str(sid).ok().map(|h| (sid.to_owned(), h))),
        Err(err) => {
            tracing::warn!(%err, endpoint, "auto-initialize request failed");
            return None;
        }
    };
    if session.is_none() {
        tracing::warn!(endpoint, "auto-initialize returned no usable session id");
    }
    session
}

/// 补握手临界区内的“取或建会话”：拿锁后双检缓存（排除本请求刚 404 掉
/// 的失效 id），命中则复用，否则拨号重建。锁只覆盖取或建会话，不覆盖
/// 向下游的转发；返回可直接注入的会话头值。
async fn acquire_auto_session(
    state: &AutoInitState,
    stale_session: Option<&str>,
    auth_header: Option<HeaderValue>,
) -> Option<HeaderValue> {
    let _guard = state.handshake_lock.lock().await;
    if let Some(session_header) = cached_session(state)
        .filter(|cached| stale_session != Some(cached.as_str()))
        .and_then(|cached| HeaderValue::from_str(&cached).ok())
    {
        return Some(session_header);
    }
    clear_cached_session(state);
    let init_url = format!("{}{}", state.local_base_url, state.endpoint_path);
    let (sid, session_header) =
        dial_initialize(&state.client, &init_url, auth_header, state.endpoint_path).await?;
    tracing::info!(endpoint = state.endpoint_path, %sid, "auto-initialize succeeded");
    store_cached_session(state, &sid);
    Some(session_header)
}

async fn auto_initialize_mcp(
    State(state): State<AutoInitState>,
    request: Request,
    next: Next,
) -> Response {
    // 已有 session id → 直接放行
    if request.headers().get("mcp-session-id").is_some() {
        return next.run(request).await;
    }

    // GET/DELETE 语义上不适用自动握手：GET 是客户端主动开的 SSE 流、
    // DELETE 是终止会话，直接放行由下游返回原有错误。
    if matches!(*request.method(), Method::GET | Method::DELETE) {
        return next.run(request).await;
    }

    let (mut parts, body) = request.into_parts();
    let body_bytes = match to_bytes(body, AUTO_INIT_BODY_LIMIT).await {
        Ok(bytes) => bytes,
        Err(err) => {
            return Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(Body::from(format!("failed to read body: {err}")))
                .expect("valid response");
        }
    };

    if is_initialize_request(&body_bytes) {
        return next
            .run(Request::from_parts(parts, Body::from(body_bytes)))
            .await;
    }

    // 复用缓存会话；404（会话被终止等）记下失效 id，进临界区补握手。
    let mut stale_session: Option<String> = None;
    if let Some(cached) = cached_session(&state) {
        if let Ok(session_header) = HeaderValue::from_str(&cached) {
            let pristine_parts = parts.clone();
            parts.headers.insert("mcp-session-id", session_header);
            let request = Request::from_parts(parts, Body::from(body_bytes.clone()));
            let response = next.clone().run(request).await;
            if response.status() != StatusCode::NOT_FOUND {
                return response;
            }
            tracing::info!(
                endpoint = state.endpoint_path,
                "cached auto-initialize session is gone; re-initializing"
            );
            parts = pristine_parts;
        }
        stale_session = Some(cached);
    }

    let auth_header = parts.headers.get(header::AUTHORIZATION).cloned();
    let session_header = acquire_auto_session(&state, stale_session.as_deref(), auth_header).await;
    if let Some(session_header) = session_header {
        parts.headers.insert("mcp-session-id", session_header);
    }
    next.run(Request::from_parts(parts, Body::from(body_bytes)))
        .await
}

const ACCESS_LOG_BODY_LIMIT: usize = 8 * 1024 * 1024;
const ACCESS_LOG_PREVIEW_LEN: usize = 2048;
const HAS_SESSION_ID_PREVIEW_LEN: usize = 64;

// 截取 UTF-8 字符串到指定字节长度（不切断多字节字符）
fn truncate_utf8(bytes: &[u8], max_len: usize) -> String {
    if bytes.len() <= max_len {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut end = max_len;
    while end > 0 && std::str::from_utf8(&bytes[..end]).is_err() {
        end -= 1;
    }
    let mut s = String::from_utf8_lossy(&bytes[..end]).into_owned();
    s.push_str("...(truncated)");
    s
}

// 换行转义为字面文本，保证每条 access log 单行
fn escape_body(s: &str) -> String {
    s.replace('\r', "\\r").replace('\n', "\\n")
}

fn has_session_label(header: Option<&HeaderValue>) -> String {
    match header {
        Some(value) => {
            let text = truncate_utf8(value.as_bytes(), HAS_SESSION_ID_PREVIEW_LEN);
            if text.is_empty() {
                "true(mcp-session-id:{empty})".to_owned()
            } else {
                format!("true(mcp-session-id:{text})")
            }
        }
        None => "false".to_owned(),
    }
}

const UNKNOWN_CLIENT_IP: &str = "unknown";

fn client_ip_label(extensions: &Extensions) -> String {
    extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip().to_string())
        .unwrap_or_else(|| UNKNOWN_CLIENT_IP.to_owned())
}

/// 一条 access log 的全部字段。响应体是流式转发的，日志要等流结束才能
/// 输出，字段先挂起在 tee 流上。
struct AccessLogPending {
    method: Method,
    path: String,
    client_ip: String,
    jsonrpc_method: Option<String>,
    has_session: String,
    status: StatusCode,
    start: Instant,
    req_body_log: String,
}

/// 响应体的流式 tee：数据帧原样转发，同时把前 ACCESS_LOG_PREVIEW_LEN
/// 字节累积下来做日志预览；流结束（含出错/被丢弃）时输出访问日志。
/// 因为从不整体缓冲响应体，SSE 保持流式语义，且任何预览采集的失败都
/// 不会改写已经生成成功的响应。
struct AccessLogTee {
    inner: BodyDataStream,
    captured: Vec<u8>,
    pending: Option<AccessLogPending>,
}

impl AccessLogTee {
    fn emit(&mut self, outcome: &'static str) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        let elapsed = pending.start.elapsed();
        let resp_body_log = escape_body(&truncate_utf8(&self.captured, ACCESS_LOG_PREVIEW_LEN));
        tracing::info!(
            method = %pending.method,
            path = %pending.path,
            client_ip = %pending.client_ip,
            jsonrpc_method = ?pending.jsonrpc_method,
            has_session = %pending.has_session,
            status = %pending.status,
            ?elapsed,
            req_body = %pending.req_body_log,
            resp_body = %resp_body_log,
            outcome,
            "mcp access log"
        );
    }
}

// BodyDataStream（及其内部的 axum Body）均为 Unpin，无需 pin 投影。
impl Stream for AccessLogTee {
    type Item = Result<Bytes, axum::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        match Pin::new(&mut this.inner).poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                if this.captured.len() < ACCESS_LOG_PREVIEW_LEN {
                    let remaining = ACCESS_LOG_PREVIEW_LEN - this.captured.len();
                    let take = remaining.min(chunk.len());
                    this.captured.extend_from_slice(&chunk[..take]);
                }
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(err))) => {
                this.emit("response stream errored");
                Poll::Ready(Some(Err(err)))
            }
            Poll::Ready(None) => {
                this.emit("completed");
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for AccessLogTee {
    fn drop(&mut self) {
        // 客户端提前断开时 hyper 会直接丢弃响应体，此时也把日志补上。
        if self.pending.is_some() {
            self.emit("response stream dropped early");
        }
    }
}

// 记录每个 MCP 请求/响应的 method、path、jsonrpc method、body 预览、状态和耗时。
// 仅在 `--log-file` 启用时挂载（位于鉴权层内侧）。请求体读取后重组转发；
// 响应体用流式 tee 转发并采样预览，预览只截前 ACCESS_LOG_PREVIEW_LEN 字节，
// 不会因响应超过任何上限而失败。
async fn access_log_mcp(request: Request, next: Next) -> Response {
    let start = Instant::now();
    let method = request.method().clone();
    let path = request.uri().path().to_string();

    let (parts, body) = request.into_parts();
    let (jsonrpc_method, req_body_log, body) = match to_bytes(body, ACCESS_LOG_BODY_LIMIT).await {
        Ok(bytes) => {
            let jsonrpc_method = serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .and_then(|value| {
                    value
                        .get("method")
                        .and_then(|method| method.as_str())
                        .map(str::to_owned)
                });
            let log = escape_body(&truncate_utf8(&bytes, ACCESS_LOG_PREVIEW_LEN));
            (jsonrpc_method, log, Body::from(bytes))
        }
        Err(err) => {
            tracing::warn!(%err, %path, "mcp request body too large to read for access log");
            return Response::builder()
                .status(StatusCode::PAYLOAD_TOO_LARGE)
                .body(Body::from(format!("request body too large: {err}")))
                .expect("valid response");
        }
    };
    let has_session = has_session_label(parts.headers.get("mcp-session-id"));
    let client_ip = client_ip_label(&parts.extensions);

    let request = Request::from_parts(parts, body);
    let response = next.run(request).await;

    let (resp_parts, resp_body) = response.into_parts();
    let tee = AccessLogTee {
        inner: resp_body.into_data_stream(),
        captured: Vec::new(),
        pending: Some(AccessLogPending {
            method,
            path,
            client_ip,
            jsonrpc_method,
            has_session,
            status: resp_parts.status,
            start,
            req_body_log,
        }),
    };
    Response::from_parts(resp_parts, Body::from_stream(tee))
}

#[cfg(test)]
#[path = "../../../tests/unit/serverside/mcp_server_test.rs"]
mod tests;
