use super::*;
use std::io::Write;
use tempfile::NamedTempFile;

/// Writes the TOML to a temp file and loads it — every parse case shares
/// this plumbing.
fn load_config(content: &str) -> FileConfig {
    let mut temp_file = NamedTempFile::new().unwrap();
    temp_file.write_all(content.as_bytes()).unwrap();
    temp_file.flush().unwrap();
    FileConfig::load_from_path(temp_file.path(), false)
}

#[test]
fn load_subagent_config_reads_roles_with_prompts_and_max_turns() {
    let config = load_config(
        r#"
[llm]
provider = "anthropic"
model = "claude-sonnet-4-20250514"

[subagent.code_reviewer]
description = "Code review specialist"
prompt = "You are a code review specialist."
max_turns = 5

[subagent.test_writer]
description = "Test writing specialist"
prompt = "You are a test writing specialist."
max_turns = 8
"#,
    );

    assert_eq!(config.subagent.len(), 2);
    assert!(config.subagent.contains_key("code_reviewer"));
    assert!(config.subagent.contains_key("test_writer"));

    let reviewer = config.subagent.get("code_reviewer").unwrap();
    assert_eq!(reviewer.description, "Code review specialist");
    assert_eq!(
        reviewer.prompt,
        Some("You are a code review specialist.".to_string())
    );
    assert_eq!(reviewer.max_turns, Some(5));

    let writer = config.subagent.get("test_writer").unwrap();
    assert_eq!(writer.description, "Test writing specialist");
    assert_eq!(writer.max_turns, Some(8));
}

#[test]
fn subagent_tools_config_parses_per_tool_visibility_flags() {
    let config = load_config(
        r#"
[llm]
provider = "openai"

[subagent.limited_agent]
description = "Agent with limited tools"
tools = { "bash" = true, "read" = true }
"#,
    );

    assert_eq!(config.subagent.len(), 1);
    let agent = config.subagent.get("limited_agent").unwrap();
    assert_eq!(agent.tools.len(), 2);
    assert_eq!(agent.tools.get("bash"), Some(&true));
    assert_eq!(agent.tools.get("read"), Some(&true));
    assert_eq!(agent.tools.get("write"), None);
}

#[test]
fn config_without_subagent_section_has_no_roles() {
    let config = load_config(
        r#"
[llm]
provider = "anthropic"
"#,
    );

    assert_eq!(config.subagent.len(), 0);
}

#[test]
fn memory_automation_section_is_parsed_field_by_field() {
    let config = load_config(
        r#"
[memory_automation]
enabled = true
server = "ram-a"
recall_top_k = 3
recall_token_budget = 128
context_messages = 2
queue_path = "/tmp/xiaoo-memory-queue.jsonl"
queue_capacity = 32
max_retries = 4
retry_backoff_ms = 50
allowed_agent_roles = ["main", "researcher"]
"#,
    );

    assert!(config.memory_automation.enabled);
    assert_eq!(config.memory_automation.server, "ram-a");
    assert_eq!(config.memory_automation.recall_top_k, 3);
    assert_eq!(config.memory_automation.recall_token_budget, 128);
    assert_eq!(config.memory_automation.context_messages, 2);
    assert_eq!(config.memory_automation.queue_capacity, 32);
    assert_eq!(config.memory_automation.max_retries, 4);
    assert_eq!(config.memory_automation.retry_backoff_ms, 50);
    assert_eq!(
        config.memory_automation.allowed_agent_roles,
        vec!["main".to_string(), "researcher".to_string()]
    );
}

#[test]
fn operation_backend_options_keep_isolation_settings() {
    let config = load_config(
        r#"
[llm]
provider = "openai"

[operation_backend]
kind = "local"

[operation_backend.options.isolation]
kind = "linux_dynsandbox"
allow_network = false
readable_roots = ["/home/alice/project"]
writable_roots = ["/home/alice/project/.xiaoo-tmp"]
"#,
    );

    let backend = config.operation_backend.expect("operation_backend");
    assert_eq!(backend.kind, "local");
    assert_eq!(backend.options["isolation"]["kind"], "linux_dynsandbox");
    assert_eq!(backend.options["isolation"]["allow_network"], false);
    assert_eq!(
        backend.options["isolation"]["readable_roots"][0],
        "/home/alice/project"
    );
    assert_eq!(
        backend.options["isolation"]["writable_roots"][0],
        "/home/alice/project/.xiaoo-tmp"
    );
}

