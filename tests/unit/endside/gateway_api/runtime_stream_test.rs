use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};
use xiaoo_api::chat::AgentId;

use crate::app_state::AppState;
use crate::chat::{
    FileChangeDelta, Message, MessageRole, TodoDisplayStatus, ToolExecutionStatus,
    ToolExecutionUpdate,
};
use crate::gateway::{MemoryAutomationHealth, TurnOutcome};
use crate::session_gateway::SessionTurnUpdate;
use crate::status_panel::MemoryStatus;

use super::{GatewayRuntime, PendingStreamDone};

fn test_state() -> AppState {
    let mut state = AppState::new(PathBuf::from("config.toml"), PathBuf::from("."))
        .expect("test app state should initialize");
    state.chat_state.messages.clear();
    state
}

fn runtime_and_state() -> (GatewayRuntime, AppState) {
    (
        GatewayRuntime::new(uuid::Uuid::new_v4().to_string()),
        test_state(),
    )
}

/// Workspace-rooted state for the file-change tracking tests. The TempDir
/// rides in the returned tuple so it outlives the case.
fn workspace_state() -> (tempfile::TempDir, AppState) {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace dir");
    let mut state = AppState::new(PathBuf::from("config.toml"), workspace)
        .expect("test app state should initialize");
    state.chat_state.messages.clear();
    (temp, state)
}

fn tool_update(
    call_id: &str,
    tool: &str,
    args_preview: impl std::fmt::Display,
    detail: &str,
    status: ToolExecutionStatus,
    file_change: Option<FileChangeDelta>,
) -> ToolExecutionUpdate {
    ToolExecutionUpdate {
        call_id: call_id.to_string(),
        tool: tool.to_string(),
        summary: String::new(),
        args_preview: args_preview.to_string(),
        command_preview: None,
        command: None,
        detail: detail.to_string(),
        status,
        exit_code: None,
        duration_ms: None,
        file_change,
    }
}

fn sample_tool_update(call_id: &str) -> ToolExecutionUpdate {
    ToolExecutionUpdate {
        call_id: call_id.to_string(),
        tool: "shell".to_string(),
        summary: "running".to_string(),
        args_preview: String::new(),
        command_preview: None,
        command: None,
        detail: String::new(),
        status: ToolExecutionStatus::Running,
        exit_code: None,
        duration_ms: None,
        file_change: None,
    }
}

#[test]
fn late_progress_cannot_restore_a_cleared_frame() {
    for end in ["cancel", "failure", "switch", "error"] {
        let (mut runtime, mut state) = runtime_and_state();
        let (tx, rx) = mpsc::unbounded_channel();
        runtime.stream_rx = Some(rx);
        let tool = |status| SessionTurnUpdate::Tool {
            agent_id: AgentId("cli-agent".into()),
            update: ToolExecutionUpdate {
                status,
                ..sample_tool_update("a")
            },
        };
        let frame = || SessionTurnUpdate::ToolProgress {
            agent_id: AgentId("cli-agent".into()),
            call_id: "a".into(),
            message: "first\nsecond".into(),
        };
        tx.send(tool(ToolExecutionStatus::Running)).unwrap();
        tx.send(frame()).unwrap();
        runtime.poll_stream_updates(&mut state);
        assert_eq!(state.render_state.tool_progress.message.lines().count(), 2);
        match end {
            "cancel" => runtime.cancel_streaming(&mut state),
            "failure" => tx.send(tool(ToolExecutionStatus::Failed)).unwrap(),
            "switch" => runtime.reset_for_new_session(&mut state),
            _ => tx.send(SessionTurnUpdate::Err("failed".into())).unwrap(),
        }
        let _ = tx.send(frame());
        runtime.poll_stream_updates(&mut state);
        assert!(state.render_state.tool_progress.message.is_empty(), "{end}");
    }
}

#[test]
fn todo_write_completed_update_updates_right_panel_plan() {
    let (mut runtime, mut state) = runtime_and_state();

    runtime.apply_tool_update(
        &mut state,
        tool_update(
            "todo-1",
            "todo_write",
            serde_json::json!({
                "todos": [
                    { "content": "Inspect current implementation", "status": "completed" },
                    { "content": "Add todo_write tool", "status": "in_progress" }
                ]
            }),
            "",
            ToolExecutionStatus::Completed,
            None,
        ),
        None,
    );

    assert!(state.chat_state.messages.is_empty());
    let todo = state
        .plan_state
        .as_ref()
        .expect("todo snapshot should update right panel plan");
    assert_eq!(todo.items.len(), 2);
    assert_eq!(todo.items[0].0, TodoDisplayStatus::Completed);
    assert_eq!(todo.items[1].0, TodoDisplayStatus::InProgress);
}

