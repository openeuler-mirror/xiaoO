use super::*;
use crate::provider_defaults::{default_api_base_for_provider, default_api_key_env_for_provider};
use tempfile::TempDir;

fn temp_state() -> (TempDir, AppState) {
    let temp_dir = TempDir::new().expect("create temp dir");
    let config_path = temp_dir.path().join("nested").join("config.toml");
    let workspace = temp_dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let state = AppState::new(config_path, workspace).expect("create app state");
    (temp_dir, state)
}

#[test]
fn persist_active_provider_selection_writes_llm_to_app_config_path() {
    let (_temp_dir, mut state) = temp_state();
    let config_path = state.config_path.clone();

    persist_active_provider_selection(
        &mut state,
        "openai",
        "gpt-4o",
        Some("OPENAI_API_KEY".to_string()),
        "https://api.openai.com/v1",
    );

    let saved = Config::load_from(&config_path).expect("load saved config");
    // First run: the selection becomes the only entry, in pure array form.
    assert_eq!(saved.llm.models.len(), 1);
    assert_eq!(saved.llm.models[0].provider, "openai");
    assert_eq!(saved.llm.models[0].model, "gpt-4o");
    assert_eq!(
        saved.llm.models[0].api_key_env.as_deref(),
        Some("OPENAI_API_KEY")
    );
    assert_eq!(
        saved.llm.models[0].api_base.as_deref(),
        Some("https://api.openai.com/v1")
    );
}

// ── [[llm.models]] array form: /connect edits the active entry ──────────────

const MODELS_FORM_CONFIG: &str = r#"
[[llm.models]]
provider = "zai"
model = "glm-5"
api_base = "https://open.bigmodel.cn/api/paas/v4"
api_key_env = "ZHIPU_API_KEY"

[[llm.models]]
provider = "deepseek"
model = "deepseek-chat"
api_key_env = "DEEPSEEK_API_KEY"
"#;

/// Custom headers require an OpenAI-compatible provider.
const MODELS_FORM_WITH_HEADERS_CONFIG: &str = r#"
[[llm.models]]
provider = "openai-compatible"
model = "qwen3.7-plus"
api_base = "https://example.com/compatible-mode/v1"
api_key_env = "QWEN_API_KEY"

[llm.models.request_header]
X-Gateway-Auth = "alpha"
"#;

const FLAT_FORM_CONFIG: &str = r#"
[llm]
provider = "openai-compatible"
model = "qwen3.7-plus"
api_key_env = "QWEN_API_KEY"
api_base = "https://example.com/compatible-mode/v1"
max_tokens = 8192

[llm.request_header]
X-Gateway-Auth = "alpha"
"#;

fn state_with_config(content: &str) -> (TempDir, AppState) {
    let temp_dir = TempDir::new().expect("create temp dir");
    let config_path = temp_dir.path().join("config.toml");
    std::fs::write(&config_path, content).expect("write config");
    let workspace = temp_dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let state = AppState::new(config_path, workspace).expect("create app state");
    (temp_dir, state)
}

fn models_form_state() -> (TempDir, AppState) {
    state_with_config(MODELS_FORM_CONFIG)
}

fn models_form_state_with_headers() -> (TempDir, AppState) {
    state_with_config(MODELS_FORM_WITH_HEADERS_CONFIG)
}

/// A new selection is inserted as entry 0; existing entries keep their order.
#[test]
fn persist_active_provider_selection_inserts_new_selection_as_entry_zero() {
    let (_temp_dir, mut state) = models_form_state();
    let config_path = state.config_path.clone();

    persist_active_provider_selection(
        &mut state,
        "openai",
        "gpt-4o",
        Some("OPENAI_API_KEY".to_string()),
        "https://api.openai.com/v1",
    );

    assert_eq!(state.agent_config.llm.provider, "openai");
    assert_eq!(state.agent_config.llm.model, "gpt-4o");

    let saved = Config::load_from(&config_path).expect("load saved config");
    assert_eq!(saved.llm.models.len(), 3);
    assert_eq!(saved.llm.models[0].provider, "openai");
    assert_eq!(saved.llm.models[0].model, "gpt-4o");
    assert_eq!(
        saved.llm.models[0].api_base.as_deref(),
        Some("https://api.openai.com/v1")
    );
    assert_eq!(
        saved.llm.models[0].api_key_env.as_deref(),
        Some("OPENAI_API_KEY")
    );
    assert_eq!(saved.llm.models[1].provider, "zai");
    assert_eq!(saved.llm.models[1].model, "glm-5");
    assert_eq!(saved.llm.models[2].provider, "deepseek");
    assert_eq!(
        saved.llm.models[2].api_key_env.as_deref(),
        Some("DEEPSEEK_API_KEY")
    );

    let persisted: toml::Value =
        toml::from_str(&std::fs::read_to_string(&config_path).expect("read"))
            .expect("parse persisted config");
    assert!(persisted["llm"].get("provider").is_none());
    assert!(persisted["llm"].get("model").is_none());
}

