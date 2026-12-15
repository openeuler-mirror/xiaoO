use super::mcp_server_report;
use crate::daemon_config::DaemonConfig;
use std::fs;
use tempfile::TempDir;

#[test]
fn reports_disabled_server_without_requiring_secrets() {
    let temp = TempDir::new().expect("temp dir");
    let path = temp.path().join("config.toml");
    fs::write(
        &path,
        "[llm]\nprovider = \"ollama\"\nmodel = \"test\"\n\n[mcp_server]\nenabled = false\n",
    )
    .expect("write config");
    let report = mcp_server_report(&DaemonConfig::load_from(&path).expect("load config"));
    assert!(!report.enabled);
    assert!(report.valid);
    assert!(report.errors.is_empty());
}

#[test]
fn reports_enabled_server_preflight_errors_without_creating_workspace() {
    let temp = TempDir::new().expect("temp dir");
    let path = temp.path().join("config.toml");
    let workspace = temp.path().join("not-created");
    fs::write(
        &path,
        format!("[llm]\nprovider = \"ollama\"\nmodel = \"test\"\n\n[mcp_server]\nenabled = true\n\n[mcp_server.chatbot]\nbearer_token_env = \"XIAOO_TEST_MISSING_CHATBOT\"\nworkspace = \"{}\"\n\n[mcp_server.agent]\nbearer_token_env = \"XIAOO_TEST_MISSING_AGENT\"\nagent_role = \"missing\"\n", workspace.display()),
    ).expect("write config");
    let report = mcp_server_report(&DaemonConfig::load_from(&path).expect("load config"));
    assert!(report.enabled);
    assert!(!report.valid);
    assert_eq!(report.chatbot.workspace_state, "missing");
    assert!(!workspace.exists());
    assert!(report
        .errors
        .iter()
        .any(|error| error.code == "missing_secret"));
    assert!(report
        .errors
        .iter()
        .any(|error| error.code == "unknown_role"));
}

fn mcp_report_for(temp: &TempDir, name: &str, mcp_fields: &str) -> super::McpServerReport {
    let path = temp.path().join(name);
    fs::write(
        &path,
        format!(
            "[llm]\nprovider = \"ollama\"\nmodel = \"test\"\n\n[mcp_server]\nenabled = true\n{mcp_fields}"
        ),
    )
    .expect("write config");
    mcp_server_report(&DaemonConfig::load_from(&path).expect("load config"))
}

#[test]
fn reports_timeout_range_and_zero_sentinels() {
    let temp = TempDir::new().expect("temp dir");

    for (name, fields, path) in [
        (
            "idle.toml",
            "idle_timeout_secs = 299\n",
            "mcp_server.idle_timeout_secs",
        ),
        (
            "keepalive.toml",
            "session_keepalive_secs = 299\n",
            "mcp_server.session_keepalive_secs",
        ),
    ] {
        let report = mcp_report_for(&temp, name, fields);
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.path == path && error.code == "out_of_range"),
            "{name} should report out_of_range"
        );
    }

    let report = mcp_report_for(&temp, "no-upper.toml", "session_keepalive_secs = 1209600\n");
    assert_eq!(report.session_keepalive_secs, 1209600);
    assert!(!report
        .errors
        .iter()
        .any(|error| error.path == "mcp_server.session_keepalive_secs"));

    let report = mcp_report_for(
        &temp,
        "zero.toml",
        "idle_timeout_secs = 0\nsession_keepalive_secs = 0\n",
    );
    assert_eq!(
        (report.idle_timeout_secs, report.session_keepalive_secs),
        (0, 0)
    );
    assert!(!report
        .errors
        .iter()
        .any(|error| error.code == "out_of_range"));
}