/// Regression: `apply_todo_snapshot` must invalidate the root layout cache
/// (`cached_area`) on a Some<->None `plan_state` transition, because
/// sidebar visibility depends on `plan_state.is_some()` (see `App::ui`).
/// Content-only updates (still `Some`) must NOT invalidate, so the layout
/// isn't recomputed on every plan-item tick.
#[test]
fn apply_todo_snapshot_invalidates_layout_cache_on_presence_transition() {
    use ratatui::layout::Rect;
    use xiaoo_shared::plan::{
        TodoDisplayStatus as SharedTodoStatus, TodoSnapshotItem, TodoSnapshotUpdate,
    };

    let (mut runtime, mut state) = runtime_and_state();

    // Simulate a prior layout pass that cached the terminal area.
    let cached_rect = Rect::new(0, 0, 64, 24);
    state.render_state.cached_area = Some(cached_rect);

    // plan_state starts None; empty update -> no transition -> cache stays.
    runtime.apply_todo_snapshot(
        &mut state,
        TodoSnapshotUpdate {
            title: String::new(),
            items: vec![],
        },
    );
    assert!(state.plan_state.is_none());
    assert_eq!(
        state.render_state.cached_area,
        Some(cached_rect),
        "None->None transition must not invalidate layout cache"
    );

    // None -> Some transition: cache must be invalidated.
    runtime.apply_todo_snapshot(
        &mut state,
        TodoSnapshotUpdate {
            title: "Plan".to_string(),
            items: vec![TodoSnapshotItem {
                status: SharedTodoStatus::InProgress,
                content: "step 1".to_string(),
            }],
        },
    );
    assert!(state.plan_state.is_some());
    assert!(
        state.render_state.cached_area.is_none(),
        "None->Some transition must invalidate layout cache (sidebar visibility changed)"
    );

    // Re-cache, then Some -> Some (content only): cache must stay.
    state.render_state.cached_area = Some(cached_rect);
    runtime.apply_todo_snapshot(
        &mut state,
        TodoSnapshotUpdate {
            title: "Plan".to_string(),
            items: vec![
                TodoSnapshotItem {
                    status: SharedTodoStatus::Completed,
                    content: "step 1".to_string(),
                },
                TodoSnapshotItem {
                    status: SharedTodoStatus::InProgress,
                    content: "step 2".to_string(),
                },
            ],
        },
    );
    assert!(state.plan_state.is_some());
    assert_eq!(
        state.render_state.cached_area,
        Some(cached_rect),
        "Some->Some (content-only) transition must NOT invalidate layout cache"
    );

    // Some -> None transition: cache must be invalidated.
    runtime.apply_todo_snapshot(
        &mut state,
        TodoSnapshotUpdate {
            title: String::new(),
            items: vec![],
        },
    );
    assert!(state.plan_state.is_none());
    assert!(
        state.render_state.cached_area.is_none(),
        "Some->None transition must invalidate layout cache (sidebar visibility changed)"
    );
}

#[test]
fn tool_update_preserves_previous_assistant_message() {
    let (mut runtime, mut state) = runtime_and_state();

    state
        .chat_state
        .messages
        .push(Message::assistant_streaming());
    runtime.stream_message_index = Some(0);
    runtime.set_stream_message_content(&mut state, "before tool", true);

    runtime.apply_tool_update(&mut state, sample_tool_update("call-1"), None);
    runtime.set_stream_message_content(&mut state, "after tool", true);

    assert_eq!(state.chat_state.messages.len(), 3);
    assert_eq!(state.chat_state.messages[0].role, MessageRole::Assistant);
    assert_eq!(state.chat_state.messages[0].content, "before tool");
    assert!(!state.chat_state.messages[0].is_streaming);

    let tool_state = state.chat_state.messages[1]
        .tool_state
        .as_ref()
        .expect("second message should be tool state");
    assert_eq!(tool_state.call_id, "call-1");

    assert_eq!(state.chat_state.messages[2].role, MessageRole::Assistant);
    assert_eq!(state.chat_state.messages[2].content, "after tool");
    assert!(state.chat_state.messages[2].is_streaming);
}

#[test]
fn thinking_stream_updates_active_assistant_message() {
    let (mut runtime, mut state) = runtime_and_state();

    runtime.set_stream_message_thinking_content(&mut state, "checking", true);
    runtime.set_stream_message_content(&mut state, "answer", true);

    assert_eq!(state.chat_state.messages.len(), 1);
    assert_eq!(state.chat_state.messages[0].thinking_content, "checking");
    assert_eq!(state.chat_state.messages[0].content, "answer");
    assert!(state.chat_state.messages[0].is_streaming);
}

#[test]
fn stream_updates_never_flip_bottom_stickiness() {
    // Stream updates must only auto-scroll users already glued to the
    // bottom: a user-scrolled view (stick off) stays off, a bottom-locked
    // view (stick on) stays on.
    for stick in [false, true] {
        let (mut runtime, mut state) = runtime_and_state();
        state.chat_state.stick_to_bottom = stick;

        let (tx, rx) = mpsc::unbounded_channel();
        runtime.stream_rx = Some(rx);
        tx.send(SessionTurnUpdate::SetAssistantThinking {
            agent_id: AgentId("cli-agent".to_string()),
            text: "checking".to_string(),
        })
        .expect("thinking update should send");
        tx.send(SessionTurnUpdate::SetAssistantContent {
            agent_id: AgentId("cli-agent".to_string()),
            text: "answer".to_string(),
        })
        .expect("content update should send");

        assert!(runtime.poll_stream_updates(&mut state));

        assert_eq!(state.chat_state.stick_to_bottom, stick);
        assert_eq!(state.chat_state.messages.len(), 1);
        assert_eq!(state.chat_state.messages[0].thinking_content, "checking");
        assert_eq!(state.chat_state.messages[0].content, "answer");
    }
}

#[test]
fn stream_updates_surface_memory_state_transitions() {
    let (mut runtime, mut state) = runtime_and_state();

    let (tx, rx) = mpsc::unbounded_channel();
    runtime.stream_rx = Some(rx);
    tx.send(SessionTurnUpdate::MemoryStatus(MemoryStatus::Disabled))
        .expect("memory status update should send");
    assert!(runtime.poll_stream_updates(&mut state));
    assert_eq!(state.status_panel.memory_status, MemoryStatus::Disabled);

    tx.send(SessionTurnUpdate::MemoryStatus(MemoryStatus::Degraded))
        .expect("memory status update should send");
    assert!(runtime.poll_stream_updates(&mut state));
    assert_eq!(state.status_panel.memory_status, MemoryStatus::Degraded);

    tx.send(SessionTurnUpdate::MemoryStatus(MemoryStatus::Connected))
        .expect("memory status update should send");

    assert!(runtime.poll_stream_updates(&mut state));
    assert_eq!(state.status_panel.memory_status, MemoryStatus::Connected);
}

#[test]
fn background_memory_health_change_updates_status_without_a_turn() {
    let (mut runtime, mut state) = runtime_and_state();
    let (health_tx, health_rx) = watch::channel(MemoryAutomationHealth::Healthy);
    *runtime
        .session_gateway
        .memory_health
        .lock()
        .expect("memory health lock should not be poisoned") = Some(health_rx);

    health_tx
        .send(MemoryAutomationHealth::Degraded)
        .expect("memory health receiver should be present");

    assert!(runtime.poll_stream_updates(&mut state));
    assert_eq!(state.status_panel.memory_status, MemoryStatus::Degraded);
}