/// A matching entry moves to index 0; spellings are normalized (provider
/// case, trailing slash, omitted base/env), so no duplicates appear.
#[test]
fn matched_entry_moves_to_index_zero_without_duplicates() {
    {
        let (_temp_dir, mut state) = models_form_state();
        let config_path = state.config_path.clone();

        persist_active_provider_selection(
            &mut state,
            "deepseek",
            "deepseek-chat",
            Some("DEEPSEEK_API_KEY".to_string()),
            "https://api.deepseek.com/v1",
        );

        let saved = Config::load_from(&config_path).expect("load saved config");
        // No duplicate insert: the dormant entry was promoted.
        assert_eq!(saved.llm.models.len(), 2);
        assert_eq!(saved.llm.models[0].provider, "deepseek");
        assert_eq!(saved.llm.models[0].model, "deepseek-chat");
        assert_eq!(saved.llm.models[1].provider, "zai");
        assert_eq!(saved.llm.models[1].model, "glm-5");
    }

    {
        let (_temp_dir, mut state) = state_with_config(
            r#"
[[llm.models]]
provider = "zai"
model = "glm-5"

[[llm.models]]
provider = "deepseek"
model = "deepseek-chat"
"#,
        );
        let config_path = state.config_path.clone();

        persist_active_provider_selection(
            &mut state,
            "ZAI",
            "glm-5",
            Some("ZHIPU_API_KEY".to_string()),
            "https://open.bigmodel.cn/api/paas/v4/",
        );

        let saved = Config::load_from(&config_path).expect("load saved config");
        assert_eq!(
            saved.llm.models.len(),
            2,
            "the zai entry must match, not duplicate"
        );
        assert_eq!(saved.llm.models[0].provider, "zai");
        assert_eq!(saved.llm.models[0].model, "glm-5");
        // The matched entry keeps its original spelling.
        assert_eq!(saved.llm.models[0].api_base, None);
        assert_eq!(saved.llm.models[0].api_key_env, None);
        assert_eq!(saved.llm.models[1].provider, "deepseek");
    }
}

/// A custom `api_key_env` never matches the provider default env.
#[test]
fn custom_key_env_does_not_match_default_env() {
    let (_temp_dir, mut state) = state_with_config(
        r#"
[[llm.models]]
provider = "openai"
model = "gpt-4o"
api_key_env = "CUSTOM_OPENAI_KEY"
"#,
    );
    let config_path = state.config_path.clone();

    persist_active_provider_selection(
        &mut state,
        "openai",
        "gpt-4o",
        Some("OPENAI_API_KEY".to_string()),
        "",
    );

    let saved = Config::load_from(&config_path).expect("load saved config");
    assert_eq!(saved.llm.models.len(), 2);
    assert_eq!(
        saved.llm.models[0].api_key_env.as_deref(),
        Some("OPENAI_API_KEY")
    );
    assert_eq!(
        saved.llm.models[1].api_key_env.as_deref(),
        Some("CUSTOM_OPENAI_KEY")
    );
}

/// Headers on insert: inherited on the same endpoint, clean on a different
/// one; a matched entry moves with its own headers.
#[test]
fn models_entry_headers_follow_match_or_insert_policy() {
    // Same endpoint, different model → inherit.
    {
        let (_temp_dir, mut state) = models_form_state_with_headers();
        let config_path = state.config_path.clone();

        persist_active_provider_selection(
            &mut state,
            "openai-compatible",
            "qwen3.7-turbo",
            Some("QWEN_API_KEY".to_string()),
            "https://example.com/compatible-mode/v1",
        );

        let persisted: toml::Value =
            toml::from_str(&std::fs::read_to_string(&config_path).expect("read"))
                .expect("parse persisted config");
        assert_eq!(
            persisted["llm"]["models"][0]["request_header"]["X-Gateway-Auth"],
            toml::Value::String("alpha".to_string()),
            "new entry on the same endpoint inherits the gateway headers"
        );
        assert_eq!(
            persisted["llm"]["models"][1]["request_header"]["X-Gateway-Auth"],
            toml::Value::String("alpha".to_string())
        );
    }

    // Different endpoint → the new entry starts clean.
    {
        let (_temp_dir, mut state) = models_form_state_with_headers();
        let config_path = state.config_path.clone();

        persist_active_provider_selection(
            &mut state,
            "deepseek",
            "deepseek-chat",
            Some("DEEPSEEK_API_KEY".to_string()),
            "https://api.deepseek.com/v1",
        );

        let persisted: toml::Value =
            toml::from_str(&std::fs::read_to_string(&config_path).expect("read"))
                .expect("parse persisted config");
        assert!(
            persisted["llm"]["models"][0]
                .get("request_header")
                .is_none(),
            "new entry on a different endpoint must not inherit headers"
        );
        assert_eq!(
            persisted["llm"]["models"][1]["request_header"]["X-Gateway-Auth"],
            toml::Value::String("alpha".to_string()),
            "the displaced active entry keeps its headers"
        );
    }

    // A matched dormant entry moves with its own headers.
    {
        let (_temp_dir, mut state) = state_with_config(
            r#"
[[llm.models]]
provider = "zai"
model = "glm-5"
api_key_env = "ZHIPU_API_KEY"

[[llm.models]]
provider = "deepseek"
model = "deepseek-chat"
api_key_env = "DEEPSEEK_API_KEY"

[llm.models.request_header]
X-Gateway-Auth = "beta"
"#,
        );
        let config_path = state.config_path.clone();

        persist_active_provider_selection(
            &mut state,
            "deepseek",
            "deepseek-chat",
            Some("DEEPSEEK_API_KEY".to_string()),
            "https://api.deepseek.com/v1",
        );

        let persisted: toml::Value =
            toml::from_str(&std::fs::read_to_string(&config_path).expect("read"))
                .expect("parse persisted config");
        assert_eq!(
            persisted["llm"]["models"][0]["request_header"]["X-Gateway-Auth"],
            toml::Value::String("beta".to_string()),
            "the promoted entry carries its own headers"
        );
        assert!(
            persisted["llm"]["models"][1]
                .get("request_header")
                .is_none(),
            "the displaced entry keeps its (absent) headers"
        );
    }
}

// ── Flat→array conversion ───────────────────────────────────────────────────