#[test]
fn llm_rate_limit_section_parses_explicit_values_and_defaults_missing_fields() {
    // (rate_limit body, expected max_concurrent, expected requests_per_minute)
    for (body, expected_concurrent, expected_rpm) in [
        ("max_concurrent = 2\nrequests_per_minute = 10", 2, 10),
        (
            "max_concurrent = 3",
            3,
            xiaoo_api::llm::RateLimitSettings::default().requests_per_minute,
        ),
    ] {
        let config = load_config(&format!(
            "\n[llm]\nprovider = \"openai\"\n\n[llm.rate_limit]\n{body}\n"
        ));
        let rate_limit = config
            .llm
            .and_then(|llm| llm.rate_limit)
            .expect("llm.rate_limit");
        assert_eq!(rate_limit.max_concurrent, expected_concurrent);
        assert_eq!(rate_limit.requests_per_minute, expected_rpm);
    }
}

#[test]
fn malformed_llm_fields_keep_other_cli_sections() {
    let temp = NamedTempFile::new().unwrap();
    std::fs::write(
        temp.path(),
        r#"
[llm]
provider = "openai"
api_key_env = 42

[compact]
summary_max_tokens = 128
summary_llm_attempt_timeout_secs = 300

[trace]
enabled = true

[skills]
allow_scripts = true

[hooker]
default = "none"

[operation_backend]
kind = "local"

[subagent.review]
description = "Reviewer"

[[mcp.servers]]
name = "example"
transport = "stdio"
command = "example"

[memory_automation]
enabled = true
"#,
    )
    .unwrap();

    for config in [
        FileConfig::load_from_path(temp.path(), false),
        FileConfig::try_load_from_path(temp.path(), true).unwrap(),
    ] {
        assert!(config.llm.is_none());
        assert!(config.request_headers_error.is_none());
        let compact = config.compact.unwrap();
        assert_eq!(compact.summary_max_tokens, Some(128));
        assert_eq!(compact.summary_llm_attempt_timeout_secs, Some(300));
        assert_eq!(config.trace.unwrap()["enabled"], true);
        assert!(config.skills.is_some());
        assert!(config.hooker.is_some());
        assert_eq!(config.operation_backend.unwrap().kind, "local");
        assert!(config.subagent.contains_key("review"));
        assert_eq!(config.mcp.servers[0].name, "example");
        assert!(config.memory_automation.enabled);
    }
}

#[test]
fn malformed_request_header_tables_are_reported_without_exposing_values() {
    let temp = NamedTempFile::new().unwrap();
    for table in ["request_header", "request_header_env"] {
        std::fs::write(
            temp.path(),
            format!(
                r#"
[llm.{table}]
x-route = ["do-not-print-this-value"]

[subagent.review]
description = "Reviewer"
"#,
            ),
        )
        .unwrap();

        let config = FileConfig::try_load_from_path(temp.path(), true).unwrap();
        let error = config.request_headers_error.expect("invalid header table");
        assert!(error.contains(&format!("llm.{table}")));
        assert!(!error.contains("do-not-print-this-value"));
        assert!(config.subagent.contains_key("review"));
    }
}

// ── [[llm.models]] array form ────────────────────────────────────────────────