#[test]
fn child_stream_updates_create_subagent_lane_without_touching_root_messages() {
    let (mut runtime, mut state) = runtime_and_state();

    let (tx, rx) = mpsc::unbounded_channel();
    runtime.stream_rx = Some(rx);
    tx.send(SessionTurnUpdate::SetAssistantContent {
        agent_id: AgentId("child-agent".to_string()),
        text: "child answer".to_string(),
    })
    .expect("content update should send");

    assert!(runtime.poll_stream_updates(&mut state));

    assert!(state.chat_state.messages.is_empty());
    let lane = state
        .chat_state
        .subagent_lanes
        .get("child-agent")
        .expect("child lane should be created");
    assert_eq!(lane.messages.len(), 1);
    assert_eq!(lane.messages[0].content, "child answer");
    assert!(lane.messages[0].is_streaming);
}

#[test]
fn invalid_spawn_output_does_not_create_subagent_lane() {
    let (mut runtime, mut state) = runtime_and_state();

    runtime.apply_tool_update(
        &mut state,
        tool_update(
            "spawn-1",
            "spawn_subagent",
            serde_json::json!({
                "description": "Review code",
                "task_goal": "Find issues"
            }),
            "not-json",
            ToolExecutionStatus::Completed,
            None,
        ),
        Some("main".to_string()),
    );

    assert!(state.chat_state.subagent_lanes.is_empty());
    assert_eq!(state.chat_state.messages.len(), 1);
    assert!(state.chat_state.messages[0].tool_state.is_some());
}

#[test]
fn completed_spawn_output_creates_subagent_lane_with_metadata() {
    let (mut runtime, mut state) = runtime_and_state();

    runtime.apply_tool_update(
        &mut state,
        tool_update(
            "spawn-2",
            "spawn_subagent",
            serde_json::json!({
                "description": "Review code",
                "task_goal": "Find issues",
                "task_context": "Focus on tests"
            }),
            r#"{"agent_id":"child-2"}"#,
            ToolExecutionStatus::Completed,
            None,
        ),
        Some("main".to_string()),
    );

    let lane = state
        .chat_state
        .subagent_lanes
        .get("child-2")
        .expect("spawn should create lane");
    assert_eq!(lane.parent_agent_id.as_deref(), Some("main"));
    assert_eq!(lane.title, "Review code");
    assert_eq!(lane.description, "Review code");
    assert_eq!(lane.task_goal, "Find issues");
}

#[test]
fn remote_tool_result_does_not_clobber_subagent_spawn_metadata() {
    // Simulates the remote-mode event ordering: the daemon first forwards
    // a `SubagentSpawn` SSE event carrying full metadata, then a `ToolResult`
    // SSE event whose `args_preview` is stripped to an empty string. The
    // `ToolResult` must not overwrite the title/description/task_goal set
    // by `SubagentSpawn` with fallback "Subagent xxx" values.
    let (mut runtime, mut state) = runtime_and_state();

    // Step 1: simulate `SubagentSpawn` populating the lane with full
    // metadata (as the daemon-side `SubagentMetaComputingLoopSink` would).
    state.chat_state.ensure_subagent_lane(
        "child-3".to_string(),
        Some("root".to_string()),
        "Refactor module boundaries".to_string(),
        "Split the god module into focused crates".to_string(),
        " Land the split behind a feature flag".to_string(),
    );

    // Step 2: simulate the trailing `ToolResult` event with empty
    // `args_preview` (as `remote.rs` constructs it from the SSE event).
    runtime.apply_tool_update(
        &mut state,
        tool_update(
            "spawn-3",
            "spawn_subagent",
            "",
            r#"{"agent_id":"child-3"}"#,
            ToolExecutionStatus::Completed,
            None,
        ),
        Some("root".to_string()),
    );

    let lane = state
        .chat_state
        .subagent_lanes
        .get("child-3")
        .expect("lane should still exist after ToolResult");
    assert_eq!(lane.title, "Refactor module boundaries");
    assert_eq!(lane.description, "Split the god module into focused crates");
    assert_eq!(lane.task_goal, " Land the split behind a feature flag");
}

#[test]
fn remote_turn_start_does_not_clobber_subagent_spawn_metadata() {
    // Simulates the remote-mode event ordering: the daemon first forwards
    // a `SubagentSpawn` SSE event carrying full metadata, then the child
    // agent's `TurnStart` arrives. The `TurnStart` handler must NOT call
    // `ensure_subagent_lane` with the generic "Subagent xxx" fallback
    // title (which would clobber the real title via `update_metadata`).
    let (mut runtime, mut state) = runtime_and_state();

    // Step 1: simulate `SubagentSpawn` populating the lane with full
    // metadata (as the daemon-side `SubagentMetaComputingLoopSink` would).
    state.chat_state.ensure_subagent_lane(
        "child-3".to_string(),
        Some("root".to_string()),
        "Refactor module boundaries".to_string(),
        "Split the god module into focused crates".to_string(),
        " Land the split behind a feature flag".to_string(),
    );

    // Step 2: feed a `TurnStart` event for the spawned child via the
    // stream channel, then drain it through `poll_stream_updates`.
    let (tx, rx) = mpsc::unbounded_channel::<SessionTurnUpdate>();
    runtime.stream_rx = Some(rx);
    tx.send(SessionTurnUpdate::TurnStart {
        agent_id: AgentId("child-3".to_string()),
        turn: 1,
    })
    .expect("send TurnStart");
    drop(tx);
    let changed = runtime.poll_stream_updates(&mut state);
    assert!(changed, "poll_stream_updates should report a change");

    let lane = state
        .chat_state
        .subagent_lanes
        .get("child-3")
        .expect("lane should still exist after TurnStart");
    assert_eq!(lane.title, "Refactor module boundaries");
    assert_eq!(lane.description, "Split the god module into focused crates");
    assert_eq!(lane.task_goal, " Land the split behind a feature flag");
    assert!(lane.is_running);
    assert_eq!(lane.last_turn, Some(1));
}

