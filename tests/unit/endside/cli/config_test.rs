use super::*;
use std::io::Write;
use tempfile::NamedTempFile;
use xiaoo_shared::testing::guard_rate_limit_settings;

fn load_from_path(path: &Path, debug: bool) -> FileConfig {
    FileConfig::read(path, debug, false, false).unwrap_or_else(|error| {
        eprintln!("[config] {error}");
        FileConfig::default()
    })
}

/// Writes the TOML to a temp file and loads it — every parse case shares
/// this plumbing.
fn load_config(content: &str) -> FileConfig {
    let mut temp_file = NamedTempFile::new().unwrap();
    temp_file.write_all(content.as_bytes()).unwrap();
    temp_file.flush().unwrap();
    load_from_path(temp_file.path(), false)
}

/// Test-local wrapper: read a path as if it were the platform default.
fn try_load_from_path(path: &Path, debug: bool) -> Result<FileConfig, String> {
    FileConfig::try_load_resolved(
        &xiaoo_shared::config::ResolvedConfigPath {
            path: path.to_path_buf(),
            source: xiaoo_shared::config::ConfigPathSource::Default,
        },
        debug,
    )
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
            .expect("llm.rate_limit")
            .settings;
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

    assert!(try_load_from_path(temp.path(), true).is_err());
    let config = load_from_path(temp.path(), false);
    assert!(config.llm.is_none());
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

        let error = try_load_from_path(temp.path(), true).unwrap_err();
        let config = load_from_path(temp.path(), false);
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
    let temp = NamedTempFile::new().unwrap();
    std::fs::write(
        temp.path(),
        r#"
[llm]
provider = "anthropic"
model = "claude-sonnet-4-20250514"

[[llm.models]]
provider = "zai"
model = "glm-5"
"#,
    )
    .unwrap();

    let error = try_load_from_path(temp.path(), false).unwrap_err();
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

    let error = try_load_from_path(temp.path(), true).unwrap_err();
    let config = load_from_path(temp.path(), false);
    assert!(config.llm.is_none());
    assert!(error.contains("[[llm.models]]"));
    assert!(config.subagent.contains_key("review"));

    // A bodyless table header is one entry missing its required keys.
    let temp = NamedTempFile::new().unwrap();
    std::fs::write(temp.path(), "\n[[llm.models]]\n").unwrap();

    assert!(try_load_from_path(temp.path(), true).is_err());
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
}

#[path = "../../shared/user_llm_cases.rs"]
mod cases;

fn local_model(path: &Path) -> Result<UserLlmConfig, String> {
    let config = try_load_from_path(path, false)?;
    resolve_model(config.llm.unwrap_or_default(), None, None, None, None).map(|(model, _)| model)
}

async fn tui_model(path: &Path) -> anyhow::Result<crate::gateway::HostedSessionRuntimeConfig> {
    use crate::gateway_api::runtime_request::{build_runtime_config_from_inputs, TurnConfigInputs};
    let (config, _) = crate::config::Config::load_from_with_content(path)?;
    let config = crate::config::require_tui_bootstrap_config(Some(config), path)?;
    let state = crate::app_state::AppState::new_with_config(
        &config,
        path.to_owned(),
        path.parent().unwrap().to_owned(),
        None,
    )?;
    build_runtime_config_from_inputs(TurnConfigInputs::from_state(&state))
        .await
        .map_err(anyhow::Error::msg)
}

#[tokio::test]
async fn local_clients_use_the_same_user_model() {
    use xiaoo_api::chat::ReasoningEffort;
    let _guard = guard_rate_limit_settings().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config.toml");
    std::fs::write(&path, cases::VALID).unwrap();
    let cli = local_model(&path).unwrap();
    let tui = tui_model(&path).await.unwrap();
    let (acp, _, settings) = crate::acp::user_model_from_path(&path).await.unwrap();
    assert_eq!(cli.max_tokens, Some(3072));
    assert_eq!(cli.context_window, Some(49152));
    assert_eq!(cli.reasoning_effort, Some(ReasoningEffort::High));
    assert_eq!(cli.api_base, None);
    assert_eq!(tui.api_base, cli.api_base);
    assert!(tui.descriptor.feature_flags.kvcache_enabled);
    assert!(tui.descriptor.feature_flags.kvcache_debug_enabled);
    assert_eq!(acp.api_base, cli.api_base);
    assert_eq!(acp.max_tokens, cli.max_tokens);
    assert_eq!(acp.context_window, cli.context_window);
    assert_eq!(Some(acp.default_reasoning), cli.reasoning_effort);
    assert_eq!(
        tui.descriptor.llm.unwrap().reasoning_effort,
        cli.reasoning_effort
    );
    for budget in [tui.descriptor.token_budget, settings.token_budget] {
        assert_eq!(budget.total_budget, 49152);
        assert_eq!(budget.reserved_for_output, 3072);
    }
}

