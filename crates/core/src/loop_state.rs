use agent_contracts::UnifiedTokenEstimator;
use agent_types::compression::CompressionMeta;
use agent_types::outcome::TokenUsage;
use agent_types::ChatMessage;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use crate::kvcache::KvCacheMap;

/// Real-usage anchor: a request's `prompt_tokens` over that same request's
/// estimate. A caliber ratio, so it survives compaction; never persisted.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TokenCalibration {
    pub real_prompt_tokens: usize,
    pub estimated_input_tokens: usize,
}

impl TokenCalibration {
    /// Only ever scales up: the estimate stays a floor.
    pub fn factor(&self) -> f64 {
        if self.estimated_input_tokens == 0 || self.real_prompt_tokens == 0 {
            return 1.0;
        }
        let ratio = self.real_prompt_tokens as f64 / self.estimated_input_tokens as f64;
        ratio.clamp(1.0, 4.0)
    }
}

pub struct LoopState {
    pub session_id: String,
    pub messages: Arc<RwLock<Vec<ChatMessage>>>,
    pub turn_count: u32,
    /// Cumulative successful LLM requests in the current agent task.
    pub token_usage: TokenUsage,
    /// Latest request, used for context-window decisions.
    pub last_token_usage: TokenUsage,
    /// `last_token_usage` is real usage of a history that no longer exists.
    pub last_token_usage_stale: bool,
    pub compression_meta: CompressionMeta,
    pub kv_cache_map: KvCacheMap,
    pub cancel: CancellationToken,
    pub plan_nudged: bool,
    /// 空回合 nudge 已触发过一次；作用域同 `plan_nudged`，随 checkpoint 回滚。
    pub empty_response_nudged: bool,
    pub last_failure_sig: Option<u64>,
    pub repeated_failure_count: u32,
    pub last_success_sig: Option<u64>,
    pub repeated_success_count: u32,
    pub tool_executed: bool,
    /// Real-usage anchor (transient — see [`TokenCalibration`]).
    pub calibration: Option<TokenCalibration>,
    /// System + tools tokens of the last built request (compression runs before it).
    pub last_fixed_overhead_tokens: usize,
    /// Consecutive pre-check alarms that forced compression could not clear.
    pub pre_check_streak: u32,
    /// L2 skill 发现提示账本：记录"已提示过 / 已成功调用过（全文已在历史）"
    /// 的 skill 名。账本作用域内同一 skill 的提示至多一次（缓存红线）；
    /// 压缩时清空——历史已被重写，仍相关的 skill 可再次发现（Claude
    /// 再发现语义）
    pub skill_hint_sent: HashSet<String>,
    /// L2 write pivot 待补偿信号：suspended 批次中已完成写操作的路径
    /// （协议守卫推迟注入）。恢复 run 首轮（checkpoint restore 之后）
    /// 补偿注入并清空——消费即清，不区分是否命中；restore 若回滚越过
    /// 写操作，信号随快照一并复位（证据已不在历史）
    pub pending_write_pivot: Vec<String>,
    /// Output-cap truncations of the lane's cut-off rounds.
    pub output_budget_truncations: Vec<OutputBudgetTruncation>,
    /// `ChatMessage::timestamp_ms` each turn-count-capped round ended on.
    pub max_turns_reached_message_timestamps_ms: Vec<u64>,
}

/// Anchor and token accounting of a round the provider cut off at its output cap.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct OutputBudgetTruncation {
    /// `ChatMessage::timestamp_ms` of the message the lane ended on.
    pub message_timestamp_ms: u64,
    pub reasoning_tokens: u64,
    pub visible_tokens: u64,
}

/// A soft-termination marker a lane records when a round is cut off.
#[derive(Clone, Copy, Debug)]
pub enum CutoffMarker {
    OutputBudget(OutputBudgetTruncation),
    MaxTurns(u64),
}