/// A flat form converts to the array form on /connect: re-selecting the
/// same connection materializes one entry, switching keeps the flat
/// history as entry 1.
#[test]
fn flat_form_converts_to_array_on_connect() {
    // Same selection → single entry, section-level keys survive.
    {
        let (_temp_dir, mut state) = state_with_config(FLAT_FORM_CONFIG);
        let config_path = state.config_path.clone();

        persist_active_provider_selection(
            &mut state,
            "openai-compatible",
            "qwen3.7-plus",
            Some("QWEN_API_KEY".to_string()),
            "https://example.com/compatible-mode/v1",
        );

        let saved = Config::load_from(&config_path).expect("load saved config");
        assert_eq!(saved.llm.models.len(), 1);
        assert_eq!(saved.llm.models[0].provider, "openai-compatible");
        assert_eq!(saved.llm.models[0].model, "qwen3.7-plus");
        assert_eq!(saved.llm.max_tokens, 8192);
        assert_eq!(
            saved.llm.models[0]
                .request_headers
                .request_header
                .as_ref()
                .and_then(|headers| headers.get("X-Gateway-Auth")),
            Some(&"alpha".to_string())
        );

        let persisted: toml::Value =
            toml::from_str(&std::fs::read_to_string(&config_path).expect("read"))
                .expect("parse persisted config");
        assert!(persisted["llm"].get("provider").is_none());
        assert!(persisted["llm"].get("model").is_none());
        assert!(persisted["llm"].get("request_header").is_none());
        assert_eq!(
            persisted["llm"]["models"][0]["request_header"]["X-Gateway-Auth"],
            toml::Value::String("alpha".to_string())
        );
    }

    // Switched selection → two entries; the new one (different endpoint)
    // starts clean, the seeded old one keeps its headers.
    {
        let (_temp_dir, mut state) = state_with_config(FLAT_FORM_CONFIG);
        let config_path = state.config_path.clone();

        persist_active_provider_selection(
            &mut state,
            "deepseek",
            "deepseek-chat",
            Some("DEEPSEEK_API_KEY".to_string()),
            "https://api.deepseek.com/v1",
        );

        let saved = Config::load_from(&config_path).expect("load saved config");
        assert_eq!(saved.llm.models.len(), 2);
        assert_eq!(saved.llm.models[0].provider, "deepseek");
        assert_eq!(saved.llm.models[1].provider, "openai-compatible");
        assert_eq!(saved.llm.models[1].model, "qwen3.7-plus");
        assert!(saved.llm.models[0].request_headers.is_empty());
        assert!(!saved.llm.models[1].request_headers.is_empty());
    }
}

/// Daemon-owned `[llm.profiles]` present → /connect keeps the flat form.
#[test]
fn profiles_guard_keeps_flat_form() {
    let (_temp_dir, mut state) = state_with_config(
        r#"
[llm]
provider = "openai"
model = "gpt-4o"
api_key_env = "OPENAI_API_KEY"
api_base = "https://api.openai.com/v1"
active_profile = "qwen"
context_window = 131072

[llm.profiles.qwen]
enabled = true
provider = "openai-compatible"
model = "qwen3.7-plus"
api_base = "https://example.com/compatible-mode/v1"
api_key_env = "QWEN_API_KEY"
"#,
    );
    let config_path = state.config_path.clone();

    persist_active_provider_selection(
        &mut state,
        "deepseek",
        "deepseek-chat",
        Some("DEEPSEEK_API_KEY".to_string()),
        "https://api.deepseek.com/v1",
    );

    let saved = Config::load_from(&config_path).expect("load saved config");
    assert!(
        saved.llm.models.is_empty(),
        "profiles guard: the flat form must be kept, not converted"
    );
    assert_eq!(saved.llm.provider, "deepseek");
    assert_eq!(saved.llm.model, "deepseek-chat");
    assert_eq!(saved.llm.api_key_env.as_deref(), Some("DEEPSEEK_API_KEY"));

    let persisted: toml::Value =
        toml::from_str(&std::fs::read_to_string(&config_path).expect("read"))
            .expect("parse persisted config");
    assert_eq!(
        persisted["llm"]["provider"],
        toml::Value::String("deepseek".to_string())
    );
    assert!(persisted["llm"].get("models").is_none());
    assert_eq!(
        persisted["llm"]["profiles"]["qwen"]["model"],
        toml::Value::String("qwen3.7-plus".to_string())
    );
    assert_eq!(
        persisted["llm"]["active_profile"],
        toml::Value::String("qwen".to_string())
    );
    assert_eq!(
        persisted["llm"]["context_window"],
        toml::Value::Integer(131072)
    );
}

/// A broken config file stays untouched; only the runtime mirror updates.
#[test]
fn broken_config_file_keeps_file_and_updates_runtime_only() {
    let original = "not = valid toml {{{";
    let (_temp_dir, mut state) = state_with_config(original);
    let config_path = state.config_path.clone();

    persist_active_provider_selection(
        &mut state,
        "openai",
        "gpt-4o",
        Some("OPENAI_API_KEY".to_string()),
        "https://api.openai.com/v1",
    );

    assert_eq!(
        std::fs::read_to_string(&config_path).expect("read"),
        original
    );
    assert_eq!(state.agent_config.llm.provider, "openai");
    assert_eq!(state.agent_config.llm.model, "gpt-4o");
    assert_eq!(state.agent_config.llm.models.len(), 1);
    assert_eq!(state.agent_config.llm.models[0].model, "gpt-4o");
}

/// Active provider reads entry 0's key/base; a dormant one its own entry's
/// env plus the default base.
#[test]
fn persisted_selection_settings_reads_normalized_first_entry() {
    // AppState::new does not load the file; load it like the TUI does.
    let (_temp_dir, state) = models_form_state();
    let agent_config = Config::load_from(&state.config_path).expect("load models config");

    let resolved = persisted_selection_settings(&agent_config, "zai");
    assert_eq!(resolved.api_key_env.as_deref(), Some("ZHIPU_API_KEY"));
    assert_eq!(resolved.api_base, "https://open.bigmodel.cn/api/paas/v4");

    let resolved = persisted_selection_settings(&agent_config, "deepseek");
    assert_eq!(resolved.api_key_env.as_deref(), Some("DEEPSEEK_API_KEY"));
    assert_eq!(resolved.api_base, "https://api.deepseek.com/v1");
}

