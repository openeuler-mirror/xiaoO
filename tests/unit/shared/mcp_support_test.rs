use super::{inspect_mcp_servers, load_merged_mcp_servers, McpConfigError, McpSection};
use std::path::Path;
use tempfile::tempdir;

#[test]
fn merged_mcp_servers_combine_toml_and_json() {
    let temp = tempdir().unwrap();
    let json_path = temp.path().join("explicit.json");
    std::fs::write(
        &json_path,
        r#"{"mcpServers":{"json-server":{"transport":"stdio","command":"echo"}}}"#,
    )
    .unwrap();
    let toml_section: McpSection = toml::from_str(
        r#"
[[servers]]
name = "toml-server"
transport = "stdio"
command = "echo"
"#,
    )
    .unwrap();

    let merged = load_merged_mcp_servers(
        &toml_section.servers,
        Some(&json_path),
        temp.path(),
        None,
        Path::new("/tmp/config.toml"),
    )
    .unwrap();

    let names: Vec<&str> = merged.iter().map(|server| server.name.as_str()).collect();
    assert_eq!(names, ["toml-server", "json-server"]);
}

#[test]
fn duplicate_merged_server_reports_the_resolved_json_path() {
    let temp = tempdir().unwrap();
    let json_path = temp.path().join("explicit.json");
    std::fs::write(
        &json_path,
        r#"{"mcpServers":{"shared":{"transport":"stdio","command":"echo"}}}"#,
    )
    .unwrap();
    let toml_section: McpSection = toml::from_str(
        r#"
[[servers]]
name = "shared"
transport = "stdio"
command = "echo"
"#,
    )
    .unwrap();

    let error = load_merged_mcp_servers(
        &toml_section.servers,
        Some(&json_path),
        temp.path(),
        None,
        Path::new("/tmp/config.toml"),
    )
    .unwrap_err();

    match error {
        McpConfigError::DuplicateServer {
            name, json_source, ..
        } => {
            assert_eq!(name, "shared");
            assert_eq!(json_source, json_path);
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[tokio::test]
async fn disabled_server_is_reported_without_connecting() {
    let section: McpSection = toml::from_str(
        r#"
[[servers]]
name = "disabled-docs"
transport = "stdio"
command = "command-that-must-not-run"
enabled = false
"#,
    )
    .expect("MCP config");

    let reports = inspect_mcp_servers(&section.servers).await;
    assert_eq!(reports[0].state, "disabled");
    assert!(reports[0].tools.is_empty());
    assert!(reports[0].error.is_none());
}
