use super::*;
use crate::config::Config;
use tempfile::tempdir;

/// Load → apply_active_selection → save_selection_to_locked; asserts the
/// returned text equals the bytes on disk.
fn switch(
    original: &str,
    provider: &str,
    model: &str,
    api_key_env: Option<&str>,
    api_base: &str,
) -> String {
    let temp = tempdir().expect("tempdir");
    let path = temp.path().join("config.toml");
    std::fs::write(&path, original).expect("write config");

    let mut config = Config::load_from(&path).expect("load config");
    let before = config.llm.clone();
    config
        .llm
        .apply_active_selection(provider, model, api_key_env.map(str::to_string), api_base);
    let new_text = config
        .save_selection_to_locked(&path, original, &before)
        .expect("save selection");
    let on_disk = std::fs::read_to_string(&path).expect("read saved config");
    assert_eq!(new_text, on_disk, "returned text must equal the file bytes");
    new_text
}

/// Switch to a dormant entry: its block — comments, request-header
/// sub-table, and raw (untrimmed) spelling included — moves to the front;
/// every other byte stays identical.
#[test]
fn array_form_promotion_moves_block_comments_and_subtables() {
    let original = r#"# top comment: model providers

[llm]
max_tokens = 16384 # inline comment survives

[[llm.models]]
provider = "zai"
model = "glm-5"

# dormant deepseek entry
[[llm.models]]
provider = "deepseek"
model = "deepseek-chat"
api_base = " https://api.deepseek.com "

[llm.models.request_header]
X-Gateway-Auth = "alpha"

[mcp]
enabled = true
"#;
    let new_text = switch(
        original,
        "deepseek",
        "deepseek-chat",
        Some("DEEPSEEK_API_KEY"),
        "https://api.deepseek.com",
    );
    let expected = r#"# top comment: model providers

[llm]
max_tokens = 16384 # inline comment survives

# dormant deepseek entry
[[llm.models]]
provider = "deepseek"
model = "deepseek-chat"
api_base = " https://api.deepseek.com "

[llm.models.request_header]
X-Gateway-Auth = "alpha"

[[llm.models]]
provider = "zai"
model = "glm-5"

[mcp]
enabled = true
"#;
    assert_eq!(new_text, expected);
}

/// A brand-new selection: a fresh entry block is prepended; the rest
/// stays byte-identical.
#[test]
fn array_form_insert_prepends_new_entry() {
    let new_text = switch(
        r#"# top comment: model providers

[llm]
max_tokens = 16384 # inline comment survives

[[llm.models]]
provider = "zai"
model = "glm-5"

# dormant deepseek entry
[[llm.models]]
provider = "deepseek"
model = "deepseek-chat"

[mcp]
enabled = true
"#,
        "openai",
        "gpt-4o",
        Some("OPENAI_API_KEY"),
        "https://api.openai.com/v1",
    );
    let expected = r#"# top comment: model providers

[llm]
max_tokens = 16384 # inline comment survives

[[llm.models]]
provider = "openai"
model = "gpt-4o"
api_base = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"

[[llm.models]]
provider = "zai"
model = "glm-5"

# dormant deepseek entry
[[llm.models]]
provider = "deepseek"
model = "deepseek-chat"

[mcp]
enabled = true
"#;
    assert_eq!(new_text, expected);
}

/// Flat form under the daemon profiles guard: only the connection values
/// change; re-selecting the same connection writes nothing.
#[test]
fn flat_form_updates_values_in_place() {
    let original = r#"# daemon-managed file

[llm]
provider = "openai"
model = "gpt-4o"
api_key_env = "OPENAI_API_KEY"
active_profile = "qwen"
context_window = 131072

[llm.profiles.qwen]
enabled = true
provider = "openai-compatible"
model = "qwen3.7-plus"
"#;
    let new_text = switch(
        original,
        "deepseek",
        "deepseek-chat",
        Some("DEEPSEEK_API_KEY"),
        "https://api.deepseek.com/v1",
    );
    let expected = r#"# daemon-managed file

[llm]
provider = "deepseek"
model = "deepseek-chat"
api_key_env = "DEEPSEEK_API_KEY"
active_profile = "qwen"
context_window = 131072
api_base = "https://api.deepseek.com/v1"

[llm.profiles.qwen]
enabled = true
provider = "openai-compatible"
model = "qwen3.7-plus"
"#;
    assert_eq!(new_text, expected);
    let twice = switch(
        &new_text,
        "deepseek",
        "deepseek-chat",
        Some("DEEPSEEK_API_KEY"),
        "https://api.deepseek.com/v1",
    );
    assert_eq!(twice, new_text);
}