#[tokio::test]
async fn local_clients_reject_invalid_settings_and_missing_credentials() {
    let _guard = guard_rate_limit_settings().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config.toml");
    for content in cases::invalid_configs() {
        std::fs::write(&path, &content).unwrap();
        let error = local_model(&path).unwrap_err();
        assert!(!error.contains("sensitive-value"));
        assert!(tui_model(&path).await.is_err(), "{content}");
        assert!(
            crate::acp::user_model_from_path(&path).await.is_err(),
            "{content}"
        );
    }
}

#[test]
fn omitted_limits_stay_unset_and_flags_can_supply_the_model() {
    let raw: UserLlmConfig = toml::from_str("").unwrap();
    assert!(raw.kvcache_enabled.is_none());
    assert!(raw.kvcache_debug_enabled.is_none());
    let (llm, key) = resolve_model(
        raw,
        Some("openai".into()),
        Some("test".into()),
        None,
        Some("explicit".into()),
    )
    .unwrap();
    assert_eq!(key.as_deref(), Some("explicit"));
    assert_eq!(llm.context_window, None);
    assert_eq!(llm.max_tokens, None);
    assert_eq!(llm.reasoning_effort, None);
    assert!(resolve_model(UserLlmConfig::default(), None, None, None, None).is_err());
}

#[test]
fn changing_provider_discards_the_previous_model_settings() {
    let raw = load_config(cases::VALID).llm.unwrap();
    let (same, _) = resolve_model(raw.clone(), Some("LOCAL".into()), None, None, None).unwrap();
    assert_eq!(same.context_window, Some(49152));
    assert_eq!(same.max_tokens, Some(3072));
    assert_eq!(
        same.reasoning_effort,
        Some(xiaoo_api::chat::ReasoningEffort::High)
    );

    let (changed, _) = resolve_model(raw, Some("ollama".into()), None, None, None).unwrap();
    assert_eq!(changed.context_window, None);
    assert_eq!(changed.max_tokens, None);
    assert_eq!(changed.reasoning_effort, None);
}

#[test]
fn provider_override_does_not_adopt_unowned_connection_settings() {
    let mut raw = load_config(
        r#"
[llm]
api_base = "https://private.example/v1"
api_key_env = "PRIVATE_API_KEY"
[llm.request_header]
x-route = "private"
[llm.profiles.local]
provider = "ollama"
model = "llama3"
"#,
    )
    .llm
    .unwrap();
    let provider = Some("openai".to_owned());
    let model = Some("fixture".to_owned());
    let error =
        resolve_model(raw.clone(), provider.clone(), model.clone(), None, None).unwrap_err();
    assert!(error.contains("--api-key"));

    raw.api_key_env = None;
    let (changed, key) = resolve_model(raw, provider, model, None, None).unwrap();
    assert!(key.is_none());
    assert!(changed.api_key_env.is_none());
    assert!(changed.api_base.is_none());
    assert!(changed.request_headers.is_empty());
}

#[test]
fn connection_overrides_do_not_forward_file_credentials_or_headers() {
    let raw: UserLlmConfig = toml::from_str(&format!(
        "provider = 'openai'\nmodel = 'fixture'\napi_key_env = '{}'\n[request_header]\nx-route = 'private'",
        cases::MISSING_KEY
    )).unwrap();
    let endpoint = Some("https://other.example/v1".to_owned());
    assert!(resolve_model(raw.clone(), None, None, endpoint.clone(), None).is_err());
    let (changed, key) =
        resolve_model(raw, None, None, endpoint.clone(), Some("override".into())).unwrap();
    assert_eq!(changed.api_base, endpoint);
    assert!(changed.request_headers.is_empty());
    assert!(changed.api_key_env.is_none());
    assert_eq!(key.as_deref(), Some("override"));
}

#[tokio::test]
async fn local_clients_share_the_large_window_fallback() {
    assert_local_budget(cases::LARGE_WINDOW, 1_048_576, 104_857).await;
}

#[tokio::test]
async fn local_clients_bound_inferred_output_to_leave_one_input_token() {
    let file = cases::LARGE_WINDOW.replace("1048576", "2050");
    assert_local_budget(&file, 2050, 1).await;
}