#[test]
fn remote_subagent_events_do_not_clobber_subagent_spawn_metadata() {
    // End-to-end verification that the generic "Subagent xxx" fallback
    // title passed by downstream event handlers (TurnStart,
    // SetAssistantContent, Tool) does not clobber the title/description/
    // task_goal populated earlier by a `SubagentSpawn` SSE event. Each
    // handler must use `ensure_subagent_lane_preserve_metadata` (or
    // equivalent) so the lane metadata set by `SubagentSpawn` survives
    // the child agent's entire turn.
    let (mut runtime, mut state) = runtime_and_state();

    // Step 1: simulate `SubagentSpawn` populating the lane with full
    // metadata (as the daemon-side `SubagentMetaComputingLoopSink` would).
    state.chat_state.ensure_subagent_lane(
        "child-4".to_string(),
        Some("root".to_string()),
        "Refactor module boundaries".to_string(),
        "Split the god module into focused crates".to_string(),
        " Land the split behind a feature flag".to_string(),
    );

    // Step 2: feed the child agent's turn lifecycle through the stream
    // channel: TurnStart → SetAssistantContent → Tool(Completed).
    let (tx, rx) = mpsc::unbounded_channel::<SessionTurnUpdate>();
    runtime.stream_rx = Some(rx);
    tx.send(SessionTurnUpdate::TurnStart {
        agent_id: AgentId("child-4".to_string()),
        turn: 1,
    })
    .expect("send TurnStart");
    tx.send(SessionTurnUpdate::SetAssistantContent {
        agent_id: AgentId("child-4".to_string()),
        text: "Working on the refactor...".to_string(),
    })
    .expect("send SetAssistantContent");
    tx.send(SessionTurnUpdate::Tool {
        agent_id: AgentId("child-4".to_string()),
        update: ToolExecutionUpdate {
            call_id: "child-4-call-1".to_string(),
            tool: "shell".to_string(),
            summary: "ls".to_string(),
            args_preview: String::new(),
            command_preview: None,
            command: None,
            detail: "src\ntests".to_string(),
            status: ToolExecutionStatus::Completed,
            exit_code: Some(0),
            duration_ms: Some(12),
            file_change: None,
        },
    })
    .expect("send Tool");
    drop(tx);

    // Drain all queued events.
    while runtime.poll_stream_updates(&mut state) {}

    // The metadata populated by `SubagentSpawn` must survive every
    // downstream event in the child's turn.
    let lane = state
        .chat_state
        .subagent_lanes
        .get("child-4")
        .expect("lane should still exist after child turn");
    assert_eq!(lane.title, "Refactor module boundaries");
    assert_eq!(lane.description, "Split the god module into focused crates");
    assert_eq!(lane.task_goal, " Land the split behind a feature flag");
}

#[test]
fn tool_update_drops_empty_streaming_placeholder() {
    let (mut runtime, mut state) = runtime_and_state();

    state
        .chat_state
        .messages
        .push(Message::assistant_streaming());
    runtime.stream_message_index = Some(0);

    runtime.apply_tool_update(&mut state, sample_tool_update("call-2"), None);

    assert_eq!(state.chat_state.messages.len(), 1);
    assert!(state.chat_state.messages[0].tool_state.is_some());
    assert!(runtime.stream_message_index.is_none());
}

#[test]
fn tool_update_tracks_session_file_changes_by_call_id() {
    let mut runtime = GatewayRuntime::new(uuid::Uuid::new_v4().to_string());
    let (_temp, mut state) = workspace_state();

    runtime.apply_tool_update(
        &mut state,
        tool_update(
            "call-1",
            "file_edit",
            "{\n  \"file_path\": \"src/main.rs\"\n}",
            "",
            ToolExecutionStatus::Running,
            None,
        ),
        None,
    );

    runtime.apply_tool_update(
        &mut state,
        tool_update(
            "call-1",
            "file_edit",
            "{\n  \"file_path\": \"src/main.rs\"\n}",
            "",
            ToolExecutionStatus::Completed,
            Some(FileChangeDelta {
                file_path: "src/main.rs".to_string(),
                additions: 2,
                deletions: 1,
            }),
        ),
        None,
    );

    let stats = state
        .session_file_changes()
        .get("src/main.rs")
        .expect("file stats should be tracked");
    assert_eq!(stats.additions, 2);
    assert_eq!(stats.deletions, 1);
}

#[test]
fn completed_file_edit_without_running_update_tracks_args_delta() {
    let mut runtime = GatewayRuntime::new(uuid::Uuid::new_v4().to_string());
    let (_temp, mut state) = workspace_state();

    runtime.apply_tool_update(
        &mut state,
        tool_update(
            "call-args-only",
            "file_edit",
            serde_json::json!({
                "file_path": "README.md",
                "old_string": "[@shen](https://github.com/shen)",
                "new_string": "[@hypo](https://github.com/hypo)"
            }),
            "",
            ToolExecutionStatus::Completed,
            None,
        ),
        None,
    );

    let stats = state
        .session_file_changes()
        .get("README.md")
        .expect("file stats should be tracked from args");
    assert_eq!(stats.additions, 1);
    assert_eq!(stats.deletions, 1);
}

#[test]
fn finish_stream_done_clears_per_call_state_but_preserves_file_totals() {
    // Regression for remote-mode memory leak: the SSE stream emits a
    // `Done` event but no `LoopEnd` (the daemon's `SseLoopEventSink`
    // only stores the summary without forwarding it). Without this
    // cleanup in `finish_stream_done`, `tool_file_changes` /
    // `tool_file_baselines` would grow unboundedly across turns. The
    // per-file totals (`session_file_changes`) must survive so the diff
    // panel keeps showing the session's cumulative changes.
    let mut runtime = GatewayRuntime::new(uuid::Uuid::new_v4().to_string());
    let (_temp, mut state) = workspace_state();

    runtime.apply_tool_update(
        &mut state,
        tool_update(
            "remote-call-1",
            "file_edit",
            "{\n  \"file_path\": \"src/main.rs\"\n}",
            "",
            ToolExecutionStatus::Completed,
            Some(FileChangeDelta {
                file_path: "src/main.rs".to_string(),
                additions: 2,
                deletions: 1,
            }),
        ),
        None,
    );

    runtime.finish_stream_done(
        &mut state,
        PendingStreamDone {
            prompt_tokens_stale: false,
            prompt_tokens: 0,
            completion_tokens: 0,
            reasoning_tokens: 0,
            total_tokens: 0,
            estimated_input_tokens: 0,
            messages: Vec::new(),
            turn_outcome: None,
        },
    );

    // Per-file totals survive `finish_stream_done`.
    let stats = state
        .session_file_changes()
        .get("src/main.rs")
        .expect("file totals should survive finish_stream_done");
    assert_eq!(stats.additions, 2);
    assert_eq!(stats.deletions, 1);
}