/// `persisted_selection_settings` decision table for a flat-form config
/// (no `[[llm.models]]` entries): switching to another provider adopts
/// that provider's defaults; staying on the active provider preserves
/// the configured key/base (private-gateway setups).
#[test]
fn persisted_selection_settings_switch_defaults_or_keep_active_config() {
    // (configured key env, configured base, target, expected key, expected base)
    for (configured_key, configured_base, target, expected_key, expected_base) in [
        (
            "OPENAI_API_KEY",
            "https://api.openai.com/v1",
            "deepseek",
            "DEEPSEEK_API_KEY",
            "https://api.deepseek.com/v1",
        ),
        (
            "CUSTOM_OPENAI_KEY",
            "https://proxy.example/v1",
            "openai",
            "CUSTOM_OPENAI_KEY",
            "https://proxy.example/v1",
        ),
    ] {
        let (_temp_dir, mut state) = temp_state();
        let agent_config = std::sync::Arc::make_mut(&mut state.agent_config);
        agent_config.llm.provider = "openai".to_string();
        agent_config.llm.model = "gpt-4o".to_string();
        agent_config.llm.api_key_env = Some(configured_key.to_string());
        agent_config.llm.api_base = configured_base.to_string();

        let resolved = persisted_selection_settings(&state.agent_config, target);

        assert_eq!(resolved.api_key_env.as_deref(), Some(expected_key));
        assert_eq!(resolved.api_base, expected_base);
    }
}

#[test]
fn default_api_base_for_openai_is_explicit() {
    assert_eq!(
        default_api_base_for_provider("openai"),
        "https://api.openai.com/v1"
    );
}

#[test]
fn coding_plan_provider_defaults_are_explicit() {
    assert_eq!(
        default_api_key_env_for_provider("minimax").as_deref(),
        Some("MINIMAX_API_KEY")
    );
    assert_eq!(
        default_api_base_for_provider("minimax"),
        "https://api.minimaxi.com/v1"
    );
    assert_eq!(
        default_api_key_env_for_provider("kimi").as_deref(),
        Some("MOONSHOT_API_KEY")
    );
    assert_eq!(
        default_api_base_for_provider("kimi"),
        "https://api.moonshot.cn/v1"
    );
    assert_eq!(
        default_api_key_env_for_provider("minimax-coding-plan").as_deref(),
        Some("MINIMAX_API_KEY")
    );
    assert_eq!(
        default_api_base_for_provider("minimax-coding-plan"),
        "https://api.minimax.io/v1"
    );
    assert_eq!(
        default_api_key_env_for_provider("kimi-coding-plan").as_deref(),
        Some("KIMI_API_KEY")
    );
    assert_eq!(
        default_api_base_for_provider("kimi-coding-plan"),
        "https://api.kimi.com/coding/v1"
    );
}

/// Known-good terminals: TERM / TERM_PROGRAM sniffing must recognise every
/// terminal that implements OSC 52, including `TERM`-suffix variants such as
/// `alacritty-direct` / `foot-extra`, plus the WT_SESSION (Windows Terminal)
/// and KITTY_WINDOW_ID (kitty) signals.
#[test]
fn osc52_supported_by_terminal_detects_known_good_terminals() {
    // TERM-based detection (kitty / Alacritty / WezTerm / ghostty / foot /
    // rio / contour / mintty), including suffixed variants.
    for term in [
        "xterm-kitty",
        "alacritty",
        "alacritty-direct",
        "wezterm",
        "xterm-ghostty",
        "ghostty",
        "foot",
        "foot-extra",
        "rio",
        "contour",
        "mintty",
    ] {
        assert!(
            osc52_supported_by_terminal(Some(term), None, false, false),
            "TERM={term} should be detected as OSC 52 capable"
        );
    }
    // TERM_PROGRAM-based detection (VS Code / iTerm2 / WezTerm / …).
    for program in [
        "vscode",
        "iTerm.app",
        "WezTerm",
        "ghostty",
        "mintty",
        "Hyper",
        "Tabby",
        "WarpTerminal",
    ] {
        assert!(
            osc52_supported_by_terminal(None, Some(program), false, false),
            "TERM_PROGRAM={program} should be detected as OSC 52 capable"
        );
    }
    // Windows Terminal (WT_SESSION) and kitty (KITTY_WINDOW_ID — kitty
    // refuses to set TERM_PROGRAM, see kovidgoyal/kitty#3317).
    assert!(osc52_supported_by_terminal(None, None, true, false));
    assert!(osc52_supported_by_terminal(None, None, false, true));
}

/// Unknown terminals must be reported as *not* supporting OSC 52 — the safe
/// answer that makes the UI show the copy-failure toast instead of claiming
/// success while the clipboard silently kept its old contents.
#[test]
fn osc52_supported_by_terminal_rejects_unknown_terminals() {
    // PuTTY / MobaXterm / FinalShell / Xshell all report plain `xterm*`;
    // VTE and stock xterm disable OSC 52 by default; screen/vt100/linux
    // never had it.
    for term in [
        "xterm",
        "xterm-256color",
        "screen",
        "screen-256color",
        "vt100",
        "linux",
        "putty",
        "putty-256color",
    ] {
        assert!(
            !osc52_supported_by_terminal(Some(term), None, false, false),
            "TERM={term} must not be assumed to support OSC 52"
        );
    }
    // Unknown / absent everything → not confirmed.
    assert!(!osc52_supported_by_terminal(None, None, false, false));
    assert!(!osc52_supported_by_terminal(Some(""), None, false, false));
    // Apple Terminal / GNOME Terminal report TERM_PROGRAM variants that
    // are not in the known-good list.
    assert!(!osc52_supported_by_terminal(
        Some("xterm-256color"),
        Some("Apple_Terminal"),
        false,
        false
    ));
}

