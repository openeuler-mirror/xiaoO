use super::*;
use crate::gateway::{InMemorySessionStore, SessionRuntimeBuildInput, SessionRuntimeResolveError};
use std::collections::BTreeMap;

#[test]
fn profile_reasoning_is_default_and_explicit_turn_value_wins() {
    let runtime_llm = crate::gateway::LlmRuntimeConfig {
        reasoning_effort: Some(ReasoningEffort::High),
        ..Default::default()
    };

    assert_eq!(
        effective_reasoning_effort(None, Some(&runtime_llm)),
        ReasoningEffort::High
    );
    assert_eq!(
        effective_reasoning_effort(Some(ReasoningEffort::Off), Some(&runtime_llm)),
        ReasoningEffort::Off
    );
}

#[tokio::test]
async fn child_uses_role_budget_when_set_and_keeps_caller_budget_otherwise() {
    struct CaptureBudget(tokio::sync::mpsc::UnboundedSender<Option<u32>>);

    #[async_trait::async_trait]
    impl SessionRuntimeResolver for CaptureBudget {
        async fn resolve(
            &self,
            request: &SessionRuntimeBuildInput,
            _existing: Option<&SessionRecord>,
        ) -> Result<ResolvedSessionRuntime, SessionRuntimeResolveError> {
            self.0.send(request.max_turns_override).unwrap();
            Err(SessionRuntimeResolveError::ResolveFailed {
                message: "stop before model execution".into(),
            })
        }
    }

    let (tx, mut budgets) = tokio::sync::mpsc::unbounded_channel();
    let mut session = test_session_record();
    for (id, max_turns) in [("reader", None), ("reviewer", Some(3))] {
        session.runtime.subagent_roles.insert(
            id.into(),
            crate::gateway::session_record::SubagentRoleRecord {
                role_id: id.into(),
                description: String::new(),
                prompt: None,
                max_turns,
                tools: BTreeMap::new(),
            },
        );
    }
    let supervisor = Arc::new(SessionSupervisor::new(
        Arc::new(InMemorySessionStore::default()),
        Arc::new(CaptureBudget(tx)),
        Arc::new(BackendManager::new()),
        session,
        None,
    ));
    for (id, expected) in [("reader", 7), ("reviewer", 3)] {
        supervisor
            .spawn_subagent(SpawnSubagentRequest {
                session_id: "test-session".into(),
                parent_agent_id: AgentId("root-agent".into()),
                description: "Review".into(),
                task_goal: "Review the project".into(),
                task_context: String::new(),
                output_schema: None,
                subagent_role_id: Some(id.into()),
                predefined_prompt: None,
                max_turns: Some(7),
            })
            .await
            .unwrap();
        let budget = tokio::time::timeout(Duration::from_secs(2), budgets.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(budget, Some(expected), "role {id}");
    }
}

/// Pins that `SessionSupervisor::new` initializes the root-turn context
/// to `None`, so `run_lane_until_terminal`'s `is_none()` guard
/// correctly skips injection when no root turn is in progress.
#[tokio::test]
async fn new_initializes_root_turn_context_to_none() {
    let supervisor = test_supervisor().await;

    assert!(
        supervisor.current_root_turn.lock().await.is_none(),
        "current_root_turn should start as None"
    );
}

/// The close token starts live and `force_close` cancels it.
#[tokio::test]
async fn force_close_cancels_the_session_close_token() {
    let supervisor = test_supervisor().await;

    assert!(
        !supervisor.close_token.is_cancelled(),
        "the close token must start live"
    );

    let _ = supervisor.force_close().await;

    assert!(
        supervisor.close_token.is_cancelled(),
        "force_close must cancel the close token"
    );
}

/// A lane spawned during a turn runs on a child of the close token, so
/// `force_close` cancels it through parent->child propagation.
#[tokio::test]
async fn force_close_cancels_a_composed_lane_token() {
    let supervisor = test_supervisor().await;
    let (lane_token, _watcher) =
        compose_lane_token(&supervisor.close_token, Some(CancellationToken::new()));

    let _ = supervisor.force_close().await;

    tokio::time::timeout(Duration::from_secs(1), lane_token.cancelled())
        .await
        .expect("force_close must cancel the lane token");
}

/// A turn-level cancel stops just that lane and never reaches the
/// session's close token.
#[tokio::test]
async fn turn_cancel_stops_only_the_lane_token() {
    let close_token = CancellationToken::new();
    let turn_token = CancellationToken::new();
    let (lane_token, _watcher) = compose_lane_token(&close_token, Some(turn_token.clone()));

    turn_token.cancel();

    tokio::time::timeout(Duration::from_secs(1), lane_token.cancelled())
        .await
        .expect("turn cancel must fire the lane token");
    assert!(!close_token.is_cancelled());
}

/// The watcher is aborted when the lane exits, so a later turn cancel
/// cannot fire the retired lane token.
#[tokio::test]
async fn aborted_watcher_no_longer_links_the_turn_token() {
    let close_token = CancellationToken::new();
    let turn_token = CancellationToken::new();
    let (lane_token, watcher) = compose_lane_token(&close_token, Some(turn_token.clone()));
    let watcher = watcher.expect("a turn token must spawn a watcher");
    watcher.abort();
    let _ = watcher.await;

    turn_token.cancel();

    assert!(!lane_token.is_cancelled());
}

/// Lanes spawned outside a turn run on the close token itself.
#[tokio::test]
async fn lane_without_turn_token_runs_on_the_close_token() {
    let close_token = CancellationToken::new();
    let (lane_token, watcher) = compose_lane_token(&close_token, None);

    assert!(watcher.is_none());
    close_token.cancel();
    assert!(lane_token.is_cancelled());
}

/// Hibernating (pausing) a session is not closing it: the close token
/// stays live so hibernated lanes are not cancelled by an idle timeout.
#[tokio::test]
async fn hibernate_idle_does_not_cancel_the_close_token() {
    let supervisor = test_supervisor().await;

    let _ = supervisor.hibernate_idle().await;

    assert!(
        !supervisor.close_token.is_cancelled(),
        "hibernate_idle must not cancel the close token"
    );
}

async fn test_supervisor() -> Arc<SessionSupervisor> {
    let store: Arc<dyn SessionStore> = Arc::new(InMemorySessionStore::default());
    let resolver: Arc<dyn SessionRuntimeResolver> = Arc::new(NoopRuntimeResolver);
    let backend_manager = Arc::new(BackendManager::new());
    let session = test_session_record();
    Arc::new(SessionSupervisor::new(
        store,
        resolver,
        backend_manager,
        session,
        None,
    ))
}

fn test_session_record() -> SessionRecord {
    SessionRecord {
        session_id: "test-session".to_string(),
        conversation_id: "test-session".to_string(),
        sender_id: "test-user".to_string(),
        entry: crate::gateway::GatewayEntryContext::tui(None),
        channel: None,
        channel_instance_id: None,
        status: SessionLifecycleStatus::Idle,
        runtime: crate::gateway::session_record::SessionRuntimeSnapshot {
            agent_id: AgentId("root-agent".to_string()),
            model: "stub-model".to_string(),
            llm: None,
            system_prompt: String::new(),
            feature_flags: agent_types::context::FeatureFlags::default(),
            token_budget: agent_types::context::TokenBudgetConfig {
                total_budget: 4096,
                reserved_for_output: 1024,
                reserved_for_system: 256,
                hard_limit_ratio: 0.9,
            },
            workspace_root: std::path::PathBuf::from("/tmp"),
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
        created_at_ms: 0,
        updated_at_ms: 0,
    }
}

/// Stub resolver for tests that do not exercise `resolve()`.
struct NoopRuntimeResolver;

#[async_trait::async_trait]
impl SessionRuntimeResolver for NoopRuntimeResolver {
    async fn resolve(
        &self,
        _request: &SessionRuntimeBuildInput,
        _existing: Option<&SessionRecord>,
    ) -> Result<ResolvedSessionRuntime, SessionRuntimeResolveError> {
        Err(SessionRuntimeResolveError::ResolveFailed {
            message: "NoopRuntimeResolver does not resolve".to_string(),
        })
    }
}

/// A target that reaches terminal state after `coordinator.join` decided
/// `Pending` but before the `SuspendWaiter` action is applied must still
/// wake the waiter. Otherwise the `WakeWaiter` action is dropped as
/// "waiter already gave up" and the lane parks on a receiver nobody will
/// ever send to.
#[tokio::test]
async fn wake_arriving_before_pending_join_registration_is_not_lost() {
    use subagent::{JoinDecision, SubagentRecord, SubagentStatus};

    let supervisor = test_supervisor().await;
    let waiter = AgentId("waiter-agent".to_string());
    let target = AgentId("target-agent".to_string());

    {
        let mut session = supervisor.session.lock().await;
        session.subagent_state.agents.insert(
            target.0.clone(),
            SubagentRecord {
                agent_id: target.clone(),
                parent_agent_id: Some(waiter.clone()),
                description: String::new(),
                prompt: String::new(),
                output_schema: None,
                status: SubagentStatus::Running,
                created_at_ms: 0,
                updated_at_ms: 0,
                last_terminal: None,
            },
        );
    }

    // `join_subagent` decides Pending while the target is still running...
    let decision = {
        let mut session = supervisor.session.lock().await;
        supervisor
            .coordinator
            .join(
                &mut session.subagent_state,
                &JoinSubagentRequest {
                    session_id: "test-session".to_string(),
                    waiter_agent_id: waiter.clone(),
                    target_agent_id: target.clone(),
                },
                1,
            )
            .expect("join should be accepted")
    };
    let (join_id, suspend_actions) = match decision {
        JoinDecision::Pending { result, actions } => {
            let join_id = match result {
                JoinSubagentResult::Pending { join_id } => join_id,
                other => panic!("expected a pending join, got {other:?}"),
            };
            (join_id, actions)
        }
        JoinDecision::Immediate { .. } => panic!("target should still be running"),
    };

    // ...and the target finishes in the window before the pending join is
    // registered (the action batch is applied after the session lock is
    // dropped and the snapshot persisted).
    let terminal = SubagentTerminalSnapshot {
        status: SubagentTerminalKind::Completed,
        reply: Some("done".to_string()),
        error: None,
        completed_at_ms: 2,
    };
    let wake_actions = {
        let mut session = supervisor.session.lock().await;
        supervisor
            .coordinator
            .on_terminal(&mut session.subagent_state, &target, terminal.clone())
            .expect("terminal should be recorded")
    };
    supervisor
        .apply_host_actions_internal("test-session", wake_actions)
        .await
        .expect("wake action should be applied");

    // The waiter's own action batch lands afterwards.
    supervisor
        .apply_host_actions_internal("test-session", suspend_actions)
        .await
        .expect("suspend action should be applied");

    let receiver = supervisor
        .take_join_receiver(join_id.as_str())
        .await
        .expect("pending join should be registered");
    match tokio::time::timeout(Duration::from_millis(100), receiver).await {
        Ok(Ok(got)) => assert_eq!(got, terminal),
        Ok(Err(_)) => panic!("wake was dropped: sender vanished before the waiter listened"),
        Err(_) => panic!("waiter parked forever: a terminal that arrived first was lost"),
    }
}
