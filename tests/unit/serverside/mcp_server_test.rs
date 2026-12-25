use super::*;
use async_trait::async_trait;
use axum::body::{to_bytes, Body};
use axum::http::Request as HttpRequest;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;
use tokio::sync::Semaphore;
use tower::ServiceExt;
use xiaoo_api::chat::{FeatureFlags, TokenBudgetConfig};
use xiaoo_shared::gateway::{
    InMemorySessionStore, SessionControlPlane, SessionRuntimeSnapshot, SessionServiceError,
};

struct MockSessions;

fn mock_turn_result() -> AppTurnResult {
    AppTurnResult {
        total_token_usage: Default::default(),
        last_token_usage: Default::default(),
        last_token_usage_stale: false,
        cache_write_tokens: 0,
        raw_reply: "mock reply".to_string(),
        visible_reply: "mock reply".to_string(),
        messages: Vec::new(),
        prompt_tokens: 3,
        completion_tokens: 2,
        reasoning_tokens: 1,
        total_tokens: 5,
        cached_tokens: 0,
        estimated_input_tokens: 3,
        outcome: xiaoo_shared::gateway::TurnOutcome::Complete,
        hook_actions: Vec::new(),
    }
}

#[async_trait]
impl SessionService for MockSessions {
    async fn run_turn(
        &self,
        _request: AppTurnRequest,
    ) -> Result<AppTurnResult, SessionServiceError> {
        Ok(mock_turn_result())
    }
}

#[async_trait]
impl SessionControlPlane for MockSessions {}

/// 阻塞回合：等 `release` 放行才返回；`cancellable` 为真时取消令牌一点火就返回 `cancelled`。
struct BlockingSessions {
    started: Arc<Semaphore>,
    release: Arc<Semaphore>,
    cancellable: bool,
}

/// 取消后的回合结果：`outcome=cancelled`，`reply` 是半截文本。
fn cancelled_turn_result() -> AppTurnResult {
    AppTurnResult {
        raw_reply: "partial".to_string(),
        visible_reply: "partial".to_string(),
        outcome: xiaoo_shared::gateway::TurnOutcome::Cancelled,
        ..mock_turn_result()
    }
}

#[async_trait]
impl SessionService for BlockingSessions {
    async fn run_turn(
        &self,
        _request: AppTurnRequest,
    ) -> Result<AppTurnResult, SessionServiceError> {
        self.started.add_permits(1);
        let permit = self.release.acquire().await.expect("release semaphore");
        permit.forget();
        Ok(mock_turn_result())
    }

    async fn run_turn_with_interaction(
        &self,
        request: AppTurnRequest,
        event_sink: Option<Arc<dyn LoopEventSink>>,
        _interaction_handle: Option<Arc<dyn xiaoo_api::interaction::InteractionHandle>>,
        _channel_file_sender: Option<Arc<dyn xiaoo_shared::channels::ChannelFileSender>>,
        cancellation_token: Option<CancellationToken>,
        _tool_event_sink: Option<Arc<dyn xiaoo_api::events::ToolEventSink>>,
    ) -> Result<AppTurnResult, SessionServiceError> {
        if let Some(sink) = event_sink {
            let root = AgentId("core".to_string());
            sink.on_turn_start(&root, 1);
            sink.on_assistant_message(&root, "working");
        }
        if !self.cancellable {
            return self.run_turn(request).await;
        }
        self.started.add_permits(1);
        cancellation_token
            .expect("MCP turns always carry a cancellation token")
            .cancelled()
            .await;
        Ok(cancelled_turn_result())
    }
}

struct TerminalErrorSessions {
    panic: bool,
}

#[async_trait]
impl SessionService for TerminalErrorSessions {
    async fn run_turn(
        &self,
        _request: AppTurnRequest,
    ) -> Result<AppTurnResult, SessionServiceError> {
        if self.panic {
            panic!("intentional background task panic");
        }
        Err(SessionServiceError::CoreRun {
            message: "private backend failure".to_string(),
        })
    }
}

/// 生产 `poll` 在轮询窗口内只返回 `Wait`，进度用例直接读注册表记录。
fn running_output(operations: &McpOperationRegistry, operation_id: &str) -> McpOperationOutput {
    let inner = operations.inner.lock().expect("registry lock");
    inner
        .operations
        .get(operation_id)
        .expect("operation record")
        .output()
}

#[test]
fn agent_workspace_must_be_absolute_and_existing() {
    assert!(canonicalize_agent_workspace(Path::new("relative")).is_err());
    assert!(canonicalize_agent_workspace(Path::new("/definitely/not/a/xiaoo/workspace")).is_err());

    let workspace = TempDir::new().expect("temp workspace");
    assert_eq!(
        canonicalize_agent_workspace(workspace.path()).expect("valid workspace"),
        workspace
            .path()
            .canonicalize()
            .expect("canonical workspace")
    );
}

#[test]
fn empty_supplied_session_id_is_rejected() {
    assert!(normalize_session_id(Some("  ".to_string())).is_err());
    assert_eq!(normalize_session_id(None).expect("new session"), None);
}

#[test]
fn operation_schema_has_only_portable_integer_types() {
    let schema = serde_json::to_value(schemars::schema_for!(McpOperationOutput))
        .expect("operation schema should serialize");
    let schema_text = schema.to_string();
    assert!(!schema_text.contains("uint64"), "{schema_text}");
    assert!(!schema_text.contains("uint32"), "{schema_text}");

    for field in [
        "prompt_tokens",
        "completion_tokens",
        "total_tokens",
        "estimated_input_tokens",
    ] {
        let field_schema = schema
            .pointer(&format!("/$defs/McpUsage/properties/{field}"))
            .unwrap_or_else(|| panic!("missing usage schema for {field}: {schema_text}"));
        assert_eq!(
            field_schema.get("type"),
            Some(&serde_json::json!("integer"))
        );
        assert_eq!(field_schema.get("minimum"), Some(&serde_json::json!(0)));
        assert!(field_schema.get("format").is_none(), "{field_schema}");
    }
}

