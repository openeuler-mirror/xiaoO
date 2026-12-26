//! Context budget shared by every assembly path (local CLI/TUI and daemon).

use agent_types::TokenBudgetConfig;
use xiaoo_api::chat::system_reserve;

/// The ratios already apply to the real input budget, hence `hard_limit_ratio: 1.0`.
pub fn resolve_token_budget(window: usize, reserved_for_output: usize) -> TokenBudgetConfig {
    TokenBudgetConfig {
        total_budget: window,
        reserved_for_output,
        reserved_for_system: system_reserve(window),
        hard_limit_ratio: 1.0,
    }
}
