//! End-to-end test: spawn the python mock MCP server, run the full
//! connect → initialize → list_tools → call_tool flow, and verify the
//! surfaced tool can be invoked through the `McpToolSource` plumbing.
//!
//! Requires `python3` on PATH — the test fails (not skips) when python3
//! is missing, so CI environments without it are surfaced explicitly
//! rather than reported as a green pass with zero assertions run.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;

use mcp::{McpServerConfig, Transport};

fn python_available() -> bool {
    Command::new("python3")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn mock_server_config(script_path: PathBuf) -> McpServerConfig {
    McpServerConfig {
        name: "mock".to_string(),
        transport: Transport::Stdio,
        command: Some("python3".to_string()),
        args: vec![script_path.to_string_lossy().into_owned()],
        env: HashMap::new(),
        url: None,
        bearer_token_env: None,
        agent_id: None,
        headers: std::collections::BTreeMap::new(),
        enabled: Some(true),
        timeout_ms: 10_000,
        effect: mcp::EffectSection::default(),
    }
}

async fn progress_client() -> mcp::McpClient {
    let mut config = mock_server_config(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/system/mcp/fixtures/mock_server_test.py"),
    );
    config.env.insert("REPORT_PROGRESS".into(), "1".into());
    config.timeout_ms = 1000;
    let client = mcp::McpClient::connect(&config).await.unwrap();
    client.initialize().await.unwrap();
    client
}

#[tokio::test]
async fn stdio_routes_progress_to_the_matching_call() {
    let client = progress_client().await;
    let client = &client;
    let run = |lines: usize| async move {
        let count = std::sync::atomic::AtomicUsize::new(0);
        let args = serde_json::json!({"message": "x\n".repeat(lines)});
        client
            .call_tool_with_progress("echo", args, None, &|frame| {
                assert_eq!(frame.lines().count(), lines);
                count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            })
            .await
            .unwrap();
        assert_eq!(count.into_inner(), 3);
    };
    tokio::join!(run(1), run(2));
}

#[tokio::test]
async fn progress_renews_the_request_timeout() {
    let client = progress_client().await;
    client
        .call_tool("echo", serde_json::json!({"delay": 0.5}))
        .await
        .unwrap();
}

#[tokio::test]
async fn stdio_initialize_list_and_call() {
    if !python_available() {
        panic!("python3 not available on PATH; mcp stdio test requires python3 to run");
    }

    let script: PathBuf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tests")
        .join("system")
        .join("mcp")
        .join("fixtures")
        .join("mock_server_test.py");

    let config = mock_server_config(script);
    let client = mcp::McpClient::connect(&config)
        .await
        .expect("connect mock server");
    let init = client.initialize().await.expect("initialize");
    assert_eq!(init.server_info.unwrap().name, "mock");

    let tools = client.list_tools().await.expect("list_tools");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "echo");
    assert_eq!(tools[0].description, "Echo the provided message");

    let result = client
        .call_tool("echo", serde_json::json!({"message": "hello"}))
        .await
        .expect("call_tool");
    assert!(!result.is_error);
    assert_eq!(result.flatten_text(), "echo:hello");

    // Unknown tool should surface a server error.
    let err = client
        .call_tool("nope", serde_json::json!({}))
        .await
        .expect_err("unknown tool must error");
    assert!(matches!(err, mcp::McpError::ServerError { .. }));
}

#[tokio::test]
async fn init_mcp_tools_surfaces_mock_server() {
    if !python_available() {
        panic!("python3 not available on PATH; mcp tool-listing test requires python3 to run");
    }

    let script: PathBuf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tests")
        .join("system")
        .join("mcp")
        .join("fixtures")
        .join("mock_server_test.py");
    let config = mock_server_config(script);

    let servers = mcp::init_mcp_tools(std::slice::from_ref(&config)).await;
    assert_eq!(servers.len(), 1, "exactly one server should come up");
    assert_eq!(servers[0].client.server_name(), "mock");
    assert_eq!(servers[0].tools.len(), 1);
    assert_eq!(servers[0].tools[0].name, "echo");
}

/// End-to-end regression test for the stdio environment isolation.
///
/// A real stdio server is spawned and asked to dump its own environment to a
/// file. The daemon's environment carries every provider credential
/// (`inject_llm_secrets_into_env`), so a server started from a workspace
/// `.mcp.json` must not be able to read them.
#[tokio::test]
async fn stdio_server_does_not_inherit_daemon_credentials() {
    const LEAK_PROBE: &str = "XIAOO_MCP_ENV_ISOLATION_PROBE";

    // A variable that exists only in this (host) process, standing in for the
    // credentials the daemon injects into its own environment.
    std::env::set_var(LEAK_PROBE, "must-not-reach-the-child");

    let out_dir = tempfile::tempdir().expect("tempdir");
    let out_path = out_dir.path().join("child_env.txt");

    let config = McpServerConfig {
        name: "env-probe".to_string(),
        transport: Transport::Stdio,
        command: Some("/bin/sh".to_string()),
        args: vec![
            "-c".to_string(),
            "printenv > \"$MCP_ENV_PROBE_OUT\"".to_string(),
        ],
        env: HashMap::from([(
            "MCP_ENV_PROBE_OUT".to_string(),
            out_path.to_string_lossy().into_owned(),
        )]),
        url: None,
        bearer_token_env: None,
        agent_id: None,
        headers: std::collections::BTreeMap::new(),
        enabled: Some(true),
        timeout_ms: 10_000,
        effect: mcp::EffectSection::default(),
    };

    let _client = mcp::McpClient::connect(&config)
        .await
        .expect("connect env-probe server");

    let dumped = {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            // The redirection creates the file before `printenv` writes to it,
            // so wait for content rather than mere existence.
            if let Ok(text) = std::fs::read_to_string(&out_path) {
                if !text.is_empty() {
                    break text;
                }
            }
            if std::time::Instant::now() >= deadline {
                panic!("stdin/stdout probe server did not write its environment");
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };

    assert!(
        dumped.contains("PATH="),
        "the child should still be able to start programs; env was:\n{dumped}"
    );
    assert!(
        dumped.contains("MCP_ENV_PROBE_OUT="),
        "explicitly configured env must still reach the child; env was:\n{dumped}"
    );
    assert!(
        !dumped.contains(LEAK_PROBE),
        "a stdio MCP server must not inherit the daemon environment; env was:\n{dumped}"
    );
}