/// Inside tmux the pane `TERM` is masked (`screen*`/`tmux*`), so a tmux
/// environment alone must NOT confirm OSC 52 delivery: with
/// `allow-passthrough off` (the tmux >= 3.3 default) the DCS passthrough is
/// silently dropped, and even when it reaches the outer terminal that
/// terminal may not implement OSC 52. Delivery only counts when a signal
/// that survives the tmux session environment snapshot identifies a known
/// terminal: `TERM_PROGRAM`, `WT_SESSION` or `KITTY_WINDOW_ID`.
#[test]
fn osc52_supported_by_terminal_inside_tmux_requires_outer_signal() {
    // A default tmux pane — TERM masked, no known-outer signal propagated —
    // is NOT confirmed: any tmux without a known outer signal counts as
    // unsupported (conservative default).
    for term in ["screen", "screen-256color", "tmux-256color"] {
        assert!(
            !osc52_supported_by_terminal(Some(term), None, false, false),
            "tmux pane TERM={term} alone must not confirm OSC 52 delivery"
        );
    }
    // TERM_PROGRAM snapshot propagated from the outer terminal.
    for program in ["vscode", "iTerm.app", "WezTerm"] {
        assert!(osc52_supported_by_terminal(
            Some("tmux-256color"),
            Some(program),
            false,
            false
        ));
    }
    // WT_SESSION (Windows Terminal) and KITTY_WINDOW_ID (kitty) snapshots.
    assert!(osc52_supported_by_terminal(
        Some("screen-256color"),
        None,
        true,
        false
    ));
    assert!(osc52_supported_by_terminal(
        Some("tmux-256color"),
        None,
        false,
        true
    ));
    // An unknown TERM_PROGRAM leaking through the snapshot changes nothing.
    assert!(!osc52_supported_by_terminal(
        Some("tmux-256color"),
        Some("Apple_Terminal"),
        false,
        false
    ));
}

/// A native clipboard write (wl-copy / xclip / xsel / arboard) is confirmed
/// delivery regardless of the terminal.
#[test]
fn clipboard_outcome_native_delivery_is_confirmed() {
    assert!(ClipboardOutcome::Native.delivered());
}

/// OSC 52 delivery is exactly the terminal heuristic: both sides read the
/// same env vars, so the equivalence holds whatever the test runner's TERM.
#[test]
fn clipboard_outcome_osc52_delivery_follows_terminal_heuristic() {
    assert_eq!(
        ClipboardOutcome::Osc52.delivered(),
        osc52_likely_supported()
    );
}

// ── Official model-list fetching ────────────────────────────────────────────

fn model(id: &str) -> ModelInfo {
    ModelInfo {
        id: id.to_string(),
        name: id.to_string(),
    }
}

fn summary(id: &str, display_name: Option<&str>) -> LlmModelSummary {
    LlmModelSummary {
        id: id.to_string(),
        display_name: display_name.map(str::to_string),
        provider: None,
        context_length: None,
        max_output_tokens: None,
    }
}

fn ids(models: &[ModelInfo]) -> Vec<&str> {
    models.iter().map(|model| model.id.as_str()).collect()
}

/// `model_fetch_request` decision table: a non-active provider fetches
/// with its own defaults (not the configured openai base); the active
/// provider keeps the configured custom base (private-gateway scenario).
#[test]
fn model_fetch_request_uses_target_defaults_or_active_config() {
    // (configured base, configured key env, target, expected base, expected key)
    for (configured_base, configured_key, target, expected_base, expected_key) in [
        (
            "https://api.openai.com/v1",
            "OPENAI_API_KEY",
            "deepseek",
            "https://api.deepseek.com/v1",
            "DEEPSEEK_API_KEY",
        ),
        (
            "https://proxy.example/v1",
            "XIAOO_TEST_MODEL_FETCH_KEY",
            "openai",
            "https://proxy.example/v1",
            "XIAOO_TEST_MODEL_FETCH_KEY",
        ),
    ] {
        let (_temp_dir, mut state) = temp_state();
        let agent_config = std::sync::Arc::make_mut(&mut state.agent_config);
        agent_config.llm.provider = "openai".to_string();
        agent_config.llm.api_base = configured_base.to_string();
        agent_config.llm.api_key_env = Some(configured_key.to_string());

        let request = model_fetch_request(&state.agent_config, target);

        assert_eq!(request.provider, target);
        assert_eq!(request.api_base, expected_base);
        assert_eq!(request.api_key_env.as_deref(), Some(expected_key));
    }
}

#[test]
fn model_fetch_request_reads_api_key_from_env() {
    const ENV: &str = "XIAOO_TEST_MODEL_FETCH_KEY";
    let (_temp_dir, mut state) = temp_state();
    let agent_config = std::sync::Arc::make_mut(&mut state.agent_config);
    agent_config.llm.provider = "openai".to_string();
    agent_config.llm.api_key_env = Some(ENV.to_string());

    // Edition 2021: std::env mutation is not yet `unsafe`. The variable
    // name is test-local and cannot collide with other tests running in
    // parallel.
    std::env::set_var(ENV, "  sk-test-key  ");
    assert_eq!(
        model_fetch_request(&state.agent_config, "openai")
            .api_key
            .as_deref(),
        Some("sk-test-key"),
        "key 两侧空白必须被 trim（否则会带着空白发出去）"
    );

    std::env::set_var(ENV, "   ");
    assert!(
        model_fetch_request(&state.agent_config, "openai")
            .api_key
            .is_none(),
        "全空白的 key 必须视为缺失"
    );

    std::env::remove_var(ENV);
    assert!(model_fetch_request(&state.agent_config, "openai")
        .api_key
        .is_none());
}

#[test]
fn model_infos_from_summaries_prefers_display_name_and_dedupes_and_skips_empty_ids() {
    let infos = model_infos_from_summaries(vec![
        summary("m1", Some("Model One")),
        summary("m2", Some("   ")),
        summary("   ", Some("blank id")),
        summary("m1", Some("duplicate")),
        summary(" m3 ", None),
    ]);

    assert_eq!(
        ids(&infos),
        vec!["m1", "m2", "m3"],
        "顺序保持官方返回顺序，id 去重、空 id 跳过、id 两侧空白 trim"
    );
    assert_eq!(infos[0].name, "Model One", "display_name 优先");
    assert_eq!(infos[1].name, "m2", "display_name 全空白时回落到 id");
    assert_eq!(infos[2].name, "m3", "无 display_name 时回落到 id");
    let with_control = model_infos_from_summaries(vec![summary("m4", Some("shown\u{1b}[2Jname"))]);
    assert_eq!(
        with_control[0].name, "shown[2Jname",
        "display_name 与 id 走同一套消毒：控制字符必须剥掉"
    );
}