#[test]
fn agent_progress_keeps_only_latest_root_turn_text() {
    let operations = Arc::new(McpOperationRegistry::default());
    let (operation_id, _cancel, _initial) = operations
        .register(
            McpEndpoint::Agent,
            "mcp_agent_progress".to_string(),
            PathBuf::from("/tmp"),
            true,
        )
        .expect("register operation");
    let sink = McpOperationProgressSink::new(operations.clone(), operation_id.clone());
    let root = AgentId("core".to_string());
    let subagent = AgentId("subagent-1".to_string());

    sink.on_turn_start(&root, 1);
    sink.on_assistant_message(&root, "first partial");
    sink.on_assistant_message(&root, "first complete");
    sink.on_assistant_message(&subagent, "subagent private text");
    sink.on_assistant_reasoning(&root, "private reasoning");
    sink.on_tool_result(
        &root,
        &ToolResultEvent {
            call_id: "call-1".to_string(),
            tool_name: "bash".to_string(),
            output_preview: "private output".to_string(),
            is_error: false,
            args_preview: "private args".to_string(),
        },
    );

    let first =
        serde_json::to_value(running_output(&operations, &operation_id)).expect("serialize status");
    assert_eq!(first["snapshot"]["current_turn"], 1);
    assert_eq!(first["snapshot"]["last_text"], "first complete");
    let first_text = first.to_string();
    assert!(!first_text.contains("subagent private"), "{first_text}");
    assert!(!first_text.contains("private reasoning"), "{first_text}");
    assert!(!first_text.contains("private output"), "{first_text}");
    assert!(!first_text.contains("private args"), "{first_text}");
    assert!(!first_text.contains("bash"), "{first_text}");

    sink.on_turn_start(&root, 2);
    let before_new_text =
        serde_json::to_value(running_output(&operations, &operation_id)).expect("serialize status");
    assert_eq!(before_new_text["snapshot"]["current_turn"], 2);
    assert_eq!(before_new_text["snapshot"]["last_text"], "first complete");

    sink.on_assistant_message(&root, "second turn");
    let second =
        serde_json::to_value(running_output(&operations, &operation_id)).expect("serialize status");
    assert_eq!(second["snapshot"]["last_text"], "second turn");
}

#[test]
fn registry_rejects_busy_session_and_retains_latest_sixteen_results() {
    let operations = McpOperationRegistry::default();
    let workspace = PathBuf::from("/tmp");
    let (active_id, _cancel, _initial) = operations
        .register(
            McpEndpoint::Agent,
            "mcp_agent_retention".to_string(),
            workspace.clone(),
            true,
        )
        .expect("first operation");
    let busy = operations
        .register(
            McpEndpoint::Agent,
            "mcp_agent_retention".to_string(),
            workspace.clone(),
            false,
        )
        .expect_err("active session must be busy");
    assert!(busy.contains(&active_id), "{busy}");
    assert!(busy.contains("agent_status"), "{busy}");
    operations.complete_success(&active_id, mock_turn_result());

    let mut operation_ids = vec![active_id];
    for _ in 0..COMPLETED_OPERATIONS_PER_SESSION {
        let (operation_id, _cancel, _initial) = operations
            .register(
                McpEndpoint::Agent,
                "mcp_agent_retention".to_string(),
                workspace.clone(),
                false,
            )
            .expect("next operation");
        operations.complete_success(&operation_id, mock_turn_result());
        operation_ids.push(operation_id);
    }

    assert!(operations
        .poll(McpEndpoint::Agent, &operation_ids[0])
        .is_err());
    for operation_id in &operation_ids[1..] {
        assert!(
            operations.poll(McpEndpoint::Agent, operation_id).is_ok(),
            "{operation_id}"
        );
    }
}

#[test]
fn reaper_removes_ten_minute_old_results_and_empty_session_indexes() {
    let operations = McpOperationRegistry::default();
    let workspace = PathBuf::from("/tmp");
    let completed_session = "mcp_agent_expired";
    let (completed_id, _cancel, _initial) = operations
        .register(
            McpEndpoint::Agent,
            completed_session.to_string(),
            workspace.clone(),
            true,
        )
        .expect("completed operation");
    operations.complete_success(&completed_id, mock_turn_result());
    {
        let mut inner = operations.inner.lock().expect("operation registry");
        inner
            .operations
            .get_mut(&completed_id)
            .expect("completed record")
            .completed_at = Instant::now().checked_sub(COMPLETED_OPERATION_RETENTION);
    }

    let (active_id, _cancel, _initial) = operations
        .register(
            McpEndpoint::Agent,
            "mcp_agent_active".to_string(),
            workspace,
            true,
        )
        .expect("active operation");
    assert_eq!(
        operations.reap_expired_completed(COMPLETED_OPERATION_RETENTION),
        1
    );
    assert!(operations.poll(McpEndpoint::Agent, &completed_id).is_err());
    assert!(operations.poll(McpEndpoint::Agent, &active_id).is_ok());
    let inner = operations.inner.lock().expect("operation registry");
    assert!(!inner.completed_by_session.contains_key(completed_session));
}

#[tokio::test]
async fn agent_operation_returns_immediately_and_can_be_polled_to_done() {
    let workspace = TempDir::new().expect("workspace");
    let started = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let state = McpRuntimeState {
        session_service: Arc::new(BlockingSessions {
            started: started.clone(),
            release: release.clone(),
            cancellable: false,
        }),
        session_store: Arc::new(InMemorySessionStore::default()),
        chatbot_workspace: workspace.path().to_path_buf(),
        agent_role: Some("diagnostician".to_string()),
        operations: Arc::new(McpOperationRegistry::default()),
    };

    let initial = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        start_mcp_operation(
            &state,
            McpEndpoint::Agent,
            "long task".to_string(),
            None,
            Some(workspace.path().to_path_buf()),
        ),
    )
    .await
    .expect("agent submission must return promptly")
    .expect("agent submission");
    let McpOperationOutput {
        operation_id,
        session_id,
        detail:
            McpOperationDetail::Running {
                poll_after_ms,
                snapshot,
                ..
            },
        ..
    } = initial
    else {
        panic!("initial state must be running");
    };
    assert_eq!(snapshot.phase, McpOperationPhase::Queued);
    assert_eq!(poll_after_ms, AGENT_POLL_AFTER_MS);

    let started_permit = tokio::time::timeout(std::time::Duration::from_secs(1), started.acquire())
        .await
        .expect("background operation should start")
        .expect("started semaphore");
    started_permit.forget();
    let running = running_output(&state.operations, &operation_id);
    let running_json = serde_json::to_value(running).expect("serialize running status");
    assert_eq!(running_json["state"], "running");
    assert_eq!(running_json["snapshot"]["phase"], "running");
    assert_eq!(running_json["snapshot"]["last_text"], "working");

    let busy = start_mcp_operation(
        &state,
        McpEndpoint::Agent,
        "another task".to_string(),
        Some(session_id),
        None,
    )
    .await
    .expect_err("same session must remain busy");
    assert!(busy.contains(&operation_id), "{busy}");
    assert!(busy.contains("agent_status"), "{busy}");
    assert!(busy.contains("agent_cancel"), "{busy}");

    let status_poll = poll_mcp_operation(&state.operations, McpEndpoint::Agent, &operation_id);
    tokio::pin!(status_poll);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), status_poll.as_mut())
            .await
            .is_err(),
        "an early running poll must be held by the server"
    );
    release.add_permits(1);
    let done = tokio::time::timeout(std::time::Duration::from_secs(1), status_poll.as_mut())
        .await
        .expect("completion should wake the held poll")
        .expect("polled operation status");
    let done_json = serde_json::to_value(done).expect("serialize done status");
    assert_eq!(done_json["state"], "done");
    assert_eq!(done_json["reply"], "mock reply");
    assert_eq!(done_json["outcome"], "complete");
    assert_eq!(done_json["usage"]["total_tokens"], 5);
    assert!(done_json["error"].is_null());
}

