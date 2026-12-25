//! Turn request/result types for the gateway service layer.
//!
//! The wire-facing request types ([`AppTurnRequest`] and its supporting
//! [`GatewayEntryContext`] / [`GatewayEntryKind`] / [`LlmRuntimeConfig`] /
//! [`TurnMention`]) live in [`protocol::wire`] and are re-exported here
//! to preserve existing import paths. The service-layer result type
//! [`AppTurnResult`] and its [`TurnOutcome`] tag stay defined here — they are
//! in-process turn outcomes, not wire-contract payloads, so they belong in
//! the service layer.

pub use protocol::wire::{
    AppTurnRequest, GatewayEntryContext, GatewayEntryKind, LlmRuntimeConfig, RuntimeTurnRequest,
    TurnMention,
};

use agent_types::ChatMessage;
use serde::{Deserialize, Serialize};

/// Terminal kind of a completed (non-error) root turn, mirroring the four
/// `Ok` variants of [`agent_types::outcome::AgentOutcome`]. Carried on
/// [`AppTurnResult`] so downstream consumers (notably the
/// `*.Session.lifecycle.state` plugin hook) can distinguish a normal
/// completion from a soft termination (`max_turns_reached` /
/// `budget_exhausted` / `cancelled`). True errors stay on the `Err` side of
/// `Result<AppTurnResult, _>` and are out of scope for this enum.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    Complete,
    MaxTurnsReached,
    BudgetExhausted,
    Cancelled,
}

impl TurnOutcome {
    /// Snake-case tag used in hook payloads (matches the serde renaming).
    pub fn as_tag(&self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::MaxTurnsReached => "max_turns_reached",
            Self::BudgetExhausted => "budget_exhausted",
            Self::Cancelled => "cancelled",
        }
    }

    /// Inverse of [`Self::as_tag`]; `None` for an empty or unknown tag.
    pub fn from_tag(tag: &str) -> Option<Self> {
        serde_json::from_value(serde_json::Value::String(tag.to_owned())).ok()
    }
}

#[derive(Debug, Clone)]
pub struct AppTurnResult {
    pub raw_reply: String,
    pub visible_reply: String,
    pub messages: Vec<ChatMessage>,
    /// Accumulated usage for the current agent task (all tool rounds).
    pub total_token_usage: agent_types::outcome::TokenUsage,
    /// Latest request; legacy flat fields below retain their context-window semantics.
    pub last_token_usage: agent_types::outcome::TokenUsage,
    /// Real usage of a history that no longer exists; occupancy is
    /// `estimated_input_tokens`.
    pub last_token_usage_stale: bool,
    pub prompt_tokens: u64,
    /// Provider completion tokens for the latest request — INCLUDES
    /// reasoning tokens (OpenAI `completion_tokens` semantics). External
    /// surfaces that follow opencode accounting subtract `reasoning_tokens`
    /// to report visible output.
    pub completion_tokens: u64,
    /// Reasoning/thinking tokens for the latest request; a subset of
    /// `completion_tokens` (zero when the provider reports no breakdown).
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub cached_tokens: u64,
    /// Prompt tokens written to the provider cache (zero when unreported).
    pub cache_write_tokens: u64,
    pub estimated_input_tokens: u64,
    pub outcome: TurnOutcome,
    /// Actions requested by `*.Session.lifecycle.state` plugin hookers after
    /// the turn terminated. Collected by `run_turn_inner` (await variant, not
    /// fire-and-forget) and executed daemon-side via `HookActionSink`. Callers
    /// that expose a UI (daemon HTTP/SSE, TUI) forward these to the client so
    /// it can switch session focus / sync titles. CLI and channel callers
    /// currently ignore this field.
    pub hook_actions: Vec<agent_types::hook::HookAction>,
}

impl AppTurnResult {
    /// Visible output tokens for the latest request under opencode
    /// accounting: provider `completion_tokens` minus `reasoning_tokens`.
    pub fn visible_completion_tokens(&self) -> u64 {
        self.completion_tokens.saturating_sub(self.reasoning_tokens)
    }
}