#[test]
fn llm_models_first_entry_is_normalized_into_flat_fields() {
    let config = load_config(
        r#"
[[llm.models]]
provider = "zai"
model = "glm-5"
api_base = "https://open.bigmodel.cn/api/paas/v4"
api_key_env = "ZHIPU_API_KEY"

[[llm.models]]
provider = "deepseek"
model = "deepseek-chat"
api_key_env = "DEEPSEEK_API_KEY"

[compact]
summary_max_tokens = 128
"#,
    );

    let llm = config.llm.expect("llm section should parse");
    // First-wins: entry 0 fills the flat positions; the array is retained.
    assert_eq!(llm.provider.as_deref(), Some("zai"));
    assert_eq!(llm.model.as_deref(), Some("glm-5"));
    assert_eq!(
        llm.api_base.as_deref(),
        Some("https://open.bigmodel.cn/api/paas/v4")
    );
    assert_eq!(llm.api_key_env.as_deref(), Some("ZHIPU_API_KEY"));
    assert_eq!(llm.models.len(), 2);
    assert_eq!(llm.models[1].provider, "deepseek");
    assert!(config.llm_models_error.is_none());
    assert_eq!(config.compact.unwrap().summary_max_tokens, Some(128));

    // Omitted optionals stay unset (no provider-default fill-in).
    let llm = load_config(
        r#"
[[llm.models]]
provider = "deepseek"
model = "deepseek-chat"
"#,
    )
    .llm
    .expect("llm section should parse");
    assert_eq!(llm.provider.as_deref(), Some("deepseek"));
    assert_eq!(llm.model.as_deref(), Some("deepseek-chat"));
    assert_eq!(llm.api_base, None);
    assert_eq!(llm.api_key_env, None);
}

#[test]
fn llm_models_entry_level_request_headers_normalize_to_flat_slot() {
    let config = load_config(
        r#"
[[llm.models]]
provider = "openai-compatible"
model = "qwen3.7-plus"
api_base = "https://example.com/compatible-mode/v1"
api_key_env = "QWEN_API_KEY"

[llm.models.request_header]
X-Gateway-Auth = "alpha"
"#,
    );

    let llm = config.llm.expect("llm section should parse");
    assert_eq!(
        llm.request_headers
            .request_header
            .as_ref()
            .and_then(|map| map.get("X-Gateway-Auth").map(String::as_str)),
        Some("alpha")
    );
}

#[test]
fn llm_models_conflicting_with_flat_keys_is_a_hard_error() {
    let config = load_config(
        r#"
[llm]
provider = "anthropic"
model = "claude-sonnet-4-20250514"

[[llm.models]]
provider = "zai"
model = "glm-5"
"#,
    );

    let error = config.llm_models_error.expect("conflict must be reported");
    assert!(error.contains("mutually exclusive"));
    assert!(error.contains("llm.provider"));
    assert!(error.contains("llm.model"));
}

#[test]
fn malformed_llm_models_array_is_a_hard_error_not_a_silent_fallback() {
    // Missing provider; unrelated sections stay usable by other commands.
    let temp = NamedTempFile::new().unwrap();
    std::fs::write(
        temp.path(),
        r#"
[[llm.models]]
model = "glm-5"
api_key_env = "ZHIPU_API_KEY"

[subagent.review]
description = "Reviewer"
"#,
    )
    .unwrap();

    let config = FileConfig::try_load_from_path(temp.path(), true).unwrap();
    assert!(config.llm.is_none());
    let error = config.llm_models_error.expect("malformed array must error");
    assert!(error.contains("[[llm.models]]"));
    assert!(config.subagent.contains_key("review"));

    // A bodyless table header is one entry missing its required keys.
    let temp = NamedTempFile::new().unwrap();
    std::fs::write(temp.path(), "\n[[llm.models]]\n").unwrap();

    let config = FileConfig::try_load_from_path(temp.path(), true).unwrap();
    assert!(config.llm.is_none());
    assert!(config.llm_models_error.is_some());
}

#[test]
fn empty_llm_models_array_keeps_flat_behavior_unchanged() {
    let config = load_config(
        r#"
[llm]
provider = "anthropic"
model = "claude-sonnet-4-20250514"
models = []
"#,
    );

    let llm = config.llm.expect("llm section should parse");
    assert_eq!(llm.provider.as_deref(), Some("anthropic"));
    assert_eq!(llm.model.as_deref(), Some("claude-sonnet-4-20250514"));
    assert!(llm.models.is_empty());
    assert!(config.llm_models_error.is_none());
}