#[test]
fn poll_and_cancel_reject_empty_unknown_and_cross_endpoint_operation_ids() {
    let empty = normalize_operation_id("   ").expect_err("empty operation_id must be rejected");
    assert!(empty.contains("operation_id must not be empty"), "{empty}");

    let operations = McpOperationRegistry::default();
    let register = |endpoint, session: &str| {
        operations
            .register(endpoint, session.to_string(), PathBuf::from("/tmp"), true)
            .expect("register operation")
            .0
    };
    let chat_id = register(McpEndpoint::Chatbot, "mcp_chat_cross");
    let agent_id = register(McpEndpoint::Agent, "mcp_agent_cross");

    for (owner, other, operation_id) in [
        (McpEndpoint::Chatbot, McpEndpoint::Agent, &chat_id),
        (McpEndpoint::Agent, McpEndpoint::Chatbot, &agent_id),
    ] {
        for rejected in [
            operations.poll(other, operation_id).err(),
            operations.cancel(other, operation_id).err(),
        ] {
            let rejected = rejected.expect("cross endpoint operation must be rejected");
            assert!(
                rejected.contains("unknown or expired operation_id"),
                "{rejected}"
            );
        }
        assert!(operations.poll(owner, operation_id).is_ok());
        assert!(operations.cancel(owner, operation_id).is_ok());
    }

    for rejected in [
        operations
            .poll(McpEndpoint::Agent, "mcp_op_never_issued")
            .err(),
        operations
            .cancel(McpEndpoint::Agent, "mcp_op_never_issued")
            .err(),
    ] {
        let rejected = rejected.expect("never-issued operation must be rejected");
        assert!(
            rejected.contains("unknown or expired operation_id"),
            "{rejected}"
        );
    }
}

/// 取消只点火令牌：状态、busy 标记与下一次轮询窗口原样保留，回合收敛后由 `complete()` 落 done。
#[test]
fn cancel_fires_the_token_without_touching_state_busy_or_poll_window() {
    let operations = McpOperationRegistry::default();
    let session = "mcp_agent_cancel".to_string();
    let (operation_id, cancellation_token, _initial) = operations
        .register(
            McpEndpoint::Agent,
            session.clone(),
            PathBuf::from("/tmp"),
            true,
        )
        .expect("register operation");
    let next_poll_at = |operations: &McpOperationRegistry| {
        operations
            .inner
            .lock()
            .expect("registry lock")
            .operations
            .get(&operation_id)
            .expect("operation record")
            .next_poll_at
    };
    let poll_window_before = next_poll_at(&operations);
    assert!(!cancellation_token.is_cancelled());

    let cancelled = operations
        .cancel(McpEndpoint::Agent, &operation_id)
        .expect("cancel running operation");
    assert!(cancellation_token.is_cancelled());
    // 应答是最小回执：不含快照与回复，状态仍归状态工具。
    let cancelled_json = serde_json::to_value(cancelled).expect("serialize cancel ack");
    assert_eq!(cancelled_json["state"], "running");
    assert_eq!(cancelled_json["cancel_requested"], true);
    assert!(cancelled_json.get("snapshot").is_none(), "{cancelled_json}");
    assert!(cancelled_json.get("reply").is_none(), "{cancelled_json}");

    // 取消不改 state：仍停在 queued，只多出 cancel_requested。
    let after_cancel_json = serde_json::to_value(running_output(&operations, &operation_id))
        .expect("serialize running status after cancel");
    assert_eq!(after_cancel_json["state"], "running");
    assert_eq!(after_cancel_json["snapshot"]["phase"], "queued");
    assert_eq!(after_cancel_json["cancel_requested"], true);

    // 取消不推进轮询窗口：早到的 poll 仍被服务端 hold。
    assert!(matches!(
        operations
            .poll(McpEndpoint::Agent, &operation_id)
            .expect("poll after cancel"),
        McpStatusPoll::Wait { .. }
    ));
    assert_eq!(poll_window_before, next_poll_at(&operations));

    // 取消不释放 busy：回合收敛前同会话仍不可提交。
    let busy = operations
        .register(
            McpEndpoint::Agent,
            session.clone(),
            PathBuf::from("/tmp"),
            false,
        )
        .expect_err("cancelled operation stays busy until it completes");
    assert!(busy.contains(&operation_id), "{busy}");

    // 重复取消幂等；回合完成后记录落 done、标志跨 complete() 存活、会话释放。
    operations
        .cancel(McpEndpoint::Agent, &operation_id)
        .expect("repeat cancel is idempotent");
    operations.complete_success(&operation_id, cancelled_turn_result());
    let done = operations
        .cancel(McpEndpoint::Agent, &operation_id)
        .expect("cancel after completion is a no-op");
    let done_ack_json = serde_json::to_value(done).expect("serialize done ack");
    assert_eq!(done_ack_json["state"], "done");
    assert_eq!(done_ack_json["cancel_requested"], true);
    assert!(done_ack_json.get("outcome").is_none(), "{done_ack_json}");
    let McpStatusPoll::Ready(done) = operations
        .poll(McpEndpoint::Agent, &operation_id)
        .expect("poll after completion")
    else {
        panic!("a completed operation must poll ready immediately");
    };
    let done_json = serde_json::to_value(done).expect("serialize done status");
    assert_eq!(done_json["state"], "done");
    assert_eq!(done_json["outcome"], "cancelled");
    assert!(
        operations
            .active_for_session(McpEndpoint::Agent, &session)
            .is_none(),
        "completion must release the busy marker"
    );
}