#[test]
fn first_token_latency_is_recorded_once_and_completion_uses_reported_prompt_tokens() {
    let (mut runtime, mut state) = runtime_and_state();

    state
        .chat_state
        .messages
        .push(Message::assistant_streaming());
    runtime.stream_message_index = Some(0);
    runtime
        .turn_clock
        .lock()
        .unwrap()
        .set_dispatch(Instant::now() - Duration::from_millis(20));

    runtime.set_stream_message_content(&mut state, "H", true);
    runtime.record_first_token_latency_if_needed(&mut state);
    let first_token_latency_ms = state.status_panel.last_latency_ms;
    assert!(first_token_latency_ms >= 20);
    assert!(runtime.first_token_latency_recorded);

    runtime
        .turn_clock
        .lock()
        .unwrap()
        .set_dispatch(Instant::now() - Duration::from_millis(80));
    runtime.record_first_token_latency_if_needed(&mut state);
    assert_eq!(state.status_panel.last_latency_ms, first_token_latency_ms);

    runtime.finish_stream_done(
        &mut state,
        PendingStreamDone {
            prompt_tokens_stale: false,
            prompt_tokens: 10,
            completion_tokens: 5,
            reasoning_tokens: 0,
            total_tokens: 42,
            estimated_input_tokens: 18,
            messages: Vec::new(),
            turn_outcome: None,
        },
    );

    assert_eq!(state.status_panel.last_latency_ms, first_token_latency_ms);
    assert_eq!(state.status_panel.prompt_tokens, 10);
    assert_eq!(state.status_panel.completion_tokens, 5);
    assert_eq!(state.status_panel.input_context_tokens, 10);
    assert!(!state.status_panel.input_context_tokens_estimated);
}

#[test]
fn completion_accumulates_usage_totals_across_turns_without_changing_ctx_semantics() {
    let (mut runtime, mut state) = runtime_and_state();

    state
        .chat_state
        .messages
        .push(Message::assistant_streaming());
    runtime.stream_message_index = Some(0);
    runtime
        .turn_clock
        .lock()
        .unwrap()
        .set_dispatch(Instant::now());

    runtime.finish_stream_done(
        &mut state,
        PendingStreamDone {
            prompt_tokens_stale: false,
            prompt_tokens: 10,
            completion_tokens: 5,
            reasoning_tokens: 0,
            total_tokens: 15,
            estimated_input_tokens: 18,
            messages: Vec::new(),
            turn_outcome: None,
        },
    );

    state
        .chat_state
        .messages
        .push(Message::assistant_streaming());
    runtime.stream_message_index = Some(1);
    runtime
        .turn_clock
        .lock()
        .unwrap()
        .set_dispatch(Instant::now());

    runtime.finish_stream_done(
        &mut state,
        PendingStreamDone {
            prompt_tokens_stale: false,
            prompt_tokens: 25,
            completion_tokens: 7,
            reasoning_tokens: 0,
            total_tokens: 32,
            estimated_input_tokens: 31,
            messages: Vec::new(),
            turn_outcome: None,
        },
    );

    assert_eq!(state.status_panel.prompt_tokens, 35);
    assert_eq!(state.status_panel.completion_tokens, 12);
    assert_eq!(state.status_panel.total_tokens, 47);
    assert_eq!(state.status_panel.input_context_tokens, 25);
    assert!(!state.status_panel.input_context_tokens_estimated);
}

#[test]
fn completion_falls_back_to_estimated_input_tokens_when_prompt_usage_is_missing() {
    let (mut runtime, mut state) = runtime_and_state();

    state
        .chat_state
        .messages
        .push(Message::assistant_streaming());
    runtime.stream_message_index = Some(0);
    runtime
        .turn_clock
        .lock()
        .unwrap()
        .set_dispatch(Instant::now());

    runtime.finish_stream_done(
        &mut state,
        PendingStreamDone {
            prompt_tokens_stale: false,
            prompt_tokens: 0,
            completion_tokens: 6,
            reasoning_tokens: 0,
            total_tokens: 30,
            estimated_input_tokens: 24,
            messages: Vec::new(),
            turn_outcome: None,
        },
    );

    assert_eq!(state.status_panel.prompt_tokens, 0);
    assert_eq!(state.status_panel.completion_tokens, 6);
    assert_eq!(state.status_panel.total_tokens, 6);
    assert_eq!(state.status_panel.input_context_tokens, 24);
    assert!(state.status_panel.input_context_tokens_estimated);
}

/// A soft termination ends as a normal `Ok` turn: the notice is its only explanation.
#[test]
fn budget_exhausted_done_surfaces_a_truncation_notice() {
    for (turn_outcome, expect_notice) in [
        (Some(TurnOutcome::BudgetExhausted), true),
        (Some(TurnOutcome::Complete), false),
    ] {
        let (mut runtime, mut state) = runtime_and_state();
        state
            .chat_state
            .messages
            .push(Message::assistant_streaming());
        runtime.stream_message_index = Some(0);

        runtime.finish_stream_done(
            &mut state,
            PendingStreamDone {
                prompt_tokens_stale: false,
                prompt_tokens: 10,
                completion_tokens: 0,
                reasoning_tokens: 4096,
                total_tokens: 4106,
                estimated_input_tokens: 10,
                messages: Vec::new(),
                turn_outcome: turn_outcome.clone(),
            },
        );

        if expect_notice {
            let last = state.chat_state.messages.last().expect("cutoff notice");
            assert_eq!(
                last.role,
                MessageRole::Error,
                "turn_outcome={turn_outcome:?}"
            );
            assert!(last.content.contains("max_tokens"));
        } else {
            assert!(
                state.chat_state.messages.is_empty(),
                "turn end must remove the empty streaming placeholder: {:?}",
                state.chat_state.messages
            );
        }
    }
}

