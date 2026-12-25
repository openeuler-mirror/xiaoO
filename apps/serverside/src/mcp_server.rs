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
    model::{Implementation, ProtocolVersion, ServerCapabilities, ServerInfo},
    tool, tool_handler, tool_router, Json, ServerHandler,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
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
use xiaoo_shared::max_uninterruptible_tool_timeout_ms;

const CHATBOT_INSTANCE_ID: &str = "chatbot";
const AGENT_INSTANCE_ID: &str = "agent";
const AGENT_POLL_AFTER_MS: u64 = 30_000;
const CHATBOT_POLL_AFTER_MS: u64 = 5_000;
const COMPLETED_OPERATIONS_PER_SESSION: usize = 16;
const COMPLETED_OPERATION_RETENTION: Duration = Duration::from_secs(10 * 60);
// 取消后的收敛宽限：clamp(最坏不可中断工具耗时 + 余量, 下限, 上限)，推导见 docs/mcp.md 的
// "Wind-down backstop"。
const CANCEL_WIND_DOWN_GRACE_FLOOR: Duration = Duration::from_secs(15 * 60);
const CANCEL_WIND_DOWN_MARGIN: Duration = Duration::from_secs(5 * 60);
const CANCEL_WIND_DOWN_GRACE_CEILING: Duration = Duration::from_secs(60 * 60);
// detach 记账硬上限：回合远超任何合法收敛时间仍不结束时撤销记账，让会话可休眠。
const DETACHED_TURN_MAX_LIFETIME: Duration = Duration::from_secs(2 * 60 * 60);

/// 收敛宽限按进程缓存：env 只读一次、被硬上限 clamp 的告警只打一条。
fn cancel_wind_down_grace() -> Duration {
    static GRACE: OnceLock<Duration> = OnceLock::new();
    *GRACE.get_or_init(|| {
        let uninterruptible = Duration::from_millis(max_uninterruptible_tool_timeout_ms());
        let grace = CANCEL_WIND_DOWN_GRACE_FLOOR
            .max(uninterruptible.saturating_add(CANCEL_WIND_DOWN_MARGIN));
        if grace > CANCEL_WIND_DOWN_GRACE_CEILING {
            tracing::warn!(
                derived_secs = grace.as_secs(),
                ceiling_secs = CANCEL_WIND_DOWN_GRACE_CEILING.as_secs(),
                "cancelled-operation wind-down grace exceeded the hard ceiling and was clamped; the backstop may fire before a legitimately winding-down turn finishes"
            );
            return CANCEL_WIND_DOWN_GRACE_CEILING;
        }
        grace
    })
}

/// 操作记录缺失或注册表锁中毒时写进错误块的 session 占位;空串会让
/// "Session ID: " 行在日志里读起来像被截断,而不是"查不到"。
const UNKNOWN_OPERATION_SESSION_ID: &str = "<unknown>";

#[derive(Clone)]
struct McpRuntimeState {
    session_service: Arc<dyn SessionService>,
    session_store: Arc<dyn SessionStore>,
    chatbot_workspace: PathBuf,
    agent_role: Option<String>,
    operations: Arc<McpOperationRegistry>,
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

    fn poll_after_ms(self) -> u64 {
        match self {
            Self::Chatbot => CHATBOT_POLL_AFTER_MS,
            Self::Agent => AGENT_POLL_AFTER_MS,
        }
    }

    fn status_tool(self) -> &'static str {
        match self {
            Self::Chatbot => "chat_status",
            Self::Agent => "agent_status",
        }
    }

    fn cancel_tool(self) -> &'static str {
        match self {
            Self::Chatbot => "chat_cancel",
            Self::Agent => "agent_cancel",
        }
    }
}

/// 会话上有本端点在途操作时的话术，`register` 与 `start_mcp_operation` 共用。
fn busy_error(endpoint: McpEndpoint, session_id: &str, operation_id: &str) -> String {
    format!(
        "session `{session_id}` is busy; poll {} with operation_id `{operation_id}`, or call {} with the same operation_id to stop it",
        endpoint.status_tool(),
        endpoint.cancel_tool()
    )
}