/// 端到端：取消在途回合后状态工具给出 `outcome=cancelled`、半截 reply 原样带出，且 busy 标记释放。
#[tokio::test]
async fn cancel_stops_a_running_turn_and_reports_the_cancelled_outcome() {
    let workspace = TempDir::new().expect("workspace");
    let started = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let state = McpRuntimeState {
        session_service: Arc::new(BlockingSessions {
            started: started.clone(),
            release: release.clone(),
            cancellable: true,
        }),
        session_store: Arc::new(InMemorySessionStore::default()),
        chatbot_workspace: workspace.path().to_path_buf(),
        agent_role: None,
        operations: Arc::new(McpOperationRegistry::default()),
    };

    let initial = start_mcp_operation(
        &state,
        McpEndpoint::Agent,
        "long task".to_string(),
        None,
        Some(workspace.path().to_path_buf()),
    )
    .await
    .expect("agent submission");
    let operation_id = initial.operation_id.clone();
    let session_id = initial.session_id.clone();

    let started_permit = tokio::time::timeout(std::time::Duration::from_secs(1), started.acquire())
        .await
        .expect("background operation should start")
        .expect("started semaphore");
    started_permit.forget();

    let cancelled = cancel_mcp_operation(
        &state,
        McpEndpoint::Agent,
        OperationStatusInput {
            operation_id: operation_id.clone(),
        },
    )
    .expect("cancel must be accepted");
    let cancelled_json = serde_json::to_value(cancelled.0).expect("serialize cancel ack");
    assert_eq!(cancelled_json["state"], "running");
    assert_eq!(cancelled_json["cancel_requested"], true);

    let done = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        poll_mcp_operation(&state.operations, McpEndpoint::Agent, &operation_id),
    )
    .await
    .expect("cancelled operation should finish")
    .expect("operation status");
    let done_json = serde_json::to_value(done).expect("serialize done status");
    assert_eq!(done_json["state"], "done");
    assert_eq!(done_json["outcome"], "cancelled");
    assert_eq!(done_json["reply"], "partial");
    assert!(done_json["error"].is_null());
    assert!(
        state
            .operations
            .active_for_session(McpEndpoint::Agent, &session_id)
            .is_none(),
        "cancelled operation must release the session"
    );
}

/// XIAOO_ERROR_LOG 是进程级输入,同一测试二进制里的用例并行执行。
/// 触碰它的用例都先持有此锁,避免并行用例读到彼此的临时重定向。
static ERROR_LOG_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 断言 panic 时也能恢复进程级环境变量(TEMP 目录随用例一起销毁,
/// 残留的重定向会让后续用例把 error.log 写进已删除的路径)。
struct EnvVarGuard {
    key: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let previous = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, previous }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(value) => std::env::set_var(self.key, value),
            None => std::env::remove_var(self.key),
        }
    }
}

#[tokio::test]
async fn background_errors_and_panics_report_locating_details() {
    let _serial = ERROR_LOG_ENV_LOCK.lock().await;
    let log_dir = TempDir::new().expect("error log dir");
    let log_path = log_dir.path().join("error.log");
    let _error_log_env = EnvVarGuard::set("XIAOO_ERROR_LOG", &log_path);
    for should_panic in [false, true] {
        let workspace = TempDir::new().expect("workspace");
        let state = McpRuntimeState {
            session_service: Arc::new(TerminalErrorSessions {
                panic: should_panic,
            }),
            session_store: Arc::new(InMemorySessionStore::default()),
            chatbot_workspace: workspace.path().to_path_buf(),
            agent_role: None,
            operations: Arc::new(McpOperationRegistry::default()),
        };
        let initial = start_mcp_operation(
            &state,
            McpEndpoint::Agent,
            "failing task".to_string(),
            None,
            Some(workspace.path().to_path_buf()),
        )
        .await
        .expect("operation should be accepted");
        let operation_id = initial.operation_id.clone();
        // 服务端会 hold 早到的 poll 直到操作结束，一次调用即可拿到 done。
        let done = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            poll_mcp_operation(&state.operations, McpEndpoint::Agent, &operation_id),
        )
        .await
        .expect("operation should finish")
        .expect("operation status");
        let done_json = serde_json::to_value(done).expect("serialize failed status");
        assert_eq!(done_json["state"], "done");
        assert_eq!(done_json["outcome"], "failed");
        assert!(done_json["usage"].is_null());
        let error = done_json["error"].as_str().expect("failure error");
        if should_panic {
            assert!(
                error.contains("mcp operation terminated unexpectedly"),
                "{error}"
            );
            assert!(!error.contains("intentional background"), "{error}");
        } else {
            assert!(error.contains("private backend failure"), "{error}");
        }
        assert!(error.contains("details: "), "{error}");
        assert!(error.contains(&operation_id), "{error}");
    }
    let log = std::fs::read_to_string(&log_path).expect("error log written");
    assert!(log.contains("source=mcp_operation"), "{log}");
    assert!(log.contains("private backend failure"), "{log}");
    assert!(log.contains("Session ID: mcp_agent_"), "{log}");
    assert!(log.contains("Current Turn: <not started>"), "{log}");
}

#[test]
fn operation_error_log_block_contains_locating_details() {
    let dir = TempDir::new().expect("error log dir");
    let path = dir.path().join("error.log");
    write_operation_error_log(
        &path,
        "mcp_op_test",
        "mcp_agent_test",
        Some(3),
        "core runtime execution failed: LLM provider error: HTTP 500",
    )
    .expect("error log block written");
    let log = std::fs::read_to_string(&path).expect("read error log");
    assert!(log.contains("source=mcp_operation"), "{log}");
    assert!(log.contains("Operation ID: mcp_op_test"), "{log}");
    assert!(log.contains("Session ID: mcp_agent_test"), "{log}");
    assert!(log.contains("Current Turn: 3"), "{log}");
    assert!(
        log.contains("core runtime execution failed: LLM provider error: HTTP 500"),
        "{log}"
    );
}

fn session_record(
    session_id: &str,
    endpoint: McpEndpoint,
    workspace: PathBuf,
    runtime_profile_id: Option<&str>,
) -> SessionRecord {
    SessionRecord {
        session_id: session_id.to_string(),
        conversation_id: "conversation".to_string(),
        sender_id: "sender".to_string(),
        entry: GatewayEntryContext {
            kind: Some(GatewayEntryKind::Mcp),
            instance_id: Some(endpoint.instance_id().to_string()),
            runtime_profile_id: runtime_profile_id.map(ToString::to_string),
            build_tags: Vec::new(),
        },
        channel: None,
        channel_instance_id: None,
        status: SessionLifecycleStatus::Idle,
        runtime: SessionRuntimeSnapshot {
            agent_id: AgentId("core".to_string()),
            model: "test-model".to_string(),
            llm: None,
            system_prompt: "test".to_string(),
            feature_flags: FeatureFlags::default(),
            token_budget: TokenBudgetConfig {
                total_budget: 16_384,
                reserved_for_output: 2_048,
                reserved_for_system: 2_048,
                hard_limit_ratio: 1.0,
            },
            workspace_root: workspace,
            max_turns: None,
            tool_manifest: None,
            subagent_roles: BTreeMap::new(),
            bootstrap_binding: None,
        },
        backend_instance: None,
        paused_backend_checkpoint: None,
        loop_state: None,
        memory_snapshot: None,
        agents: BTreeMap::new(),
        subagent_state: Default::default(),
        last_error: None,
        parent_runtime_id: None,
        forked_from_checkpoint_id: None,
        created_at_ms: 1,
        updated_at_ms: 1,
    }
}