fn chat_text_message(
    role: xiaoo_api::chat::MessageRole,
    text: &str,
) -> xiaoo_api::chat::ChatMessage {
    xiaoo_api::chat::ChatMessage {
        role,
        blocks: vec![xiaoo_api::chat::ContentBlock::Text {
            text: text.to_string(),
        }],
        message_id: None,
        timestamp_ms: 0,
        api_usage_tokens: None,
        reasoning_content: None,
        estimated_tokens: None,
    }
}

/// A restore re-prices every message, so history comparisons must ignore the
/// derived per-message token cache.
fn without_token_cache(
    mut messages: Vec<xiaoo_api::chat::ChatMessage>,
) -> Vec<xiaoo_api::chat::ChatMessage> {
    for message in messages.iter_mut() {
        message.estimated_tokens = None;
    }
    messages
}

/// Regression for the "Esc → /save → /load loses context" bug:
/// `cancel_streaming` must keep the stream receiver connected and enter
/// draining mode, ignore all intermediate updates (ghost messages), and
/// still consume the terminal `Done` — which refreshes
/// `session_messages` with the partial state the backend persisted on
/// cancellation.
#[test]
fn cancel_streaming_drains_terminal_done_and_ignores_ghost_updates() {
    let (mut runtime, mut state) = runtime_and_state();
    state.chat_state.is_loading = true;
    state.chat_state.messages.push(Message::user("hello"));
    state
        .chat_state
        .messages
        .push(Message::assistant_streaming());
    runtime.stream_message_index = Some(1);
    runtime.set_stream_message_content(&mut state, "partial answer", true);

    let (tx, rx) = mpsc::unbounded_channel();
    runtime.stream_rx = Some(rx);

    runtime.cancel_streaming(&mut state);

    // The stream stays connected in draining mode; the UI is back to
    // editing and the partial reply is finalized as visible text.
    assert!(runtime.stream_rx.is_some());
    assert!(runtime.turn_stream_in_flight());
    assert!(!state.chat_state.is_loading);
    assert!(!state.chat_state.messages[1].is_streaming);
    assert_eq!(state.chat_state.messages[1].content, "partial answer");

    // Residual updates from the still-running backend turn must be
    // ignored: no appended text, no ghost tool messages.
    tx.send(SessionTurnUpdate::AppendAssistantContent {
        agent_id: AgentId("cli-agent".to_string()),
        delta: " ghost tail".to_string(),
    })
    .expect("append update should send");
    tx.send(SessionTurnUpdate::Tool {
        agent_id: AgentId("cli-agent".to_string()),
        update: sample_tool_update("drain-1"),
    })
    .expect("tool update should send");

    assert!(runtime.poll_stream_updates(&mut state));
    assert_eq!(state.chat_state.messages.len(), 2);
    assert_eq!(state.chat_state.messages[1].content, "partial answer");
    assert!(state.chat_state.messages[1].tool_state.is_none());

    // The terminal `Done` carries the persisted partial history and must
    // refresh `session_messages` — this is exactly what `/save` waits for
    // via `settle_in_flight_turn`.
    let messages = vec![
        chat_text_message(xiaoo_api::chat::MessageRole::User, "hello"),
        chat_text_message(
            xiaoo_api::chat::MessageRole::Assistant,
            "partial answer (persisted)",
        ),
    ];
    tx.send(SessionTurnUpdate::Done {
        prompt_tokens_stale: false,
        prompt_tokens: 3,
        completion_tokens: 5,
        reasoning_tokens: 0,
        total_tokens: 8,
        cached_tokens: 0,
        estimated_input_tokens: 0,
        messages: messages.clone(),
        // A soft termination must stay invisible while draining a cancelled turn.
        turn_outcome: Some(TurnOutcome::BudgetExhausted),
    })
    .expect("done update should send");

    assert!(runtime.poll_stream_updates(&mut state));
    assert_eq!(state.session_messages, messages);
    assert!(runtime.stream_rx.is_none());
    assert!(!runtime.turn_stream_in_flight());
    // The drained Done must not add chat messages of its own.
    assert_eq!(state.chat_state.messages.len(), 2);
}

/// Late terminal events from a turn the user already cancelled must end
/// the drain quietly: a late `Err` must not inject a ghost error message
/// into the transcript, and a channel disconnect (backend task died
/// without a terminal update) must not show a disconnect notice after
/// the user already cancelled.
#[test]
fn drain_terminal_events_end_drain_without_ghost_messages() {
    enum Terminal {
        LateErr,
        ChannelDisconnect,
    }

    for terminal in [Terminal::LateErr, Terminal::ChannelDisconnect] {
        let (mut runtime, mut state) = runtime_and_state();
        state.chat_state.is_loading = true;
        state
            .chat_state
            .messages
            .push(Message::assistant_streaming());
        runtime.stream_message_index = Some(0);
        runtime.set_stream_message_content(&mut state, "partial answer", true);

        let (tx, rx) = mpsc::unbounded_channel();
        runtime.stream_rx = Some(rx);

        runtime.cancel_streaming(&mut state);

        match terminal {
            Terminal::LateErr => {
                tx.send(SessionTurnUpdate::Err("backend exploded".to_string()))
                    .expect("err update should send");
            }
            Terminal::ChannelDisconnect => drop(tx),
        }

        assert!(runtime.poll_stream_updates(&mut state));
        assert!(runtime.stream_rx.is_none());
        assert!(!runtime.turn_stream_in_flight());
        // No error/disconnect message was injected: the transcript keeps
        // only the cancelled partial reply.
        assert_eq!(state.chat_state.messages.len(), 1);
        assert_eq!(state.chat_state.messages[0].content, "partial answer");
    }
}

