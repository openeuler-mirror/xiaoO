//! Model configurations shared by the local clients and daemon tests.
pub const VALID: &str = r#"
[llm]
provider = "local"
model = "fixture-model"
api_base = "   "
max_tokens = 3072
context_window = 49152
reasoning_effort = "high"
kvcache_enabled = true
kvcache_debug_enabled = true
"#;

pub const MISSING_KEY: &str = "XIAOO_TEST_UNSET_EXPLICIT_MODEL_KEY_7341";

pub fn invalid_configs() -> Vec<String> {
    let mut cases = vec![
        VALID.replace("provider = \"local\"", ""),
        VALID.replace("model = \"fixture-model\"", ""),
        format!("{VALID}[compact]\nsummary_llm_max_tokens = 'sensitive-value'"),
        VALID.replace("3072", "0"),
        VALID.replace("3072", "-1"),
        VALID.replace("49152", "4294967296"),
        "[[llm.models]]\nprovider='local'\nmodel='test'\napi_key_env=' '".into(),
        format!("{VALID}[llm.rate_limit]\nmax_concurrent = 'sensitive-value'"),
        format!("{VALID}[llm.request_header]\nx-test = 1"),
        VALID.replace("49152", "0"),
        VALID.replace("\"high\"", "\"unknown\""),
        format!("{VALID}api_key_env = '{MISSING_KEY}'\n"),
        format!("{VALID}api_key_env = '  '\n"),
    ];
    for field in [
        "provider",
        "model",
        "api_base",
        "api_key_env",
        "max_tokens",
        "context_window",
        "reasoning_effort",
        "kvcache_enabled",
        "kvcache_debug_enabled",
    ] {
        let mut config = VALID
            .lines()
            .filter(|line| !line.starts_with(field))
            .collect::<Vec<_>>()
            .join("\n");
        config.push_str(&format!("\n{field} = ['sensitive-value']\n"));
        cases.push(config);
    }
    cases
}

pub const LARGE_WINDOW: &str = r#"
[llm]
provider = "local"
model = "large-window"
api_base = "http://127.0.0.1:1/v1"
context_window = 1048576
kvcache_enabled = true
kvcache_debug_enabled = true

[compact]
auto_compact_ratio = 0.6
summary_llm_max_tokens = 8192
"#;

pub fn assert_turn_budget(
    budget: &xiaoo_api::chat::TokenBudgetConfig,
    window: usize,
    max_tokens: u32,
) {
    let max_tokens = max_tokens as usize;
    let history_limit = xiaoo_api::llm::CompactionPolicy::from_budget(budget)
        .history_limit()
        .unwrap();
    assert_eq!(budget.total_budget, window);
    assert!(history_limit > 0);
    assert!(history_limit + budget.reserved_for_system + max_tokens <= budget.total_budget);
    assert_eq!(budget.reserved_for_output, max_tokens);
    assert_eq!(budget.reserved_for_system, 2048);
    assert_eq!(budget.hard_limit_ratio, 1.0);
}