#[test]
fn existing_session_rejects_cross_endpoint_and_workspace_conflict() {
    let chatbot_workspace = TempDir::new().expect("chatbot workspace");
    let agent_workspace = TempDir::new().expect("agent workspace");
    let other_workspace = TempDir::new().expect("other workspace");
    let record = session_record(
        "mcp_agent_test",
        McpEndpoint::Agent,
        agent_workspace.path().canonicalize().expect("agent path"),
        None,
    );

    let cross_endpoint = validate_existing_session(
        McpEndpoint::Chatbot,
        &record,
        None,
        chatbot_workspace.path(),
    )
    .expect_err("cross endpoint session must be rejected");
    assert!(cross_endpoint.contains("different endpoint"));

    let conflict = validate_existing_session(
        McpEndpoint::Agent,
        &record,
        Some(other_workspace.path()),
        chatbot_workspace.path(),
    )
    .expect_err("workspace conflict must be rejected");
    assert!(conflict.contains("workspace conflicts"));

    let inherited =
        validate_existing_session(McpEndpoint::Agent, &record, None, chatbot_workspace.path())
            .expect("omitted workspace should inherit the session binding");
    assert_eq!(
        inherited,
        agent_workspace.path().canonicalize().expect("agent path")
    );
}

/// 默认测试路由：`local_base_url` 指向一个必然拒绝连接的地址，任何
/// 意外触发自动握手的用例都会走降级路径而不是悄悄依赖某个本机端口。
fn test_router(workspace: &Path) -> Router {
    test_router_with_options(workspace, "http://127.0.0.1:1".to_string(), false)
}

fn test_router_with_options(
    workspace: &Path,
    local_base_url: String,
    enable_access_log: bool,
) -> Router {
    let sessions = Arc::new(MockSessions);
    create_mcp_router(
        ResolvedMcpServerConfig {
            idle_timeout_secs: 3_600,
            session_keepalive_secs: 3_600,
            reaper_interval_secs: 3_600,
            allowed_origins: Vec::new(),
            chatbot_token: "chat-token".to_string(),
            chatbot_workspace: workspace.to_path_buf(),
            agent_token: "agent-token".to_string(),
            agent_role: None,
        },
        sessions.clone(),
        sessions,
        Arc::new(InMemorySessionStore::default()),
        None,
        local_base_url,
        enable_access_log,
    )
}

fn mcp_post(path: &str, token: Option<&str>, body: serde_json::Value) -> HttpRequest<Body> {
    let mut builder = HttpRequest::builder()
        .method("POST")
        .uri(path)
        .header(header::HOST, "daemon.example.com")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream");
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    builder.body(Body::from(body.to_string())).expect("request")
}

/// Standard JSON-RPC `initialize` request shared by the oneshot transport
/// tests; the h2c system test keeps its inline copy (distinct clientInfo).
fn initialize_body() -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "test", "version": "1"}
        }
    })
}

fn parse_mcp_response(body: &[u8]) -> serde_json::Value {
    if let Ok(value) = serde_json::from_slice(body) {
        return value;
    }
    let text = String::from_utf8_lossy(body);
    let data = text
        .lines()
        .filter_map(|line| {
            line.strip_prefix("data: ")
                .or_else(|| line.strip_prefix("data:"))
        })
        .map(str::trim)
        .find(|data| !data.is_empty())
        .unwrap_or_else(|| panic!("response is neither JSON nor SSE data: {text}"));
    serde_json::from_str(data)
        .unwrap_or_else(|error| panic!("invalid MCP SSE JSON ({error}): {text}"))
}

/// 轮询状态工具直到 state=done（服务端会 hold 早到的请求直到操作完成或窗口到期）。
async fn poll_until_done(
    router: &Router,
    request: impl Fn(i64) -> HttpRequest<Body>,
    tool: &str,
    operation_id: &str,
) -> serde_json::Value {
    for id in 0..20 {
        let polled = router
            .clone()
            .oneshot(request(id))
            .await
            .expect("status response");
        let body = to_bytes(polled.into_body(), 1024 * 1024)
            .await
            .expect("status body");
        let polled_json = parse_mcp_response(&body);
        let status = polled_json["result"]["structuredContent"].clone();
        if status["state"] == "done" {
            return status;
        }
    }
    panic!("{tool} should report operation `{operation_id}` as done")
}