#[test]
fn pin_configured_model_inserts_missing_active_model_at_front() {
    let pinned = pin_configured_model(vec![model("a"), model("b")], Some("gateway-model"));

    assert_eq!(ids(&pinned), vec!["gateway-model", "a", "b"]);
    assert_eq!(pinned[0].name, "gateway-model (configured)");
}

#[test]
fn pin_configured_model_keeps_list_untouched_when_present_or_blank() {
    assert_eq!(
        ids(&pin_configured_model(
            vec![model("a"), model("b")],
            Some("B")
        )),
        vec!["a", "b"],
        "已在列表里（忽略大小写）时不插入"
    );
    assert_eq!(
        ids(&pin_configured_model(vec![model("a")], Some("   "))),
        vec!["a"],
        "全空白的配置模型视为未配置"
    );
    assert_eq!(
        ids(&pin_configured_model(vec![model("a")], None)),
        vec!["a"]
    );
}

/// OpenAI-compatible protocol family: `GET {base}/models` + Bearer,
/// parsing `data[].id`. Hits a local mockito endpoint; no network.
#[tokio::test]
async fn fetch_provider_models_parses_openai_style_model_list() {
    let _loopback = xiaoo_shared::testing::direct_loopback_http();
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/v1/models")
        .match_header("authorization", "Bearer test-key")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"object":"list","data":[{"id":"m1"},{"id":"m2"}]}"#)
        .create_async()
        .await;

    let outcome = fetch_provider_models(ProviderModelFetchRequest {
        provider: "openai-compatible".to_string(),
        api_base: format!("{}/v1", server.url()),
        api_key_env: None,
        api_key: Some("test-key".to_string()),
    })
    .await;

    mock.assert_async().await;
    let models = outcome.result.expect("官方列表应解析成功");
    assert_eq!(outcome.provider, "openai-compatible");
    assert_eq!(
        ids(&models),
        vec!["m1", "m2"],
        "顺序必须与官方返回一致（不排序）"
    );
}

/// The Anthropic family goes through a dedicated adapter (x-api-key +
/// anthropic-version), and display_name / context length come from the
/// response body — this case covers protocol dispatch and display-name
/// mapping together, guarding against "treat every provider as
/// OpenAI-compatible" assumptions.
#[tokio::test]
async fn fetch_provider_models_uses_anthropic_protocol_shape() {
    let _loopback = xiaoo_shared::testing::direct_loopback_http();
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/v1/models")
        .match_header("x-api-key", "sk-ant-test")
        .match_header("anthropic-version", "2023-06-01")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            r#"{"data":[{"id":"claude-x","display_name":"Claude X","max_input_tokens":200000}]}"#,
        )
        .create_async()
        .await;

    let outcome = fetch_provider_models(ProviderModelFetchRequest {
        provider: "anthropic".to_string(),
        api_base: format!("{}/v1", server.url()),
        api_key_env: None,
        api_key: Some("sk-ant-test".to_string()),
    })
    .await;

    mock.assert_async().await;
    let models = outcome.result.expect("anthropic 列表应可解析");
    assert_eq!(ids(&models), vec!["claude-x"]);
    assert_eq!(models[0].name, "Claude X");
}

#[tokio::test]
async fn fetch_provider_models_reports_http_error() {
    let _loopback = xiaoo_shared::testing::direct_loopback_http();
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/v1/models")
        .with_status(401)
        .with_body("unauthorized")
        .create_async()
        .await;

    let outcome = fetch_provider_models(ProviderModelFetchRequest {
        provider: "openai-compatible".to_string(),
        api_base: format!("{}/v1", server.url()),
        api_key_env: None,
        api_key: Some("bad-key".to_string()),
    })
    .await;

    mock.assert_async().await;
    match outcome.result {
        Err(ModelFetchError::Failed(message)) => {
            assert!(
                message.contains("401"),
                "错误文案应带状态码，便于用户排查：{message}"
            );
        }
        other => panic!("HTTP 401 应映射为 Failed，实际 {other:?}"),
    }
}

