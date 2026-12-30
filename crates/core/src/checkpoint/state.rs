use super::Snapshot;
use crate::{LoopState, LoopStateSnapshot};
use agent_types::{ChatMessage, ContentBlock, MessageRole};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct StoredCheckpoint {
    pub snapshot: Snapshot,
    pub context: Arc<ContextState>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ContextState {
    loop_state: LoopStateSnapshot,
    /// A completed assistant response at the tail marks an idle snapshot.
    ends_with_response: bool,
    turn_number: u32,
    plan_nudged: bool,
    #[serde(default)]
    empty_response_nudged: bool,
    last_failure_sig: Option<u64>,
    repeated_failure_count: u32,
    last_success_sig: Option<u64>,
    repeated_success_count: u32,
    tool_executed: bool,
    todos: Vec<tool::CheckpointTodoItem>,
}
impl ContextState {
    pub fn capture(state: &LoopState, turn_number: u32) -> Self {
        let loop_state = state.to_snapshot();
        let ends_with_response = loop_state.messages.last().is_some_and(|message| {
            message.role == MessageRole::Assistant
                && !message
                    .blocks
                    .iter()
                    .any(|block| matches!(block, ContentBlock::ToolUse { .. }))
        });
        Self {
            loop_state,
            ends_with_response,
            turn_number,
            plan_nudged: state.plan_nudged,
            empty_response_nudged: state.empty_response_nudged,
            last_failure_sig: state.last_failure_sig,
            repeated_failure_count: state.repeated_failure_count,
            last_success_sig: state.last_success_sig,
            repeated_success_count: state.repeated_success_count,
            tool_executed: state.tool_executed,
            todos: tool::checkpoint_todos(&state.session_id),
        }
    }
    pub fn restore(
        &self,
        state: &mut LoopState,
        turn_number: &mut u32,
        continuing: bool,
        new_input: Option<&ChatMessage>,
    ) {
        self.apply(state, turn_number);
        if self.ends_with_response && continuing {
            let mut messages = state.messages.write();
            if let Some(input) = new_input {
                // Idle A + the new input that starts this invocation.
                messages.push(input.clone());
            } else {
                // Continue within a running loop by replaying the final step.
                messages.pop();
            }
        }
        // 截断标记随回滚后的历史裁剪（放在尾部改写之后，pop 掉的锚点也算）
        state.prune_cutoff_markers();
    }

    pub(super) fn todos(&self) -> &[tool::CheckpointTodoItem] {
        &self.todos
    }

    pub fn apply(&self, state: &mut LoopState, turn_number: &mut u32) {
        // Keep the Arc shared with RuntimeView, and the current cancellation token.
        *state.messages.write() = self.loop_state.messages.as_ref().clone();
        state.turn_count = self.loop_state.turn_count;
        state.token_usage = self.loop_state.token_usage.clone();
        state.last_token_usage = self.loop_state.last_token_usage.clone();
        state.compression_meta = self.loop_state.compression_meta.clone();
        state.kv_cache_map = self.loop_state.kv_cache_map.clone();
        state.reset_token_calibration();
        // L2 发现账本随 LoopStateSnapshot 携带：restore 是历史回滚点，账本
        // 必须与回滚后的消息历史一致（提示消息与账本记录同源于快照）
        state.skill_hint_sent = self.loop_state.skill_hint_sent.clone();
        // write pivot 待补偿信号同理随快照回滚（checkpoint 捕获于挂起前，
        // 回滚后通常为空；非空时语义仍成立——信号晚于回滚点消费）
        state.pending_write_pivot = self.loop_state.pending_write_pivot.clone();
        // 截断标记同理随快照回滚
        state.output_budget_truncations = self.loop_state.output_budget_truncations.clone();
        state.max_turns_reached_message_timestamps_ms = self
            .loop_state
            .max_turns_reached_message_timestamps_ms
            .clone();
        state.plan_nudged = self.plan_nudged;
        state.empty_response_nudged = self.empty_response_nudged;
        state.last_failure_sig = self.last_failure_sig;
        state.repeated_failure_count = self.repeated_failure_count;
        state.last_success_sig = self.last_success_sig;
        state.repeated_success_count = self.repeated_success_count;
        state.tool_executed = self.tool_executed;
        *turn_number = self.turn_number;
        tool::restore_checkpoint_todos(&state.session_id, self.todos.clone());
    }
}