#[tokio::test]
async fn local_clients_use_the_catalog_output_and_configured_window() {
    let mut server = mockito::Server::new_async().await;
    let catalog = server.mock("GET", "/v1/models")
        .with_header("content-type", "application/json")
        .with_body(r#"{"data":[{"id":"large-window","context_length":2000000,"max_output_tokens":65536}]}"#)
        .expect(1).create_async().await;
    let file = cases::LARGE_WINDOW
        .replace("http://127.0.0.1:1", &server.url())
        .replace("1048576", "200000");
    assert_local_budget(&file, 200_000, 65_536).await;
    catalog.assert_async().await;
}

async fn assert_local_budget(content: &str, window: u32, expected: u32) {
    use crate::cli::{build_llm_provider, resolve_cli_budget};
    let _guard = guard_rate_limit_settings().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config.toml");
    std::fs::write(&path, content).unwrap();
    let file = local_model(&path).unwrap();
    assert_eq!(file.max_tokens, None);
    let mut cli = crate::cli::tests::test_config();
    cli.provider = file.provider.unwrap();
    cli.model = file.model.unwrap();
    cli.api_base = file.api_base;
    cli.file_context_window = file.context_window;
    cli.turn_max_tokens = file.max_tokens;
    let provider = build_llm_provider(&cli, None).unwrap();
    let cli = resolve_cli_budget(&cli, &provider, &path).await.unwrap();
    let tui = tui_model(&path).await.unwrap();
    let (acp, _, settings) = crate::acp::user_model_from_path(&path).await.unwrap();
    assert_eq!(cli.max_tokens, expected);
    assert_eq!(acp.max_tokens, Some(expected));
    assert_eq!(acp.context_window, Some(window));
    assert_eq!(acp.reserved_for_output, Some(expected));
    for b in [
        &cli.token_budget,
        &tui.descriptor.token_budget,
        &settings.token_budget,
    ] {
        cases::assert_turn_budget(b, window as usize, cli.max_tokens);
    }
    assert!(settings.kvcache_enabled && settings.kvcache_debug_enabled);
    for compact in [tui.compact.unwrap(), settings.compact] {
        assert_eq!(compact.auto_compact_ratio, Some(0.6));
        assert_eq!(compact.summary_llm_max_tokens, Some(8192));
    }
}

#[tokio::test]
async fn user_acp_and_tui_apply_admission_limits() {
    use xiaoo_api::llm::{global_settings, RateLimitSettings};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config.toml");
    std::fs::write(
        &path,
        format!(
            "{}[llm.rate_limit]\nmax_concurrent=3\nrequests_per_minute=90",
            cases::VALID
        ),
    )
    .unwrap();
    let expected = RateLimitSettings {
        max_concurrent: 3,
        requests_per_minute: 90,
    };
    {
        let _guard = guard_rate_limit_settings().await;
        crate::acp::user_model_from_path(&path).await.unwrap();
        assert_eq!(global_settings(), expected);
    }
    let _guard = guard_rate_limit_settings().await;
    tui_model(&path).await.unwrap();
    assert_eq!(global_settings(), expected);
}

#[tokio::test]
async fn user_acp_rejects_invalid_summary_settings_before_the_first_turn() {
    let _guard = guard_rate_limit_settings().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config.toml");
    for field in [
        "summary_llm_max_tokens",
        "summary_preserve_tail",
        "auto_compact_ratio",
    ] {
        std::fs::write(&path, format!("{}[compact]\n{field} = 0", cases::VALID)).unwrap();
        let error = crate::acp::user_model_from_path(&path)
            .await
            .err()
            .expect(field);
        assert!(error.contains("[compact]"), "{field}: {error}");
    }
}

#[test]
fn explicit_missing_config_fails_but_missing_platform_default_is_empty() {
    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("missing.toml");

    let explicit = xiaoo_shared::config::ResolvedConfigPath {
        path: missing.clone(),
        source: xiaoo_shared::config::ConfigPathSource::Explicit,
    };
    let error = FileConfig::try_load_resolved(&explicit, false)
        .expect_err("explicit missing config must fail");
    assert!(
        error.contains("config file not found"),
        "unexpected error: {error}"
    );
    assert!(FileConfig::ensure_resolved_present(&explicit)
        .unwrap_err()
        .contains("config file not found"));

    let from_env = xiaoo_shared::config::ResolvedConfigPath {
        path: missing,
        source: xiaoo_shared::config::ConfigPathSource::Environment,
    };
    assert!(FileConfig::try_load_resolved(&from_env, false).is_err());
    assert!(FileConfig::ensure_resolved_present(&from_env).is_err());

    let default = xiaoo_shared::config::ResolvedConfigPath {
        path: temp.path().join("default.toml"),
        source: xiaoo_shared::config::ConfigPathSource::Default,
    };
    let config = FileConfig::try_load_resolved(&default, false).expect("missing default is empty");
    assert!(config.llm.is_none());
    assert!(FileConfig::ensure_resolved_present(&default).is_ok());

    let existing = temp.path().join("existing.toml");
    std::fs::write(
        &existing,
        "[llm]\nprovider = \"openai\"\nmodel = \"gpt-4o\"\n",
    )
    .unwrap();
    let explicit_existing = xiaoo_shared::config::ResolvedConfigPath {
        path: existing,
        source: xiaoo_shared::config::ConfigPathSource::Explicit,
    };
    assert!(FileConfig::ensure_resolved_present(&explicit_existing).is_ok());
}