/// 会话上仍有已 detach、回合未结束的操作时的话术；刻意不复用 `busy_error`：detach 的操作已落
/// done，再让客户端去轮询或取消它只会得到误导。
fn detached_error(session_id: &str, operation_ids: &[String]) -> String {
    let operation_ids = operation_ids
        .iter()
        .map(|operation_id| format!("`{operation_id}`"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "session `{session_id}` is still winding down a cancelled turn (detached operation_id: {operation_ids}); retry after it has finished"
    )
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
struct OperationStatusInput {
    /// Operation ID returned by this endpoint's submit tool (`chat` / `agent`).
    operation_id: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
struct McpUsage {
    /// Input tokens reported for this turn.
    #[schemars(schema_with = "nonnegative_integer_schema")]
    prompt_tokens: u64,
    /// `prompt_tokens` describes a history that no longer exists.
    prompt_tokens_stale: bool,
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
            prompt_tokens_stale: result.last_token_usage_stale,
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

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum McpOperationPhase {
    Queued,
    Running,
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
struct McpRunningSnapshot {
    /// Whether the operation is waiting to start or actively running.
    phase: McpOperationPhase,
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
struct McpOperationOutput {
    /// ID of this background operation; pass it to this endpoint's status tool.
    operation_id: String,
    /// xiaoO application session ID. Pass it to the next call to continue.
    session_id: String,
    /// True when this call created the session; false if the turn failed before
    /// the session was persisted.
    created: bool,
    #[serde(flatten)]
    detail: McpOperationDetail,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
enum McpOperationDetail {
    Running {
        #[schemars(schema_with = "nonnegative_integer_schema")]
        poll_after_ms: u64,
        snapshot: McpRunningSnapshot,
        /// True once the turn's cancellation token has fired for this operation.
        cancel_requested: bool,
    },
    Done {
        /// Assistant reply: the complete result only when `outcome` is `complete`, possibly
        /// partial for max_turns_reached / budget_exhausted / cancelled, empty when `failed`.
        reply: String,
        /// Turn outcome: complete, max_turns_reached, budget_exhausted, cancelled, or failed.
        outcome: String,
        /// Token accounting for this turn; absent when the turn failed.
        usage: Option<McpUsage>,
        /// Failure detail; set only when `outcome` is `failed`.
        error: Option<String>,
        /// True when the turn's cancellation token had fired for this operation, captured
        /// before the token is dropped at completion.
        cancel_requested: bool,
        /// True while the wind-down backstop has released this operation and its turn is still
        /// winding down; flips to false once that turn ends and the session accepts new operations.
        turn_detached: bool,
    },
}

/// 取消工具的应答：只回执"取消是否被受理"，状态与结果一律仍由状态工具给出。
#[derive(Debug, Serialize, JsonSchema)]
struct McpCancelAck {
    /// ID of the operation this cancellation request targets.
    operation_id: String,
    /// xiaoO application session ID the operation belongs to.
    session_id: String,
    /// Operation state at the moment of the call: `running` or `done`.
    state: McpCancelState,
    /// True once the turn's cancellation token has fired for this operation, by an earlier
    /// call or another cancellation path.
    cancel_requested: bool,
    /// True only when this call fired the token; false means the call was a no-op.
    newly_fired: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum McpCancelState {
    Running,
    Done,
}

struct McpOperationRegistry {
    inner: Mutex<McpOperationRegistryInner>,
}

#[derive(Default)]
struct McpOperationRegistryInner {
    operations: HashMap<String, McpOperationRecord>,
    active_by_session: HashMap<String, String>,
    completed_by_session: HashMap<String, VecDeque<String>>,
    /// 兜底 detach 之后、回合仍未结束的操作：session_id -> (operation_id -> detach 时刻)。
    detached_by_session: HashMap<String, HashMap<String, Instant>>,
}

impl McpOperationRegistryInner {
    /// 会话上属于本端点的在途操作；跨端点视作无，由 prepare_mcp_turn 的
    /// "belongs to a different endpoint" 拒绝接管。
    fn active_record(
        &self,
        endpoint: McpEndpoint,
        session_id: &str,
    ) -> Option<&McpOperationRecord> {
        let operation_id = self.active_by_session.get(session_id)?;
        self.operations
            .get(operation_id)
            .filter(|record| record.endpoint == endpoint)
    }

    /// 撤销单个 detach 记账，返回其 detach 时刻；会话下再无记账时连会话键一起删掉。记账是
    /// `turn_detached` 的唯一真相，撤销时同步清掉记录上的标志，客户端才看得到翻转。
    fn forget_detached(&mut self, session_id: &str, operation_id: &str) -> Option<Instant> {
        let operations = self.detached_by_session.get_mut(session_id)?;
        let detached_at = operations.remove(operation_id);
        if operations.is_empty() {
            self.detached_by_session.remove(session_id);
        }
        if detached_at.is_some() {
            if let Some(record) = self.operations.get_mut(operation_id) {
                if let McpOperationState::Done { turn_detached, .. } = &mut record.state {
                    *turn_detached = false;
                }
            }
        }
        detached_at
    }

    /// 撤销超过 `DETACHED_TURN_MAX_LIFETIME` 的 detach 记账，返回被撤销的条目（warn 由调用方
    /// 在锁外打）。
    fn expire_detached(&mut self, now: Instant) -> Vec<(String, String, Instant)> {
        let expired: Vec<(String, String, Instant)> = self
            .detached_by_session
            .iter()
            .flat_map(|(session_id, operations)| {
                operations.iter().map(move |(operation_id, detached_at)| {
                    (session_id.clone(), operation_id.clone(), *detached_at)
                })
            })
            .filter(|(_, _, detached_at)| {
                now.saturating_duration_since(*detached_at) >= DETACHED_TURN_MAX_LIFETIME
            })
            .collect();
        for (session_id, operation_id, _) in &expired {
            self.forget_detached(session_id, operation_id);
        }
        expired
    }

    /// 会话上已 detach、回合仍未结束的操作 id，升序返回以保证错误文案确定。
    fn detached_operation_ids(&self, session_id: &str) -> Vec<String> {
        let mut operation_ids: Vec<String> = self
            .detached_by_session
            .get(session_id)
            .map(|operations| operations.keys().cloned().collect())
            .unwrap_or_default();
        operation_ids.sort();
        operation_ids
    }
}

struct McpOperationRecord {
    operation_id: String,
    session_id: String,
    workspace: PathBuf,
    created: bool,
    endpoint: McpEndpoint,
    state: McpOperationState,
    cancellation_token: Option<CancellationToken>,
    /// 回合令牌是否已点火；`complete()` 落 done 后仍要能回答"是否被取消过"。
    cancel_requested: bool,
    completion_tx: watch::Sender<bool>,
    next_poll_at: Instant,
    completed_at: Option<Instant>,
}

enum McpOperationState {
    Running(McpRunningSnapshot),
    Done {
        reply: String,
        outcome: String,
        usage: Option<McpUsage>,
        error: Option<String>,
        turn_detached: bool,
    },
}

#[derive(Clone)]
struct ActiveMcpOperation {
    operation_id: String,
    workspace: PathBuf,
}

enum McpStatusPoll {
    Ready(McpOperationOutput),
    Wait {
        completion_rx: watch::Receiver<bool>,
        delay: Duration,
    },
}

impl Default for McpOperationRegistry {
    fn default() -> Self {
        Self {
            inner: Mutex::new(McpOperationRegistryInner::default()),
        }
    }
}

impl McpOperationRegistry {
    fn active_for_session(
        &self,
        endpoint: McpEndpoint,
        session_id: &str,
    ) -> Option<ActiveMcpOperation> {
        let inner = self.inner.lock().ok()?;
        let record = inner.active_record(endpoint, session_id)?;
        Some(ActiveMcpOperation {
            operation_id: record.operation_id.clone(),
            workspace: record.workspace.clone(),
        })
    }

    /// 回收前的保守判定：会话上有在途操作、有已 detach 但回合未结束的操作（或锁中毒）时
    /// 返回 true——busy 已释放而回合还在跑时休眠会把回合从脚下抽走。
    fn has_active_operation(&self, session_id: &str) -> bool {
        match self.inner.lock() {
            Ok(inner) => {
                inner.active_by_session.contains_key(session_id)
                    || inner.detached_by_session.contains_key(session_id)
            }
            Err(_) => true,
        }
    }

    /// 兜底 detach 记账：回合仍在跑，reaper 侧必须继续视作"有在途操作"。
    fn mark_detached(&self, session_id: &str, operation_id: &str) {
        let Ok(mut inner) = self.inner.lock() else {
            tracing::error!(
                session_id = %session_id,
                operation_id = %operation_id,
                "mcp operation registry lock poisoned; the detached turn is no longer protected from idle hibernation"
            );
            return;
        };
        inner
            .detached_by_session
            .entry(session_id.to_string())
            .or_default()
            .insert(operation_id.to_string(), Instant::now());
    }

    /// 回合真正结束后撤销该操作的记账；同会话上其他 detach 记账不受影响。
    fn clear_detached(&self, session_id: &str, operation_id: &str) {
        let detached_at = {
            let Ok(mut inner) = self.inner.lock() else {
                return;
            };
            let Some(detached_at) = inner.forget_detached(session_id, operation_id) else {
                return;
            };
            detached_at
        };
        // 锁外打日志：`--log-file` 下落盘是同步的。
        tracing::debug!(
            session_id = %session_id,
            operation_id = %operation_id,
            detached_secs = Instant::now()
                .saturating_duration_since(detached_at)
                .as_secs(),
            "detached MCP turn finished; dropping the detach bookkeeping"
        );
    }

    /// 清理超过硬上限的 detach 记账（reaper 每轮调用），逐条 warn 打在锁外。
    fn reap_detached(&self) {
        let now = Instant::now();
        let expired = {
            let Ok(mut inner) = self.inner.lock() else {
                return;
            };
            inner.expire_detached(now)
        };
        for (session_id, operation_id, detached_at) in &expired {
            tracing::warn!(
                session_id = %session_id,
                operation_id = %operation_id,
                detached_secs = now.saturating_duration_since(*detached_at).as_secs(),
                "detached MCP turn outlived the bookkeeping cap; dropping the entry so the session can hibernate again (the turn itself is not aborted)"
            );
        }
    }

    fn register(
        &self,
        endpoint: McpEndpoint,
        session_id: String,
        workspace: PathBuf,
        created: bool,
    ) -> Result<(String, CancellationToken, McpOperationOutput), String> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "mcp operation registry is unavailable".to_string())?;
        let busy_operation_id = inner
            .active_record(endpoint, &session_id)
            .map(|record| record.operation_id.clone());
        if let Some(operation_id) = busy_operation_id {
            return Err(busy_error(endpoint, &session_id, &operation_id));
        }
        // 已 detach、回合仍在跑的操作同样挡住新操作：busy 已释放而回合还占着 session actor，
        // 记账在回合真正结束时撤销，拒绝期就是回合实际还在跑的那段时间。
        let detached_operation_ids = inner.detached_operation_ids(&session_id);
        if !detached_operation_ids.is_empty() {
            return Err(detached_error(&session_id, &detached_operation_ids));
        }

        let poll_after_ms = endpoint.poll_after_ms();
        let operation_id = format!("mcp_op_{}", uuid::Uuid::new_v4());
        let cancellation_token = CancellationToken::new();
        let (completion_tx, _completion_rx) = watch::channel(false);
        let record = McpOperationRecord {
            operation_id: operation_id.clone(),
            session_id: session_id.clone(),
            workspace,
            created,
            endpoint,
            state: McpOperationState::Running(McpRunningSnapshot {
                phase: McpOperationPhase::Queued,
                current_turn: None,
                last_text: None,
                updated_at_ms: current_time_ms(),
            }),
            cancellation_token: Some(cancellation_token.clone()),
            cancel_requested: false,
            completion_tx,
            next_poll_at: Instant::now() + Duration::from_millis(poll_after_ms),
            completed_at: None,
        };
        let output = record.output();
        inner.operations.insert(operation_id.clone(), record);
        inner
            .active_by_session
            .insert(session_id, operation_id.clone());
        Ok((operation_id, cancellation_token, output))
    }

    fn poll(&self, endpoint: McpEndpoint, operation_id: &str) -> Result<McpStatusPoll, String> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "mcp operation registry is unavailable".to_string())?;
        let record = inner
            .operations
            .get_mut(operation_id)
            .filter(|record| record.endpoint == endpoint)
            .ok_or_else(|| format!("unknown or expired operation_id `{operation_id}`"))?;
        if matches!(record.state, McpOperationState::Done { .. }) {
            return Ok(McpStatusPoll::Ready(record.output()));
        }

        let poll_after_ms = record.endpoint.poll_after_ms();
        let now = Instant::now();
        if now >= record.next_poll_at {
            record.next_poll_at = now + Duration::from_millis(poll_after_ms);
            return Ok(McpStatusPoll::Ready(record.output()));
        }
        Ok(McpStatusPoll::Wait {
            completion_rx: record.completion_tx.subscribe(),
            delay: record.next_poll_at.saturating_duration_since(now),
        })
    }

    /// 请求取消在途操作：只点火 token，不改 `state`、不清 busy、不推进 `next_poll_at`，回合
    /// 自行收敛后由 `complete()` 落 done；未知 / 已回收 / 跨端点 id 与 `poll` 共用同一句错误。
    /// 完整语义见 docs/mcp.md。
    fn cancel(&self, endpoint: McpEndpoint, operation_id: &str) -> Result<McpCancelAck, String> {
        let ack = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "mcp operation registry is unavailable".to_string())?;
            let record = inner
                .operations
                .get_mut(operation_id)
                .filter(|record| record.endpoint == endpoint)
                .ok_or_else(|| format!("unknown or expired operation_id `{operation_id}`"))?;
            // 令牌可能已被别的路径点燃（HTTP `CancelActiveTurn`、会话强关），已完成操作亦然。
            let newly_fired = record
                .cancellation_token
                .as_ref()
                .is_some_and(|token| !token.is_cancelled());
            if let Some(token) = record.cancellation_token.as_ref() {
                token.cancel();
                record.cancel_requested = true;
            }
            McpCancelAck {
                operation_id: record.operation_id.clone(),
                session_id: record.session_id.clone(),
                state: match &record.state {
                    McpOperationState::Running(_) => McpCancelState::Running,
                    McpOperationState::Done { .. } => McpCancelState::Done,
                },
                cancel_requested: record.cancel_requested,
                newly_fired,
            }
        };
        // 取消会终止一个可能已产生副作用的回合，必须留痕；日志写在锁外。
        if ack.newly_fired {
            tracing::info!(
                endpoint = %endpoint.instance_id(),
                operation_id = %ack.operation_id,
                session_id = %ack.session_id,
                state = ?ack.state,
                "mcp operation cancel requested"
            );
        } else {
            tracing::debug!(
                endpoint = %endpoint.instance_id(),
                operation_id = %ack.operation_id,
                session_id = %ack.session_id,
                state = ?ack.state,
                "mcp operation cancel was a no-op"
            );
        }
        Ok(ack)
    }

    fn mark_running(&self, operation_id: &str, turn: u32) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let Some(record) = inner.operations.get_mut(operation_id) else {
            return;
        };
        let McpOperationState::Running(snapshot) = &mut record.state else {
            return;
        };
        snapshot.phase = McpOperationPhase::Running;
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
        let McpOperationState::Running(snapshot) = &mut record.state else {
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
            false,
        );
    }

    /// 回合若在建会话前失败，注册时返回的 session_id 并未落库，按存储实况改写。
    fn mark_session_not_created(&self, operation_id: &str) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let Some(record) = inner.operations.get_mut(operation_id) else {
            return;
        };
        record.created = false;
    }

    /// `turn_detached` 为真表示兜底超时收尾：busy 已释放，但回合仍在 actor 里收敛。
    async fn complete_failure(&self, operation_id: &str, error: String, turn_detached: bool) {
        let (session_id, current_turn) = match self.inner.lock() {
            Ok(inner) => match inner.operations.get(operation_id) {
                Some(record) => {
                    let current_turn = match &record.state {
                        McpOperationState::Running(snapshot) => snapshot.current_turn,
                        McpOperationState::Done { .. } => None,
                    };
                    (record.session_id.clone(), current_turn)
                }
                None => (UNKNOWN_OPERATION_SESSION_ID.to_string(), None),
            },
            Err(_) => (UNKNOWN_OPERATION_SESSION_ID.to_string(), None),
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
        // 失败态不给半截文本：last_text 只是单个轮次的中间产物，细节一律走 error。
        self.complete(
            operation_id,
            String::new(),
            "failed".to_string(),
            None,
            Some(error),
            turn_detached,
        );
    }

    fn complete(
        &self,
        operation_id: &str,
        reply: String,
        outcome: String,
        usage: Option<McpUsage>,
        error: Option<String>,
        turn_detached: bool,
    ) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let Some(record) = inner.operations.get_mut(operation_id) else {
            return;
        };
        let session_id = record.session_id.clone();
        // 丢弃令牌前按令牌实况固化，覆盖其他取消路径点燃的令牌。
        record.cancel_requested = record.cancel_requested_effective();
        record.state = McpOperationState::Done {
            reply,
            outcome,
            usage,
            error,
            turn_detached,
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

impl McpOperationRecord {
    /// 对外的"取消已发生"事实：记录级标志与令牌实况取或。
    fn cancel_requested_effective(&self) -> bool {
        self.cancel_requested
            || self
                .cancellation_token
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
    }

    fn output(&self) -> McpOperationOutput {
        let detail = match &self.state {
            McpOperationState::Running(snapshot) => McpOperationDetail::Running {
                poll_after_ms: self.endpoint.poll_after_ms(),
                snapshot: snapshot.clone(),
                cancel_requested: self.cancel_requested_effective(),
            },
            McpOperationState::Done {
                reply,
                outcome,
                usage,
                error,
                turn_detached,
            } => McpOperationDetail::Done {
                reply: reply.clone(),
                outcome: outcome.clone(),
                usage: usage.clone(),
                error: error.clone(),
                cancel_requested: self.cancel_requested,
                turn_detached: *turn_detached,
            },
        };
        McpOperationOutput {
            operation_id: self.operation_id.clone(),
            session_id: self.session_id.clone(),
            created: self.created,
            detail,
        }
    }
}

/// 把 MCP 操作失败的完整错误链落盘到共享 error.log(块头
/// `source=mcp_operation`),块框架与权限策略由共享写入器统一,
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
    match append_error_log_block(log_path, "mcp_operation", &body) {
        Ok(()) => Some(()),
        Err(e) => {
            tracing::error!("Failed to write MCP operation error log: {e}");
            None
        }
    }
}

async fn poll_mcp_operation(
    operations: &McpOperationRegistry,
    endpoint: McpEndpoint,
    operation_id: &str,
) -> Result<McpOperationOutput, String> {
    loop {
        match operations.poll(endpoint, operation_id)? {
            McpStatusPoll::Ready(output) => return Ok(output),
            McpStatusPoll::Wait {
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

/// 状态工具与取消工具共用的入参校验：空白 `operation_id` 一律按工具错误拒绝。
fn normalize_operation_id(raw: &str) -> Result<&str, String> {
    let operation_id = raw.trim();
    if operation_id.is_empty() {
        return Err("operation_id must not be empty".to_string());
    }
    Ok(operation_id)
}

async fn poll_status_operation(
    state: &McpRuntimeState,
    endpoint: McpEndpoint,
    input: OperationStatusInput,
) -> Result<Json<McpOperationOutput>, String> {
    let operation_id = normalize_operation_id(&input.operation_id)?;
    poll_mcp_operation(&state.operations, endpoint, operation_id)
        .await
        .map(Json)
}

/// 取消工具的处理体：与轮询共用入参与错误措辞，但**不等待**——点火 token 后立即返回回执。
fn cancel_mcp_operation(
    state: &McpRuntimeState,
    endpoint: McpEndpoint,
    input: OperationStatusInput,
) -> Result<Json<McpCancelAck>, String> {
    let operation_id = normalize_operation_id(&input.operation_id)?;
    state.operations.cancel(endpoint, operation_id).map(Json)
}

/// 端点 instructions 按句分行（`concat!`）便于评审；rmcp 的 `#[tool]` 描述只接受字面量。
const CHATBOT_INSTRUCTIONS: &str = concat!(
    "Web-only chatbot endpoint. ",
    "Call chat with message and no session_id to create a conversation. ",
    "chat returns immediately with state=running and an operation_id. ",
    "Wait at least poll_after_ms, then call chat_status until state=done; ",
    "the server also holds early status requests until the interval elapses or the operation finishes. ",
    "Never treat running.snapshot.last_text as final. ",
    "When state is done, check outcome and error first: reply is the complete result only when outcome is complete; ",
    "for max_turns_reached, budget_exhausted, and cancelled it may be a partial reply and must not be treated as an answer; ",
    "when outcome is failed, reply is empty and error explains the failure. ",
    "Call chat_cancel with the operation_id to request cancellation of a running operation; ",
    "it returns immediately with an acknowledgement only and the operation stays running until the turn winds down, ",
    "so keep polling chat_status until state=done. ",
    "A done operation with turn_detached was released while its turn keeps winding down; ",
    "a new operation on that session is rejected until that turn finishes. ",
    "Do not call chat again for the same session until the current operation is done. ",
    "Reuse the returned session_id for later messages. ",
    "This endpoint cannot access local files or run commands.",
);

const AGENT_INSTRUCTIONS: &str = concat!(
    "Full local agent endpoint. ",
    "Call agent with message plus an absolute existing workspace and no session_id to create a session. ",
    "agent returns immediately with state=running and an operation_id. ",
    "Wait at least poll_after_ms, then call agent_status until state=done; ",
    "the server also holds early status requests until the interval elapses or the operation finishes. ",
    "Never treat running.snapshot.last_text as final. ",
    "When state is done, check outcome and error first: reply is the complete result only when outcome is complete; ",
    "for max_turns_reached, budget_exhausted, and cancelled it may be a partial reply and must not be treated as an answer; ",
    "when outcome is failed, reply is empty and error explains the failure. ",
    "Call agent_cancel with the operation_id to request cancellation of a running operation; ",
    "it returns immediately with an acknowledgement only and the operation stays running until the turn winds down, ",
    "so keep polling agent_status until state=done. ",
    "A done operation with turn_detached was released while its turn keeps winding down; ",
    "a new operation on that session is rejected until that turn finishes. ",
    "Do not call agent again for the same session until the current operation is done. ",
    "Reuse the returned session_id for later operations; workspace may then be omitted, or must match the original binding. ",
    "The agent runs with the daemon Unix user's effective permissions.",
);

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
        description = "Start a web-only xiaoO chatbot turn and return immediately. It can use web_search and webfetch, but has no file, shell, skill, plugin, planning, or subagent access. Omit session_id to start; the result is running with an operation_id; poll chat_status until state is done before sending another message in the same session."
    )]
    async fn chat(
        &self,
        Parameters(input): Parameters<ChatInput>,
    ) -> Result<Json<McpOperationOutput>, String> {
        start_mcp_operation(
            &self.state,
            McpEndpoint::Chatbot,
            input.message,
            input.session_id,
            None,
        )
        .await
        .map(Json)
    }

    // 与 agent_status 的描述须逐字一致（rmcp 的 `#[tool]` 只接受字面量），由测试锁定。
    #[tool(
        name = "chat_status",
        description = "Poll an operation from this endpoint's submit tool; do not poll before poll_after_ms. \
                       While running, last_text is only the latest root-agent turn. \
                       When done, read outcome first: reply is complete only for outcome complete, may be partial \
                       for max_turns_reached, budget_exhausted and cancelled, and empty with error for failed. \
                       cancel_requested is true in both states once the turn's cancellation token fired, by this \
                       endpoint's cancel tool or by another cancellation path. \
                       turn_detached is true when the wind-down backstop released the operation while the turn \
                       keeps running."
    )]
    async fn chat_status(
        &self,
        Parameters(input): Parameters<OperationStatusInput>,
    ) -> Result<Json<McpOperationOutput>, String> {
        poll_status_operation(&self.state, McpEndpoint::Chatbot, input).await
    }

    // 描述按端点名出自己的状态工具，由测试锁定"只提本端点工具"这一隔离性质。
    #[tool(
        name = "chat_cancel",
        description = "Request cancellation of an operation from this endpoint's submit tool. \
                       It returns at once with operation_id, session_id, state, cancel_requested and newly_fired \
                       only, never the reply or snapshot; keep polling chat_status until done. \
                       newly_fired is false when the call was a no-op, so a repeat cancel is distinguishable from \
                       a first one. The outcome is usually cancelled but may be complete. \
                       An unknown, expired or other-endpoint operation_id is an error."
    )]
    async fn chat_cancel(
        &self,
        Parameters(input): Parameters<OperationStatusInput>,
    ) -> Result<Json<McpCancelAck>, String> {
        cancel_mcp_operation(&self.state, McpEndpoint::Chatbot, input)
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
            .with_instructions(CHATBOT_INSTRUCTIONS)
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
    ) -> Result<Json<McpOperationOutput>, String> {
        let workspace = input.workspace.as_deref().map(PathBuf::from);
        start_mcp_operation(
            &self.state,
            McpEndpoint::Agent,
            input.message,
            input.session_id,
            workspace,
        )
        .await
        .map(Json)
    }

    #[tool(
        name = "agent_status",
        description = "Poll an operation from this endpoint's submit tool; do not poll before poll_after_ms. \
                       While running, last_text is only the latest root-agent turn. \
                       When done, read outcome first: reply is complete only for outcome complete, may be partial \
                       for max_turns_reached, budget_exhausted and cancelled, and empty with error for failed. \
                       cancel_requested is true in both states once the turn's cancellation token fired, by this \
                       endpoint's cancel tool or by another cancellation path. \
                       turn_detached is true when the wind-down backstop released the operation while the turn \
                       keeps running."
    )]
    async fn agent_status(
        &self,
        Parameters(input): Parameters<OperationStatusInput>,
    ) -> Result<Json<McpOperationOutput>, String> {
        poll_status_operation(&self.state, McpEndpoint::Agent, input).await
    }

    #[tool(
        name = "agent_cancel",
        description = "Request cancellation of an operation from this endpoint's submit tool. \
                       It returns at once with operation_id, session_id, state, cancel_requested and newly_fired \
                       only, never the reply or snapshot; keep polling agent_status until done. \
                       newly_fired is false when the call was a no-op, so a repeat cancel is distinguishable from \
                       a first one. The outcome is usually cancelled but may be complete. \
                       An unknown, expired or other-endpoint operation_id is an error."
    )]
    async fn agent_cancel(
        &self,
        Parameters(input): Parameters<OperationStatusInput>,
    ) -> Result<Json<McpCancelAck>, String> {
        cancel_mcp_operation(&self.state, McpEndpoint::Agent, input)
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
            .with_instructions(AGENT_INSTRUCTIONS)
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
    let operations = Arc::new(McpOperationRegistry::default());
    spawn_idle_reaper(
        session_store.clone(),
        session_control_plane,
        operations.clone(),
        config.idle_timeout_secs,
        config.reaper_interval_secs,
    );
    let state = McpRuntimeState {
        session_service,
        session_store,
        chatbot_workspace: config.chatbot_workspace,
        agent_role: config.agent_role,
        operations,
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
    operations: Arc<McpOperationRegistry>,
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
                operations.reap_expired_completed(COMPLETED_OPERATION_RETENTION);
            if expired_operations > 0 {
                tracing::debug!(
                    expired_operations,
                    "removed expired completed MCP operations"
                );
            }
            // detach 记账同样按硬上限回收：回合永久挂起时不能让会话永不休眠。
            operations.reap_detached();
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
                // 刚注册的操作会话记录仍是 idle；有在途操作或已 detach 回合的会话不休眠。
                if operations.has_active_operation(&record.session_id) {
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
    normalized_session_id: Option<String>,
    supplied_workspace: Option<PathBuf>,
) -> Result<PreparedMcpTurn, String> {
    let message = message.trim();
    if message.is_empty() {
        return Err("message must not be empty".to_string());
    }

    let (session_id, created, workspace, runtime_profile_id) = match normalized_session_id {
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

async fn start_mcp_operation(
    state: &McpRuntimeState,
    endpoint: McpEndpoint,
    message: String,
    supplied_session_id: Option<String>,
    supplied_workspace: Option<PathBuf>,
) -> Result<McpOperationOutput, String> {
    let normalized_session_id = normalize_session_id(supplied_session_id)?;
    if let Some(session_id) = normalized_session_id.as_deref() {
        if let Some(active) = state.operations.active_for_session(endpoint, session_id) {
            validate_active_workspace(supplied_workspace.as_deref(), active.workspace.as_path())?;
            return Err(busy_error(endpoint, session_id, &active.operation_id));
        }
    }

    let prepared = prepare_mcp_turn(
        state,
        endpoint,
        message,
        normalized_session_id,
        supplied_workspace,
    )
    .await?;
    let (operation_id, cancellation_token, initial_output) = state.operations.register(
        endpoint,
        prepared.session_id.clone(),
        prepared.workspace,
        prepared.created,
    )?;
    let progress_sink: Arc<dyn LoopEventSink> = Arc::new(McpOperationProgressSink::new(
        state.operations.clone(),
        operation_id.clone(),
    ));
    let session_service = state.session_service.clone();
    let session_store = state.session_store.clone();
    let request = prepared.request;
    let session_id = prepared.session_id;
    let created = prepared.created;
    // 取消后回合仍可能迟迟不落 done，会话会在注册表里永久 busy：回合令牌一旦被点燃（取消工具、
    // HTTP `CancelActiveTurn`、会话强关点燃的是同一枚令牌），宽限内不落 done 就按失败收尾并
    // 释放 busy。语义见 docs/mcp.md 的 "Wind-down backstop"；宽限到期**不 abort**（`worker`
    // 串着 backend lease、会话落库与 memory 写入），detach 必须记账，否则 reaper 会把会话从
    // 回合脚下休眠掉。
    let turn_token = cancellation_token.clone();
    let mut worker = tokio::spawn(async move {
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
    let operations = state.operations.clone();
    let wind_down_grace = cancel_wind_down_grace();
    tokio::spawn(async move {
        // 两层 select 都用 `biased` 并把 worker 放首位：避免同一轮 poll 里把已到手的回合
        // 误判成兜底超时。
        let joined = tokio::select! {
            biased;
            joined = &mut worker => Some(joined),
            _ = turn_token.cancelled() => {
                tokio::select! {
                    biased;
                    joined = &mut worker => Some(joined),
                    _ = tokio::time::sleep(wind_down_grace) => {
                        tracing::warn!(
                            operation_id = %operation_id,
                            session_id = %session_id,
                            grace_secs = wind_down_grace.as_secs(),
                            "cancelled MCP operation did not wind down within the grace period; releasing the session and detaching the waiting task"
                        );
                        None
                    }
                }
            }
        };
        let (failure, turn_detached) = match joined {
            Some(Ok(Ok(result))) => {
                operations.complete_success(&operation_id, result);
                return;
            }
            Some(Ok(Err(error))) => {
                let detail = error.to_string();
                tracing::warn!(
                    operation_id = %operation_id,
                    error = %detail,
                    "background MCP operation failed"
                );
                (detail, false)
            }
            Some(Err(error)) => {
                tracing::error!(
                    operation_id = %operation_id,
                    error = %error,
                    "background MCP operation terminated unexpectedly"
                );
                ("mcp operation terminated unexpectedly".to_string(), false)
            }
            None => {
                // 兜底：不 abort、不再等待结果，按失败收尾并释放 busy；回合仍在 actor 里收敛，
                // 先记 detach 账，再把句柄交给一个只为撤销记账而等结束的任务。
                operations.mark_detached(&session_id, &operation_id);
                let detached = operations.clone();
                let detached_session = session_id.clone();
                let detached_operation = operation_id.clone();
                tokio::spawn(async move {
                    let _ = worker.await;
                    detached.clear_detached(&detached_session, &detached_operation);
                });
                (
                    format!(
                        "cancelled operation did not wind down within {}s; the operation was released and marked failed while the runtime turn keeps winding down",
                        wind_down_grace.as_secs()
                    ),
                    true,
                )
            }
        };
        // 回合在建会话前失败时 session 并未落库，按存储实况改写 created；detach 兜底不适用
        // （回合仍在跑、可能稍后才落库）。
        if !turn_detached && created && session_store.load(&session_id).await.is_none() {
            operations.mark_session_not_created(&operation_id);
        }
        operations
            .complete_failure(&operation_id, failure, turn_detached)
            .await;
    });
    Ok(initial_output)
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

fn validate_active_workspace(supplied: Option<&Path>, bound: &Path) -> Result<(), String> {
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

struct McpOperationProgressSink {
    operations: Arc<McpOperationRegistry>,
    operation_id: String,
    root_agent_id: Mutex<Option<String>>,
}

impl McpOperationProgressSink {
    fn new(operations: Arc<McpOperationRegistry>, operation_id: String) -> Self {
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

impl LoopEventSink for McpOperationProgressSink {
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
