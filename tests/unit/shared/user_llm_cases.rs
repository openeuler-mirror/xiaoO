//! Inputs for both application binaries. The local provider needs no network
//! access when the context window is explicit.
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