#[tokio::test]
async fn mcp_transport_requires_endpoint_auth_and_lists_only_chat() {
    let workspace = TempDir::new().expect("workspace");
    let router = test_router(workspace.path());

    let unauthorized = router
        .clone()
        .oneshot(mcp_post("/mcp/chatbot", None, initialize_body()))
        .await
        .expect("response");
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

    let wrong_endpoint_token = router
        .clone()
        .oneshot(mcp_post(
            "/mcp/chatbot",
            Some("agent-token"),
            initialize_body(),
        ))
        .await
        .expect("response");
    assert_eq!(wrong_endpoint_token.status(), StatusCode::UNAUTHORIZED);

    let initialized = router
        .clone()
        .oneshot(mcp_post(
            "/mcp/chatbot",
            Some("chat-token"),
            initialize_body(),
        ))
        .await
        .expect("initialize response");
    if initialized.status() != StatusCode::OK {
        let status = initialized.status();
        let body = to_bytes(initialized.into_body(), 1024 * 1024)
            .await
            .expect("initialize error body");
        panic!(
            "initialize returned {status}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    let mcp_session_id = initialized
        .headers()
        .get("mcp-session-id")
        .expect("MCP session header")
        .to_str()
        .expect("session header UTF-8")
        .to_string();
    let initialize_body = to_bytes(initialized.into_body(), 1024 * 1024)
        .await
        .expect("initialize body");
    let initialize_body =
        String::from_utf8(initialize_body.to_vec()).expect("UTF-8 initialize body");
    assert!(
        initialize_body.contains("xiaoo-chatbot"),
        "{initialize_body}"
    );
    assert!(
        initialize_body.contains("Web-only chatbot"),
        "{initialize_body}"
    );

    let mut list_request = mcp_post(
        "/mcp/chatbot",
        Some("chat-token"),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }),
    );
    list_request.headers_mut().insert(
        "mcp-session-id",
        mcp_session_id.parse().expect("session header"),
    );
    list_request.headers_mut().insert(
        "mcp-protocol-version",
        "2025-11-25".parse().expect("protocol header"),
    );
    let listed = router
        .clone()
        .oneshot(list_request)
        .await
        .expect("tools/list response");
    assert_eq!(listed.status(), StatusCode::OK);
    let body = to_bytes(listed.into_body(), 1024 * 1024)
        .await
        .expect("response body");
    let body = String::from_utf8(body.to_vec()).expect("UTF-8 body");
    assert!(body.contains("\"name\":\"chat\""), "{body}");
    assert!(body.contains("\"name\":\"chat_status\""), "{body}");
    assert!(body.contains("\"name\":\"chat_cancel\""), "{body}");
    assert!(body.contains("web_search and webfetch"), "{body}");
    assert!(body.contains("no file, shell"), "{body}");
    assert!(body.contains("poll chat_status"), "{body}");
    assert!(!body.contains("read files"), "{body}");
    assert!(!body.contains("\"name\":\"agent\""), "{body}");
    assert!(!body.contains("\"name\":\"agent_status\""), "{body}");
    assert!(!body.contains("\"name\":\"agent_cancel\""), "{body}");

    // rmcp 的 `#[tool]` 只接受字面量，两个状态工具的描述只能各写一份，这里锁定逐字一致。
    let chatbot_status = ChatbotMcpServer::tool_router();
    let agent_status = AgentMcpServer::tool_router();
    assert_eq!(
        chatbot_status
            .get(McpEndpoint::Chatbot.status_tool())
            .and_then(|tool| tool.description.as_deref()),
        agent_status
            .get(McpEndpoint::Agent.status_tool())
            .and_then(|tool| tool.description.as_deref()),
        "chat_status and agent_status descriptions must stay verbatim identical"
    );
    // 取消描述按端点名出自己的状态工具：锁定"只提本端点工具"。
    let chatbot_cancel = chatbot_status
        .get(McpEndpoint::Chatbot.cancel_tool())
        .and_then(|tool| tool.description.as_deref())
        .expect("chat_cancel description");
    let agent_cancel = agent_status
        .get(McpEndpoint::Agent.cancel_tool())
        .and_then(|tool| tool.description.as_deref())
        .expect("agent_cancel description");
    assert!(chatbot_cancel.contains("chat_status"), "{chatbot_cancel}");
    assert!(!chatbot_cancel.contains("agent_"), "{chatbot_cancel}");
    assert!(agent_cancel.contains("agent_status"), "{agent_cancel}");
    assert!(!agent_cancel.contains("chat_"), "{agent_cancel}");

    let call = |id: i64, name: &str, arguments: serde_json::Value| {
        let mut request = mcp_post(
            "/mcp/chatbot",
            Some("chat-token"),
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            }),
        );
        request.headers_mut().insert(
            "mcp-session-id",
            mcp_session_id.parse().expect("session header"),
        );
        request.headers_mut().insert(
            "mcp-protocol-version",
            "2025-11-25".parse().expect("protocol header"),
        );
        request
    };
    let submitted = router
        .clone()
        .oneshot(call(3, "chat", serde_json::json!({"message": "hello"})))
        .await
        .expect("chat submission response");
    assert_eq!(submitted.status(), StatusCode::OK);
    let submitted_body = to_bytes(submitted.into_body(), 1024 * 1024)
        .await
        .expect("submission body");
    let submitted_json = parse_mcp_response(&submitted_body);
    let submitted_output = submitted_json["result"]["structuredContent"].clone();
    assert_eq!(submitted_output["state"], "running");
    assert_eq!(submitted_output["snapshot"]["phase"], "queued");
    assert_eq!(submitted_output["poll_after_ms"], CHATBOT_POLL_AFTER_MS);
    let operation_id = submitted_output["operation_id"]
        .as_str()
        .expect("operation ID")
        .to_string();
    let session_id = submitted_output["session_id"]
        .as_str()
        .expect("session ID")
        .to_string();
    assert!(session_id.starts_with("mcp_chat_"), "{session_id}");

    let final_status = poll_until_done(
        &router,
        |id: i64| {
            call(
                id,
                "chat_status",
                serde_json::json!({"operation_id": operation_id}),
            )
        },
        "chat_status",
        &operation_id,
    )
    .await;
    assert_eq!(final_status["reply"], "mock reply");
    assert_eq!(final_status["outcome"], "complete");
    assert_eq!(final_status["usage"]["total_tokens"], 5);
}