/// Esc pressed while the reveal buffer is still typing out an already
/// finished turn: the consumed-but-unapplied `Done` must survive the
/// cancel and still refresh `session_messages`.
#[test]
fn cancel_during_reveal_drain_still_applies_pending_done() {
    let (mut runtime, mut state) = runtime_and_state();
    state.chat_state.is_loading = true;
    state
        .chat_state
        .messages
        .push(Message::assistant_streaming());
    runtime.stream_message_index = Some(0);
    runtime.set_stream_message_content(&mut state, "done content", true);

    let messages = vec![
        chat_text_message(xiaoo_api::chat::MessageRole::User, "hello"),
        chat_text_message(xiaoo_api::chat::MessageRole::Assistant, "done content"),
    ];
    runtime.pending_stream_done = Some(PendingStreamDone {
        prompt_tokens_stale: false,
        prompt_tokens: 3,
        completion_tokens: 5,
        reasoning_tokens: 0,
        total_tokens: 8,
        estimated_input_tokens: 0,
        messages: messages.clone(),
        turn_outcome: None,
    });
    runtime.stream_rx = None;
    runtime.stream_reveal_buffer = "tail".to_string();

    runtime.cancel_streaming(&mut state);

    // The pending Done is kept so it can still be applied.
    assert!(runtime.turn_stream_in_flight());
    assert!(runtime.poll_stream_updates(&mut state));
    assert_eq!(state.session_messages, messages);
    assert!(!runtime.turn_stream_in_flight());
}

/// `settle_in_flight_turn` (the `/save` / interrupt auto-save wait) must
/// keep pumping `poll_stream_updates` outside the event loop until the
/// terminal `Done` of a cancelled turn lands, then return.
#[tokio::test]
async fn settle_in_flight_turn_pumps_drain_until_done() {
    let (mut runtime, mut state) = runtime_and_state();
    state.chat_state.is_loading = true;
    state
        .chat_state
        .messages
        .push(Message::assistant_streaming());
    runtime.stream_message_index = Some(0);
    runtime.set_stream_message_content(&mut state, "partial answer", true);

    let (tx, rx) = mpsc::unbounded_channel();
    runtime.stream_rx = Some(rx);

    runtime.cancel_streaming(&mut state);
    assert!(runtime.turn_stream_in_flight());

    // The terminal Done arrives asynchronously — after the backend
    // persists the partial state.
    let messages = vec![
        chat_text_message(xiaoo_api::chat::MessageRole::User, "hello"),
        chat_text_message(
            xiaoo_api::chat::MessageRole::Assistant,
            "partial answer (persisted)",
        ),
    ];
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        let _ = tx.send(SessionTurnUpdate::Done {
            prompt_tokens_stale: false,
            prompt_tokens: 3,
            completion_tokens: 5,
            reasoning_tokens: 0,
            total_tokens: 8,
            cached_tokens: 0,
            estimated_input_tokens: 0,
            messages,
            turn_outcome: None,
        });
    });

    runtime.settle_in_flight_turn(&mut state).await;

    assert!(!runtime.turn_stream_in_flight());
    assert!(runtime.stream_rx.is_none());
    assert_eq!(
        state.session_messages,
        vec![
            chat_text_message(xiaoo_api::chat::MessageRole::User, "hello"),
            chat_text_message(
                xiaoo_api::chat::MessageRole::Assistant,
                "partial answer (persisted)"
            ),
        ]
    );
}

/// With nothing in flight, `settle_in_flight_turn` must return immediately
/// (the common `/save` path while idle).
#[tokio::test]
async fn settle_in_flight_turn_returns_immediately_when_idle() {
    let (mut runtime, mut state) = runtime_and_state();
    assert!(!runtime.turn_stream_in_flight());
    runtime.settle_in_flight_turn(&mut state).await;
    assert!(state.chat_state.messages.is_empty());
}

#[test]
fn retry_exhaustion_stops_loading_and_waits_for_user_input() {
    let (mut runtime, mut state) = runtime_and_state();
    state.chat_state.is_loading = true;
    state
        .chat_state
        .messages
        .push(Message::assistant_streaming());
    runtime.stream_message_index = Some(0);
    let (tx, rx) = mpsc::unbounded_channel();
    runtime.stream_rx = Some(rx);
    tx.send(SessionTurnUpdate::Err(
        "LLM request failed after 6 attempts".into(),
    ))
    .unwrap();
    assert!(runtime.poll_stream_updates(&mut state));
    assert!(!state.chat_state.is_loading);
    assert!(!runtime.turn_stream_in_flight());
    assert!(runtime.stream_rx.is_none());
    assert!(state.chat_state.messages[0].content.contains("6 attempts"));
    runtime.poll_stream_updates(&mut state);
    assert!(!state.chat_state.is_loading);
}