/// Whether `timestamp_ms` still names a message this lane's transcript can render.
fn anchor_renders(messages: &[ChatMessage], timestamp_ms: u64) -> bool {
    messages.iter().any(|message| {
        message.timestamp_ms == timestamp_ms && message.projects_to_transcript_entry()
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoopStateSnapshot {
    pub session_id: String,
    /// Immutable history shared by session records, checkpoints and working
    /// memory. A resumed loop owns its mutable copy, isolated from readers.
    pub messages: Arc<Vec<ChatMessage>>,
    pub turn_count: u32,
    /// Cumulative successful LLM requests in the current agent task.
    pub token_usage: TokenUsage,
    /// Latest request, used for context-window decisions.
    #[serde(default)]
    pub last_token_usage: TokenUsage,
    /// `last_token_usage` is real usage of a history that no longer exists.
    /// Transient: a restore forces it back to `true`.
    #[serde(default)]
    pub last_token_usage_stale: bool,
    pub compression_meta: CompressionMeta,
    pub kv_cache_map: KvCacheMap,
    /// L2 skill 发现提示账本（`LoopState::skill_hint_sent` 的持久化形态），
    /// `serde(default)` 兼容旧快照
    #[serde(default)]
    pub skill_hint_sent: HashSet<String>,
    /// L2 write pivot 待补偿信号（`LoopState::pending_write_pivot` 的持久化
    /// 形态），`serde(default)` 兼容旧快照
    #[serde(default)]
    pub pending_write_pivot: Vec<String>,
    #[serde(default)]
    pub output_budget_truncations: Vec<OutputBudgetTruncation>,
    #[serde(default)]
    pub max_turns_reached_message_timestamps_ms: Vec<u64>,
}

impl LoopState {
    pub fn new(session_id: String) -> Self {
        Self::new_with_cancel(session_id, CancellationToken::new())
    }

    pub fn new_with_cancel(session_id: String, cancel: CancellationToken) -> Self {
        Self {
            session_id,
            messages: Arc::new(RwLock::new(Vec::new())),
            turn_count: 0,
            token_usage: TokenUsage::default(),
            last_token_usage: TokenUsage::default(),
            last_token_usage_stale: false,
            compression_meta: CompressionMeta::default(),
            kv_cache_map: KvCacheMap::default(),
            cancel,
            plan_nudged: false,
            empty_response_nudged: false,
            last_failure_sig: None,
            repeated_failure_count: 0,
            last_success_sig: None,
            repeated_success_count: 0,
            tool_executed: false,
            calibration: None,
            last_fixed_overhead_tokens: 0,
            pre_check_streak: 0,
            skill_hint_sent: HashSet::new(),
            pending_write_pivot: Vec::new(),
            output_budget_truncations: Vec::new(),
            max_turns_reached_message_timestamps_ms: Vec::new(),
        }
    }

    pub fn to_snapshot(&self) -> LoopStateSnapshot {
        self.snapshot_with_messages(self.messages.read().clone())
    }

    /// Reuse the finished loop's allocation unless a runtime view still
    /// owns the live history. Such views must keep their original contents.
    pub fn into_snapshot(mut self) -> LoopStateSnapshot {
        match Arc::get_mut(&mut self.messages) {
            Some(storage) => {
                let messages = std::mem::take(storage.get_mut());
                self.snapshot_with_messages(messages)
            }
            None => self.to_snapshot(),
        }
    }

    fn snapshot_with_messages(&self, messages: Vec<ChatMessage>) -> LoopStateSnapshot {
        LoopStateSnapshot {
            session_id: self.session_id.clone(),
            messages: Arc::new(messages),
            turn_count: self.turn_count,
            token_usage: self.token_usage.clone(),
            last_token_usage: self.last_token_usage.clone(),
            last_token_usage_stale: self.last_token_usage_stale,
            compression_meta: self.compression_meta.clone(),
            kv_cache_map: self.kv_cache_map.clone(),
            skill_hint_sent: self.skill_hint_sent.clone(),
            pending_write_pivot: self.pending_write_pivot.clone(),
            output_budget_truncations: self.output_budget_truncations.clone(),
            max_turns_reached_message_timestamps_ms: self
                .max_turns_reached_message_timestamps_ms
                .clone(),
        }
    }

    pub fn from_snapshot(snapshot: LoopStateSnapshot, cancel: CancellationToken) -> Self {
        let mut state = Self::new_with_cancel(snapshot.session_id, cancel);
        state.messages = Arc::new(RwLock::new(Arc::unwrap_or_clone(snapshot.messages)));
        state.turn_count = snapshot.turn_count;
        state.token_usage = snapshot.token_usage;
        state.last_token_usage = snapshot.last_token_usage;
        state.compression_meta = snapshot.compression_meta;
        state.kv_cache_map = snapshot.kv_cache_map;
        state.skill_hint_sent = snapshot.skill_hint_sent;
        state.pending_write_pivot = snapshot.pending_write_pivot;
        state.output_budget_truncations = snapshot.output_budget_truncations;
        state.max_turns_reached_message_timestamps_ms =
            snapshot.max_turns_reached_message_timestamps_ms;
        state.reset_token_calibration();
        state
    }

    /// Drops every transient token anchor; call wherever history is replaced wholesale.
    pub fn reset_token_calibration(&mut self) {
        self.calibration = None;
        self.last_fixed_overhead_tokens = 0;
        self.pre_check_streak = 0;
        self.last_token_usage_stale = true;
        let estimator = UnifiedTokenEstimator::new();
        for message in self.messages.write().iter_mut() {
            // A persisted cache may come from another estimator version.
            message.estimated_tokens = None;
            estimator.update_message_cache(message);
        }
    }

    /// Records `marker`, replacing an entry already anchored to the same message.
    pub fn record_cutoff_marker(&mut self, marker: CutoffMarker) {
        match marker {
            CutoffMarker::OutputBudget(truncation) => {
                match self.output_budget_truncations.iter_mut().find(|recorded| {
                    recorded.message_timestamp_ms == truncation.message_timestamp_ms
                }) {
                    Some(recorded) => *recorded = truncation,
                    None => self.output_budget_truncations.push(truncation),
                }
            }
            CutoffMarker::MaxTurns(timestamp_ms) => {
                if !self
                    .max_turns_reached_message_timestamps_ms
                    .contains(&timestamp_ms)
                {
                    self.max_turns_reached_message_timestamps_ms
                        .push(timestamp_ms);
                }
            }
        }
    }

    /// Drops the markers whose anchor no longer names a renderable message; call
    /// it wherever history is replaced wholesale (compression, checkpoint restore).
    pub fn prune_cutoff_markers(&mut self) {
        let messages = self.messages.read();
        self.output_budget_truncations
            .retain(|truncation| anchor_renders(&messages, truncation.message_timestamp_ms));
        self.max_turns_reached_message_timestamps_ms
            .retain(|timestamp_ms| anchor_renders(&messages, *timestamp_ms));
    }

    pub fn messages_arc(&self) -> Arc<RwLock<Vec<ChatMessage>>> {
        Arc::clone(&self.messages)
    }

    /// Run a closure with a borrowed read view of the messages, without
    /// cloning the entire `Vec<ChatMessage>`. The closure must not mutate
    /// `self.messages` and should be short-lived (no holding the read
    /// guard across `.await`).
    ///
    /// Prefer this over `self.messages.read().clone()` when the consumer
    /// only needs `&[ChatMessage]` (e.g. token estimation, secret
    /// extraction, compression analysis).
    pub fn with_messages<R>(&self, f: impl FnOnce(&[ChatMessage]) -> R) -> R {
        let guard = self.messages.read();
        f(&guard)
    }
}