/// First `/connect` on a flat file: the flat connection keys move into
/// `[[llm.models]]` (the old flat connection becomes entry 1).
#[test]
fn flat_form_migrates_connection_keys_into_models_array() {
    let new_text = switch(
        r#"# my config
[llm]
provider = "openai-compatible"
model = "qwen3.7-plus"
api_key_env = "QWEN_API_KEY"
api_base = "https://example.com/compatible-mode/v1"
max_tokens = 8192

[mcp]
enabled = true
"#,
        "deepseek",
        "deepseek-chat",
        Some("DEEPSEEK_API_KEY"),
        "https://api.deepseek.com/v1",
    );
    let expected = r#"# my config
[llm]
max_tokens = 8192

[[llm.models]]
provider = "deepseek"
model = "deepseek-chat"
api_base = "https://api.deepseek.com/v1"
api_key_env = "DEEPSEEK_API_KEY"

[[llm.models]]
provider = "openai-compatible"
model = "qwen3.7-plus"
api_base = "https://example.com/compatible-mode/v1"
api_key_env = "QWEN_API_KEY"

[mcp]
enabled = true
"#;
    assert_eq!(new_text, expected);
}

/// An empty original: a minimal `[llm]` section with the selection as
/// its only entry.
#[test]
fn empty_original_creates_llm_section() {
    let new_text = switch("", "openai", "gpt-4o", None, "");
    let expected = r#"[llm]

[[llm.models]]
provider = "openai"
model = "gpt-4o"
"#;
    assert_eq!(new_text, expected);
}

/// The inline `models = [{…}]` spelling is rebuilt as block form.
#[test]
fn inline_models_array_is_rebuilt_as_blocks() {
    let new_text = switch(
        r#"[llm]
max_tokens = 16384
models = [
  { provider = "zai", model = "glm-5" },
]
"#,
        "deepseek",
        "deepseek-chat",
        None,
        "",
    );
    let expected = r#"[llm]
max_tokens = 16384

[[llm.models]]
provider = "deepseek"
model = "deepseek-chat"

[[llm.models]]
provider = "zai"
model = "glm-5"
"#;
    assert_eq!(new_text, expected);
}

/// The untouched-sections guard rejects a foreign edit.
#[test]
fn untouched_sections_guard_rejects_foreign_changes() {
    let error = super::verify_untouched_sections(
        "[llm]\nprovider = \"openai\"\nmodel = \"gpt-4o\"\n\n[mcp]\nenabled = true\n",
        "[llm]\nprovider = \"openai\"\nmodel = \"gpt-4o\"\n\n[mcp]\nenabled = false\n",
    )
    .expect_err("a changed [mcp] section must be rejected");
    assert!(
        error.to_string().contains("mcp"),
        "unexpected error: {error:#}"
    );
}

/// `apply_selection` errors when `llm.models` is neither an array of
/// tables nor an array; the caller falls back to a runtime-only switch.
#[test]
fn apply_selection_rejects_broken_models_shape() {
    let before = LlmConfig {
        models: vec![LlmModelEntry {
            provider: "zai".to_string(),
            model: "glm-5".to_string(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let error = super::apply_selection("[llm]\nmodels = 7\n", &before, &before.clone())
        .expect_err("a scalar llm.models must be rejected");
    assert!(
        error
            .to_string()
            .contains("neither [[llm.models]] nor an array"),
        "unexpected error: {error:#}"
    );
}