#[tokio::test]
async fn browser_origin_is_denied_by_default() {
    let workspace = TempDir::new().expect("workspace");
    let router = test_router(workspace.path());
    let mut request = mcp_post("/mcp/chatbot", Some("chat-token"), initialize_body());
    request
        .headers_mut()
        .insert(header::ORIGIN, "https://example.com".parse().unwrap());
    let response = router.oneshot(request).await.expect("response");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn auth_covers_stream_get_and_session_delete() {
    let workspace = TempDir::new().expect("workspace");
    let router = test_router(workspace.path());
    for method in ["GET", "DELETE"] {
        let request = HttpRequest::builder()
            .method(method)
            .uri("/mcp/chatbot")
            .header(header::HOST, "localhost")
            .body(Body::empty())
            .expect("request");
        let response = router.clone().oneshot(request).await.expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{method}");
    }
}

#[tokio::test]
async fn non_utf8_origin_is_rejected_without_bypassing_the_allowlist() {
    let workspace = TempDir::new().expect("workspace");
    let router = test_router(workspace.path());
    let mut request = mcp_post("/mcp/chatbot", Some("chat-token"), initialize_body());
    request.headers_mut().insert(
        header::ORIGIN,
        axum::http::HeaderValue::from_bytes(&[0xff, 0xfe]).expect("opaque origin header"),
    );
    let response = router.oneshot(request).await.expect("response");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

/// 回归：访问日志层必须位于鉴权层内侧——未授权的超大请求体直接被 401
/// 拒绝，而不是先按访问日志的 8MB 上限缓冲成 413。
#[tokio::test]
async fn access_log_rejects_unauthorized_oversized_bodies_before_buffering() {
    let workspace = TempDir::new().expect("workspace");
    let router = test_router_with_options(workspace.path(), "http://127.0.0.1:1".to_string(), true);
    let oversized = vec![b'x'; 9 * 1024 * 1024];
    let request = HttpRequest::builder()
        .method("POST")
        .uri("/mcp/chatbot")
        .header(header::HOST, "localhost")
        .body(Body::from(oversized))
        .expect("request");
    let response = router.oneshot(request).await.expect("response");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[test]
fn access_log_preview_helpers_truncate_and_escape() {
    // 多字节字符不被切断
    assert_eq!(
        super::truncate_utf8("中文abc".as_bytes(), 4),
        "中...(truncated)"
    );
    assert_eq!(super::truncate_utf8("中文abc".as_bytes(), 64), "中文abc");
    // 换行转义保证单行日志
    assert_eq!(super::escape_body("a\r\nb"), "a\\r\\nb");
}

#[test]
fn access_log_has_session_label_formats_header_value() {
    use axum::http::HeaderValue;

    assert_eq!(super::has_session_label(None), "false");
    assert_eq!(
        super::has_session_label(Some(&HeaderValue::from_static(""))),
        "true(mcp-session-id:{empty})"
    );
    assert_eq!(
        super::has_session_label(Some(&HeaderValue::from_static("mcp_chat_42"))),
        "true(mcp-session-id:mcp_chat_42)"
    );
    let obs_text = HeaderValue::from_bytes(&[0xff, 0xff]).expect("obs-text header value");
    assert_eq!(
        super::has_session_label(Some(&obs_text)),
        "true(mcp-session-id:\u{fffd}\u{fffd})"
    );
}

/// 回环代理：把 auto-initialize 拨号转发给真实 listener，并记录拨号次数
/// 与 session id，供测试观测补握手行为。
#[derive(Clone)]
struct AutoInitDialProxy {
    real_base: String,
    http: reqwest::Client,
    dials: Arc<AtomicUsize>,
    sessions: Arc<Mutex<Vec<String>>>,
}

async fn forward_auto_init_dial(
    State(proxy): State<AutoInitDialProxy>,
    request: Request,
) -> Response {
    proxy.dials.fetch_add(1, Ordering::SeqCst);
    let (parts, body) = request.into_parts();
    let body_bytes = to_bytes(body, super::AUTO_INIT_BODY_LIMIT)
        .await
        .expect("proxy request body");
    let mut forwarded = proxy
        .http
        .post(format!("{}{}", proxy.real_base, parts.uri.path()))
        .body(body_bytes.to_vec());
    for (name, value) in parts.headers.iter() {
        // Host 与 Content-Length 由 reqwest 按目标 URL/体重写，不转发。
        let name = name.as_str();
        if name == "host" || name == "content-length" {
            continue;
        }
        forwarded = forwarded.header(name.to_owned(), value.clone());
    }
    let response = forwarded.send().await.expect("forward auto-init dial");
    let session_id = response
        .headers()
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let status = StatusCode::from_u16(response.status().as_u16()).expect("forwarded status");
    let mut builder = Response::builder().status(status);
    if let Some(session_id) = session_id {
        proxy
            .sessions
            .lock()
            .expect("proxy sessions mutex")
            .push(session_id.clone());
        builder = builder.header("mcp-session-id", session_id);
    }
    builder.body(Body::empty()).expect("proxy response")
}

/// 免握手路径的响应不得携带 session id。
fn assert_no_session_header(response: &reqwest::Response) {
    assert!(
        response.headers().get("mcp-session-id").is_none(),
        "session id must not be written back to skip-initialize clients"
    );
}

/// 回归（发现 5）：跳过 initialize 的客户端由服务端自动补握手并正常
/// 服务；session id 不回写响应头，缓存会话被复用，会话消失后透明重建。
#[tokio::test]
async fn skipped_initialize_is_served_with_a_reusable_auto_session() {
    async fn serve_tools_list(client: &reqwest::Client, url: &str) {
        let response = client
            .post(url)
            .bearer_auth("agent-token")
            .header("accept", "application/json, text/event-stream")
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list",
                "params": {}
            }))
            .send()
            .await
            .expect("tools/list response");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_no_session_header(&response);
        let body = response.bytes().await.expect("tools/list body");
        let value = parse_mcp_response(&body);
        assert!(
            value["result"]["tools"]
                .as_array()
                .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "agent")),
            "tools/list result: {value}"
        );
    }

    let workspace = TempDir::new().expect("workspace");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let address = listener.local_addr().expect("listener address");

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .expect("test client");
    let dials = Arc::new(AtomicUsize::new(0));
    let sessions = Arc::new(Mutex::new(Vec::new()));
    let proxy = AutoInitDialProxy {
        real_base: format!("http://{address}"),
        http: client.clone(),
        dials: dials.clone(),
        sessions: sessions.clone(),
    };
    let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind proxy listener");
    let proxy_address = proxy_listener.local_addr().expect("proxy address");
    let proxy_router = Router::new()
        .route("/mcp/agent", axum::routing::post(forward_auto_init_dial))
        .with_state(proxy);
    tokio::spawn(async move {
        axum::serve(proxy_listener, proxy_router)
            .await
            .expect("serve proxy");
    });

    let router =
        test_router_with_options(workspace.path(), format!("http://{proxy_address}"), true);
    tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("serve mcp router");
    });

    let agent_url = format!("http://{address}/mcp/agent");

    // 首个免握手请求：补握手后正常应答，session id 不回写响应头。
    serve_tools_list(&client, &agent_url).await;

    // 第二个免握手请求复用缓存会话：没有新拨号、没有新会话。
    serve_tools_list(&client, &agent_url).await;
    assert_eq!(
        dials.load(Ordering::SeqCst),
        1,
        "cached session must be reused without a new auto-initialize dial"
    );

    // 缓存会话被终止（外部 DELETE、daemon 重启等）后，下一次免握手请求
    // 透明重建：拨号次数 +1、新会话 id 与旧的不同。
    let first_session = sessions
        .lock()
        .expect("sessions mutex")
        .first()
        .cloned()
        .expect("first auto-init session captured");
    let deleted = client
        .delete(&agent_url)
        .bearer_auth("agent-token")
        .header("mcp-session-id", &first_session)
        .send()
        .await
        .expect("delete response");
    assert!(
        deleted.status().is_success(),
        "delete terminated the session: {}",
        deleted.status()
    );
    serve_tools_list(&client, &agent_url).await;
    let sessions = sessions.lock().expect("sessions mutex");
    assert_eq!(
        dials.load(Ordering::SeqCst),
        2,
        "a gone cached session must trigger exactly one re-initialize dial"
    );
    assert_ne!(
        sessions[1], sessions[0],
        "rebuild must create a new session"
    );
}

/// 回归（发现 5）：GET/DELETE 请求不做自动握手——把自动握手的目标指向
/// 一个计数服务器，GET/DELETE 不应触发任何回环 initialize 拨号。
#[tokio::test]
async fn auto_handshake_skips_get_and_delete_methods() {
    let workspace = TempDir::new().expect("workspace");
    let dials = Arc::new(AtomicUsize::new(0));
    let counter = dials.clone();
    let dial_recorder = Router::new().fallback(move || {
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            StatusCode::OK
        }
    });
    let dial_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind dial recorder");
    let dial_address = dial_listener.local_addr().expect("dial recorder address");
    tokio::spawn(async move {
        axum::serve(dial_listener, dial_recorder)
            .await
            .expect("serve dial recorder");
    });

    let router =
        test_router_with_options(workspace.path(), format!("http://{dial_address}"), false);
    for method in ["GET", "DELETE"] {
        let request = HttpRequest::builder()
            .method(method)
            .uri("/mcp/chatbot")
            .header(header::HOST, "localhost")
            .header(header::AUTHORIZATION, "Bearer chat-token")
            .header(header::ACCEPT, "text/event-stream")
            .body(Body::empty())
            .expect("request");
        let response = router.clone().oneshot(request).await.expect("response");
        assert!(
            !response.status().is_success(),
            "{method} without session must not succeed: {}",
            response.status()
        );
    }
    assert_eq!(
        dials.load(Ordering::SeqCst),
        0,
        "GET/DELETE must not trigger an auto-initialize dial"
    );

    // 对照：POST 免握手请求确实会做一次自动握手拨号。
    let request = mcp_post(
        "/mcp/chatbot",
        Some("chat-token"),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {}
        }),
    );
    let response = router.oneshot(request).await.expect("response");
    assert!(
        !response.status().is_success(),
        "no usable session from the recorder, request must degrade: {}",
        response.status()
    );
    assert_eq!(
        dials.load(Ordering::SeqCst),
        1,
        "a session-less POST must dial exactly one auto-initialize"
    );
}