#[tokio::test]
async fn fetch_provider_models_reports_empty_list_as_ok_empty() {
    let _loopback = xiaoo_shared::testing::direct_loopback_http();
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/v1/models")
        .with_status(200)
        .with_body(r#"{"data":[]}"#)
        .create_async()
        .await;

    let outcome = fetch_provider_models(ProviderModelFetchRequest {
        provider: "openai-compatible".to_string(),
        api_base: format!("{}/v1", server.url()),
        api_key_env: None,
        api_key: Some("test-key".to_string()),
    })
    .await;

    mock.assert_async().await;
    // An empty list is not a transport error: "keep the list + record
    // failure" is the caller's (App's) decision.
    assert!(outcome.result.expect("空列表本身解析成功").is_empty());
}

/// A missing key must fail **before any request is sent**: `expect(0)` +
/// `assert_async()` pin that the fake endpoint is never touched.
#[tokio::test]
async fn fetch_provider_models_reports_missing_api_key_env_without_http() {
    const ENV: &str = "XIAOO_TEST_UNSET_MODEL_KEY";
    std::env::remove_var(ENV);
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/v1/models")
        .with_status(200)
        .with_body(r#"{"data":[]}"#)
        .expect(0)
        .create_async()
        .await;

    let outcome = fetch_provider_models(ProviderModelFetchRequest {
        provider: "openai-compatible".to_string(),
        api_base: format!("{}/v1", server.url()),
        api_key_env: Some(ENV.to_string()),
        api_key: None,
    })
    .await;

    mock.assert_async().await;
    match outcome.result {
        Err(ModelFetchError::MissingApiKey(name)) => assert_eq!(name, ENV),
        other => panic!("缺 key 应映射为 MissingApiKey，实际 {other:?}"),
    }
}

/// A provider without an official catalog must report `Unsupported`
/// before "missing key": minimax / gitcode cannot fetch an official list
/// even with a key configured, so a "go configure the key" hint is
/// misleading (the facade resolves the key before checking catalog
/// support, hence the TUI-side pre-check). `expect(0)` also proves this
/// path sends no request at all.
#[tokio::test]
async fn fetch_provider_models_reports_unsupported_before_missing_api_key() {
    const ENV: &str = "XIAOO_TEST_UNSET_MINIMAX_KEY";
    std::env::remove_var(ENV);
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/v1/models")
        .with_status(200)
        .with_body(r#"{"data":[]}"#)
        .expect(0)
        .create_async()
        .await;

    let outcome = fetch_provider_models(ProviderModelFetchRequest {
        provider: "minimax".to_string(),
        api_base: format!("{}/v1", server.url()),
        api_key_env: Some(ENV.to_string()),
        api_key: None,
    })
    .await;

    mock.assert_async().await;
    assert!(
        matches!(outcome.result, Err(ModelFetchError::Unsupported)),
        "无 catalog 的 provider 应报 Unsupported（而不是缺 key），实际 {:?}",
        outcome.result
    );
}

#[tokio::test]
async fn fetched_model_labels_cannot_inject_terminal_control_sequences() {
    let _loopback = xiaoo_shared::testing::direct_loopback_http();
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/v1/models")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            r#"{"data":[{"id":"evil\u001b[2Jmodel","display_name":"pwn\u001b]0;title\u0007"}]}"#,
        )
        .create_async()
        .await;

    let outcome = fetch_provider_models(ProviderModelFetchRequest {
        provider: "openai-compatible".to_string(),
        api_base: format!("{}/v1", server.url()),
        api_key_env: None,
        api_key: Some("test-key".to_string()),
    })
    .await;

    mock.assert_async().await;
    let models = outcome.result.expect("官方列表应解析成功");
    assert_eq!(models.len(), 1);
    assert_eq!(
        models[0].id, "evil[2Jmodel",
        "ESC 必须被剥掉，其余字符保持原样"
    );
    assert_eq!(
        models[0].name, "evil[2Jmodel",
        "该协议不返回 display_name 时，显示名回落为消毒后的 id"
    );
    assert!(
        !models[0]
            .id
            .chars()
            .chain(models[0].name.chars())
            .any(char::is_control),
        "进入渲染层的模型文案不得含任何控制字符"
    );
}

/// `map_model_fetch_error` 的用户可见契约决策表：密钥不得上屏/进日志，
/// URL 只保留 scheme://host（否则看不出哪个端点失败），控制字符剥掉。
#[test]
fn map_model_fetch_error_redacts_secrets_and_keeps_hosts_diagnosable() {
    // (raw error, must contain, must not contain)
    for (raw, must_contain, must_not_contain) in [
        // reqwest 的错误串原样拼接了带 key= 查询参数的 URL，还可能带 ESC
        // 控制字符（URL 只保留 scheme://host 便于定位端点，其余抹掉）。
        (
            "HTTP status client error (401 Unauthorized) for url \
             (http://host/v1/models?key=sk-secret)\u{1b}[2J",
            vec!["http://host/<redacted>"],
            vec!["sk-secret", "\u{1b}"],
        ),
        // Gemini 的 403 body 被原样拼进错误串，且空白可能拆开 URL——只匹配
        // `://` 会把 `key=...` 片段留在屏幕上；裸 key= 字段与 Bearer token
        // 同样要抹。
        (
            "403 Forbidden key=sk-live-SECRET\nAuthorization: Bearer sk-live-SECRET",
            vec!["<redacted>"],
            vec!["sk-live-SECRET"],
        ),
        // 自签网关场景：整条 URL 抹掉会隐藏"哪个端点握手失败"，只抹
        // 路径/查询。
        (
            "error sending request for url (https://gw.example.com/v1/models?key=sk-live-SECRET)",
            vec!["https://gw.example.com/<redacted>"],
            vec!["sk-live-SECRET", "/v1/models"],
        ),
    ] {
        let message = match map_model_fetch_error(
            crate::gateway::llm_assembly::LlmAssemblyError::ModelCatalog(raw.to_string()),
        ) {
            ModelFetchError::Failed(message) => message,
            other => panic!("应映射为 Failed，实际 {other:?}"),
        };

        for expected in &must_contain {
            assert!(message.contains(&**expected), "{message}");
        }
        for forbidden in &must_not_contain {
            assert!(!message.contains(&**forbidden), "不得上屏：{message}");
        }
    }
}

#[test]
fn externally_sourced_labels_are_length_capped() {
    let long = "x".repeat(MAX_EXTERNAL_TEXT_CHARS + 50);
    assert_eq!(
        sanitize_external_label(&long).chars().count(),
        MAX_EXTERNAL_TEXT_CHARS,
        "异常超长标签必须截断，避免把界面撑爆"
    );
}

#[tokio::test]
async fn a_panicking_fetch_task_still_reports_a_failure() {
    // If a panicking task never reports back, the provider sits in Loading
    // until the stale backstop window (MODEL_LIST_STALE_AFTER) expires:
    // inside it needs_refresh(Loading) is false and the in-flight slot stays
    // taken, so nothing can fetch. This test pins "a panic must also fold
    // into Failed" — the user must not wait out the backstop window.
    let handle: tokio::task::JoinHandle<ProviderModelFetchOutcome> =
        tokio::spawn(async move { panic!("boom") });

    let outcome = join_fetch_outcome("openai-compatible".to_string(), handle).await;

    assert_eq!(outcome.provider, "openai-compatible");
    match outcome.result {
        Err(ModelFetchError::Failed(message)) => {
            assert!(
                message.contains("panicked"),
                "期望 panic 记成失败，实际 {message}"
            );
        }
        other => panic!("panic 必须转成 Failed，实际 {other:?}"),
    }
}

#[test]
fn invisible_format_characters_are_stripped_from_model_labels() {
    // Cf (format characters) slip through ratatui's `is_control`-based
    // grapheme filter: a bidi override (U+202E) can render a model name in a
    // completely different order, and zero-width characters can make two
    // distinct names look identical.
    let infos = model_infos_from_summaries(vec![
        summary("evil\u{202e}model", None),
        summary("zero\u{200b}width", Some("soft\u{00ad}hyphen")),
    ]);

    assert_eq!(infos[0].id, "evilmodel");
    assert_eq!(infos[1].id, "zerowidth");
    assert_eq!(infos[1].name, "softhyphen");
}

#[test]
fn huge_model_lists_are_capped() {
    let many = (0..(MAX_MODELS_PER_PROVIDER + 500))
        .map(|index| summary(&format!("m{index}"), None))
        .collect();
    assert_eq!(
        model_infos_from_summaries(many).len(),
        MAX_MODELS_PER_PROVIDER,
        "异常巨大的目录必须截断（每帧都要为列表建行）"
    );
}

#[test]
fn error_urls_without_a_path_do_not_leak_query_or_userinfo() {
    // Truncating at the first `/` alone would leave the whole authority
    // (query included) of a path-less URL like `https://host?key=…` on
    // screen; same for `user:pw@` userinfo.
    let message = sanitize_external_message(
        "request failed for https://gw.example.com?key=sk-live-NOPATH \
         and https://user:pw@host.example.com/v1/models?key=sk-live-PATH \
         and https://host.example.com#token=sk-live-FRAGMENT",
    );

    assert!(
        !message.contains("sk-live-NOPATH"),
        "无路径 URL 的 query 不得上屏：{message}"
    );
    assert!(
        !message.contains("sk-live-PATH"),
        "带路径 URL 的 query 不得上屏：{message}"
    );
    assert!(
        !message.contains("sk-live-FRAGMENT"),
        "fragment 不得上屏：{message}"
    );
    assert!(!message.contains("pw@"), "userinfo 不得上屏：{message}");
    assert!(
        message.contains("https://gw.example.com/<redacted>")
            && message.contains("https://host.example.com/<redacted>"),
        "主机名要保留（排查端点用）：{message}"
    );
}

/// The implementation encodes Cf / Zl / Zp as 22 ranges (independently
/// cross-checked codepoint by codepoint against `unicodedata` 15.1.0: 172
/// codepoints, 0 missed, 0 extra). This samples **per range**: the first,
/// second, middle, penultimate and last codepoint of every range must be
/// rejected — testing one representative character would not notice a range
/// shrunk by a single codepoint.
const INVISIBLE_RANGES: &[(u32, u32)] = &[
    (0x00AD, 0x00AD), // 软连字符
    (0x0600, 0x0605), // 阿拉伯数字标记等
    (0x061C, 0x061C), // 阿拉伯字母标记
    (0x06DD, 0x06DD),
    (0x070F, 0x070F), // 叙利亚缩写标记
    (0x0890, 0x0891),
    (0x08E2, 0x08E2),
    (0x180E, 0x180E),
    (0x200B, 0x200F), // 零宽 + bidi 标记
    (0x2028, 0x2029), // Zl / Zp
    (0x202A, 0x202E), // bidi 嵌入 / 覆盖
    (0x2060, 0x2064),
    (0x2066, 0x206F), // bidi 隔离 + 已弃用格式字符
    (0xFEFF, 0xFEFF),
    (0xFFF9, 0xFFFB),
    (0x110BD, 0x110BD),
    (0x110CD, 0x110CD),
    (0x13430, 0x1343F), // 埃及圣书体格式控制
    (0x1BCA0, 0x1BCA3), // 速记格式控制
    (0x1D173, 0x1D17A), // 乐谱格式控制
    (0xE0001, 0xE0001),
    (0xE0020, 0xE007F), // tag 字符
];

#[test]
fn invisible_format_character_ranges_are_rejected_at_their_ends_and_middle() {
    for &(start, end) in INVISIBLE_RANGES {
        let middle = (start + end) / 2;
        // Sample points must stay inside the range: for a one-codepoint
        // range, start+1 falls outside (U+00AD → U+00AE).
        let samples = [
            start,
            (start + 1).min(end),
            middle,
            end.saturating_sub(1).max(start),
            end,
        ];
        for codepoint in samples {
            let ch = char::from_u32(codepoint).expect("区间端点都是有效标量值");
            assert_eq!(
                sanitize_external_label(&format!("a{ch}b")),
                "ab",
                "U+{codepoint:04X} 属于 Cf / Zl / Zp，必须被剥掉"
            );
        }
    }

    // Legitimate characters must survive: CJK, emoji, and combining marks
    // (Mn, not part of Cf) all stay as-is.
    let normal = "模型-🚀-e\u{0301}";
    assert_eq!(sanitize_external_label(normal), normal);

    // "0 extra" needs pinning too: codepoints immediately outside each
    // range must not be caught (skipping control characters and adjacent
    // ranges' boundaries). The independent audit already verified the
    // implementation equals Cf∪Zl∪Zp exactly, codepoint by codepoint, via
    // `unicodedata`; this assertion keeps "no overreach" true in CI — note
    // it depends only on the range table above (the spec), never on the
    // implementation's classifier.
    let in_table = |codepoint: u32| {
        INVISIBLE_RANGES
            .iter()
            .any(|&(start, end)| (start..=end).contains(&codepoint))
    };
    for &(start, end) in INVISIBLE_RANGES {
        for codepoint in [start.checked_sub(1), end.checked_add(1)]
            .into_iter()
            .flatten()
        {
            let Some(ch) = char::from_u32(codepoint) else {
                continue;
            };
            if in_table(codepoint) || ch.is_control() {
                continue;
            }
            assert_eq!(
                sanitize_external_label(&format!("a{ch}b")),
                format!("a{ch}b"),
                "U+{codepoint:04X} 不属于 Cf / Zl / Zp，不该被剥掉"
            );
        }
    }
}