#[tokio::test]
async fn checkpoint_restore_refreshes_chat_and_discards_old_reveal_buffer() {
    use crate::gateway_api::session::ChannelLoopEventSink;
    use std::sync::{Arc, Mutex};
    use xiaoo_api::runtime::{checkpoint::*, RuntimeState};

    for cancelled in [false, true] {
        let (mut runtime, mut state) = runtime_and_state();
        let context = SnapshotContext {
            session_id: state.session_id.clone(),
        };
        let backend = create(Default::default()).unwrap();
        let driver = backend
            .init(context.clone(), serde_json::json!({}))
            .await
            .unwrap()
            .driver
            .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = Arc::new(ChannelLoopEventSink::new(
            tx.clone(),
            Arc::new(Mutex::new(None)),
        ));
        driver.set_update_sink(sink.clone());
        assert_eq!(
            Arc::strong_count(&sink),
            1,
            "driver must not keep a finished turn alive"
        );
        let mut loop_state = RuntimeState::new(context.session_id.clone());
        let restored = vec![chat_text_message(
            xiaoo_api::chat::MessageRole::User,
            "saved question",
        )];
        *loop_state.messages.write() = restored.clone();
        let snapshot = backend.save(context.clone()).unwrap();
        driver.flush(&mut loop_state, &mut 1).await;
        assert!(rx.try_recv().is_err(), "save does not refresh the UI");
        loop_state.messages.write().push(chat_text_message(
            xiaoo_api::chat::MessageRole::Assistant,
            "discarded answer",
        ));
        backend
            .restore(
                context,
                RestoreRequest {
                    snapshot_id: snapshot.id,
                    mode: RestoreMode::EnsureSafeMode,
                },
            )
            .await
            .unwrap();
        assert!(
            rx.try_recv().is_err(),
            "accepting restore does not refresh the UI"
        );
        state
            .chat_state
            .messages
            .push(Message::assistant_streaming());
        state.chat_state.is_loading = true;
        runtime.stream_message_index = Some(0);
        runtime.stream_reveal_buffer = "discarded buffered answer".repeat(100);
        runtime.draining_after_cancel = cancelled;
        tx.send(SessionTurnUpdate::AppendAssistantContent {
            agent_id: AgentId("cli-agent".into()),
            delta: "discarded queued answer".into(),
        })
        .unwrap();
        driver.flush(&mut loop_state, &mut 1).await;
        // A stale session's restore must not overwrite this session's UI.
        tx.send(SessionTurnUpdate::CheckpointRestored {
            session_id: "other-session".into(),
            messages: Vec::new(),
            plan: xiaoo_shared::plan::TodoSnapshotUpdate {
                title: "stale plan".into(),
                items: Vec::new(),
            },
            truncation: Default::default(),
        })
        .unwrap();
        if cancelled {
            tx.send(SessionTurnUpdate::Done {
                prompt_tokens_stale: false,
                prompt_tokens: 0,
                completion_tokens: 0,
                reasoning_tokens: 0,
                total_tokens: 0,
                cached_tokens: 0,
                estimated_input_tokens: 0,
                messages: restored.clone(),
                turn_outcome: None,
            })
            .unwrap();
        } else {
            tx.send(SessionTurnUpdate::AppendAssistantContent {
                agent_id: AgentId("cli-agent".into()),
                delta: "new answer".into(),
            })
            .unwrap();
        }
        runtime.stream_rx = Some(rx);
        assert!(runtime.poll_stream_updates(&mut state));
        assert_eq!(
            without_token_cache(state.session_messages.clone()),
            restored
        );
        assert_eq!(state.chat_state.messages[0].content, "saved question");
        assert!(state
            .chat_state
            .messages
            .iter()
            .all(|m| !m.content.contains("discarded")));
        assert!(runtime.stream_reveal_buffer.is_empty());
        if cancelled {
            assert_eq!(state.chat_state.messages.len(), 1);
            assert!(!state.chat_state.is_loading);
        } else {
            assert_eq!(state.chat_state.messages.len(), 2);
            assert_eq!(state.chat_state.messages[1].content, "new answer");
            assert!(state.chat_state.is_loading);
        }
    }
}

#[test]
fn checkpoint_restore_replaces_or_clears_todo_panel_even_after_cancel() {
    use crate::gateway_api::session::ChannelLoopEventSink;
    use std::sync::{Arc, Mutex};
    use xiaoo_api::runtime::checkpoint::{CheckpointTodoItem, CheckpointUpdateSink};

    for cancelled in [false, true] {
        for empty in [false, true] {
            let mut runtime = GatewayRuntime::new(uuid::Uuid::new_v4().to_string());
            let mut state = test_state();
            runtime.apply_todo_snapshot(
                &mut state,
                xiaoo_shared::plan::todo_snapshot_from_tool_args(
                    r#"{"todos":[{"content":"future task","status":"completed"}]}"#,
                )
                .unwrap(),
            );
            let todos: Vec<CheckpointTodoItem> = if empty {
                Vec::new()
            } else {
                serde_json::from_value(serde_json::json!([
                    {"content":"saved completed", "status":"completed"},
                    {"content":"saved active", "status":"in_progress"},
                    {"content":"saved pending", "status":"pending"}
                ]))
                .unwrap()
            };
            let (tx, rx) = mpsc::unbounded_channel();
            let sink = ChannelLoopEventSink::new(tx, Arc::new(Mutex::new(None)));
            sink.on_restore(&state.session_id, &[], &todos, Default::default());
            // Ignore another session's restore, including its todo payload.
            sink.on_restore("other-session", &[], &[], Default::default());
            runtime.stream_rx = Some(rx);
            runtime.draining_after_cancel = cancelled;
            state.render_state.cached_area = Some(ratatui::layout::Rect::new(0, 0, 80, 24));
            assert!(runtime.poll_stream_updates(&mut state));
            if empty {
                assert!(state.plan_state.is_none());
            } else {
                assert_eq!(
                    state.plan_state.as_ref().unwrap().items,
                    vec![
                        (TodoDisplayStatus::Completed, "saved completed".into()),
                        (TodoDisplayStatus::InProgress, "saved active".into()),
                        (TodoDisplayStatus::Pending, "saved pending".into()),
                    ]
                );
            }
            assert!(state.render_state.cached_area.is_none());
        }
    }
}

/// Root-lane routing must be case-insensitive: the TUI lowercases ids
/// when resolving (`Config::resolve_default_agent_id`) while the daemon
/// reports the configured id verbatim, so a mixed-case
/// `[[agents.list]]` id must not fork `is_root_stream_agent` — that
/// would hide the daemon's root replies inside a phantom subagent lane
/// (`runtime_stream.rs`).
#[test]
fn root_stream_agent_matching_is_case_insensitive() {
    let (_, mut state) = runtime_and_state();
    let agent_config = std::sync::Arc::make_mut(&mut state.agent_config);
    agent_config.agents.default_agent_id = Some("Review".to_string());
    agent_config.agents.list = vec![xiaoo_shared::config_sections::AgentConfig {
        id: "Review".to_string(),
        ..xiaoo_shared::config_sections::AgentConfig::default()
    }];

    // Daemon reports the configured id verbatim ("Review"); the TUI
    // resolves the lowercased "review" — both spellings are root.
    assert!(super::is_root_stream_agent(
        &AgentId("Review".to_string()),
        &state
    ));
    assert!(super::is_root_stream_agent(
        &AgentId("review".to_string()),
        &state
    ));
    // Anything else is a subagent lane.
    assert!(!super::is_root_stream_agent(
        &AgentId("other".to_string()),
        &state
    ));
}