#[tokio::test]
async fn agent_endpoint_lists_agent_tools_and_requires_workspace_for_new_call() {
    let workspace = TempDir::new().expect("workspace");
    let router = test_router(workspace.path());
    let initialized = router
        .clone()
        .oneshot(mcp_post(
            "/mcp/agent",
            Some("agent-token"),
            initialize_body(),
        ))
        .await
        .expect("initialize response");
    assert_eq!(initialized.status(), StatusCode::OK);
    let mcp_session_id = initialized
        .headers()
        .get("mcp-session-id")
        .expect("MCP session header")
        .to_str()
        .expect("session header UTF-8")
        .to_string();
    let initialize_body = to_bytes(initialized.into_body(), 1024 * 1024)
        .await
        .expect("initialize body");
    let initialize_body =
        String::from_utf8(initialize_body.to_vec()).expect("UTF-8 initialize body");
    assert!(initialize_body.contains("xiaoo-agent"), "{initialize_body}");
    assert!(
        initialize_body.contains("Full local agent"),
        "{initialize_body}"
    );

    let request = |id, method: &str, params: serde_json::Value| {
        let mut request = mcp_post(
            "/mcp/agent",
            Some("agent-token"),
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params
            }),
        );
        request.headers_mut().insert(
            "mcp-session-id",
            mcp_session_id.parse().expect("session header"),
        );
        request.headers_mut().insert(
            "mcp-protocol-version",
            "2025-11-25".parse().expect("protocol header"),
        );
        request
    };
    let listed = router
        .clone()
        .oneshot(request(2, "tools/list", serde_json::json!({})))
        .await
        .expect("tools/list response");
    let body = to_bytes(listed.into_body(), 1024 * 1024)
        .await
        .expect("list body");
    let body = String::from_utf8(body.to_vec()).expect("UTF-8 body");
    assert!(body.contains("\"name\":\"agent\""), "{body}");
    assert!(body.contains("\"name\":\"agent_status\""), "{body}");
    assert!(body.contains("\"name\":\"agent_cancel\""), "{body}");
    assert!(body.contains("file, shell, skill, plugin"), "{body}");
    assert!(body.contains("absolute existing workspace"), "{body}");
    assert!(body.contains("poll agent_status"), "{body}");
    assert!(!body.contains("\"name\":\"chat\""), "{body}");
    assert!(!body.contains("\"name\":\"chat_status\""), "{body}");
    assert!(!body.contains("\"name\":\"chat_cancel\""), "{body}");

    let called = router
        .clone()
        .oneshot(request(
            3,
            "tools/call",
            serde_json::json!({
                "name": "agent",
                "arguments": {"message": "hello"}
            }),
        ))
        .await
        .expect("tools/call response");
    let body = to_bytes(called.into_body(), 1024 * 1024)
        .await
        .expect("call body");
    let body = String::from_utf8(body.to_vec()).expect("UTF-8 body");
    assert!(body.contains("workspace is required"), "{body}");
    assert!(body.contains("\"isError\":true"), "{body}");

    let submitted = router
        .clone()
        .oneshot(request(
            4,
            "tools/call",
            serde_json::json!({
                "name": "agent",
                "arguments": {
                    "message": "hello",
                    "workspace": workspace.path().to_string_lossy()
                }
            }),
        ))
        .await
        .expect("agent submission response");
    let submitted_body = to_bytes(submitted.into_body(), 1024 * 1024)
        .await
        .expect("submission body");
    let submitted_json = parse_mcp_response(&submitted_body);
    let submitted_output = &submitted_json["result"]["structuredContent"];
    assert_eq!(submitted_output["state"], "running");
    assert_eq!(submitted_output["snapshot"]["phase"], "queued");
    assert_eq!(submitted_output["poll_after_ms"], AGENT_POLL_AFTER_MS);
    let operation_id = submitted_output["operation_id"]
        .as_str()
        .expect("operation ID")
        .to_string();
    assert!(operation_id.starts_with("mcp_op_"), "{operation_id}");

    let final_status = poll_until_done(
        &router,
        |id: i64| {
            request(
                id,
                "tools/call",
                serde_json::json!({
                    "name": "agent_status",
                    "arguments": {"operation_id": operation_id.as_str()}
                }),
            )
        },
        "agent_status",
        &operation_id,
    )
    .await;
    assert_eq!(final_status["reply"], "mock reply");
    assert_eq!(final_status["outcome"], "complete");
}

/// The MCP endpoints ride the daemon's single listener, so they inherit the
/// same dual-protocol serving: an h2c prior-knowledge caller must complete a
/// full initialize + tools/list round trip, just like the HTTP/1.1 callers
/// the oneshot tests below exercise in-process.
#[tokio::test]
async fn mcp_transport_serves_h2c_prior_knowledge() {
    let workspace = TempDir::new().expect("workspace");
    let router = test_router(workspace.path());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let address = listener.local_addr().expect("listener address");
    tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("serve mcp router");
    });

    let h2c = reqwest::Client::builder()
        .http2_prior_knowledge()
        .build()
        .expect("h2c client");

    let initialized = h2c
        .post(format!("http://{address}/mcp/chatbot"))
        .bearer_auth("chat-token")
        .header("accept", "application/json, text/event-stream")
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "h2c-test", "version": "1"}
            }
        }))
        .send()
        .await
        .expect("h2c initialize");
    assert_eq!(initialized.status(), reqwest::StatusCode::OK);
    assert_eq!(initialized.version(), reqwest::Version::HTTP_2);
    let mcp_session_id = initialized
        .headers()
        .get("mcp-session-id")
        .expect("MCP session header")
        .to_str()
        .expect("session header UTF-8")
        .to_string();
    let body = initialized.bytes().await.expect("initialize body");
    let value = parse_mcp_response(&body);
    assert_eq!(
        value["result"]["serverInfo"]["name"], "xiaoo-chatbot",
        "initialize result: {value}"
    );

    let listed = h2c
        .post(format!("http://{address}/mcp/chatbot"))
        .bearer_auth("chat-token")
        .header("mcp-session-id", &mcp_session_id)
        .header("mcp-protocol-version", "2025-11-25")
        .header("accept", "application/json, text/event-stream")
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }))
        .send()
        .await
        .expect("h2c tools/list");
    assert_eq!(listed.status(), reqwest::StatusCode::OK);
    assert_eq!(listed.version(), reqwest::Version::HTTP_2);
    let body = listed.bytes().await.expect("tools/list body");
    let value = parse_mcp_response(&body);
    let tools = value["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("tools/list result: {value}"));
    assert!(
        tools.iter().any(|tool| tool["name"] == "chat"),
        "tools/list result: {value}"
    );
}
