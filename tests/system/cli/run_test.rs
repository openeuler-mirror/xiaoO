use std::process::{Command, Output};

use serde_json::{json, Value};

#[path = "../../loopback_env.rs"]
mod loopback_env;

fn run(
    window: u32,
    catalog_limit: Option<u32>,
    expected_limit: u32,
    finish: &str,
    args: &[&str],
) -> Output {
    let home = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new();
    let mut model = json!({"id":"fixture","context_length":window});
    if let Some(limit) = catalog_limit {
        model["max_output_tokens"] = limit.into();
    }
    let _catalog = server
        .mock("GET", "/v1/models")
        .with_header("content-type", "application/json")
        .with_body(json!({"data":[model]}).to_string())
        .create();
    let chunk = json!({
        "id":"test", "object":"chat.completion.chunk", "created":0, "model":"fixture",
        "choices":[{"index":0,"delta":{"content":"reply"},"finish_reason":finish}],
        "usage":{"prompt_tokens":5,"completion_tokens":9,"total_tokens":14}
    });
    let turn = server
        .mock("POST", "/v1")
        .match_body(mockito::Matcher::PartialJson(
            json!({"max_tokens":expected_limit}),
        ))
        .with_header("content-type", "text/event-stream")
        .with_body(format!("data: {chunk}\n\ndata: [DONE]\n\n"))
        .create();
    let output = Command::new(env!("CARGO_BIN_EXE_xiaoo"))
        .current_dir(home.path())
        .env_clear()
        .env("HOME", home.path())
        .args([
            "--cli",
            "run",
            "--provider",
            "openai",
            "--model",
            "fixture",
            "--api-key",
            "fixture",
            "--api-base",
            &format!("{}/v1", server.url()),
            "--system",
            "Reply briefly.",
            "--no-tools",
            "--timeout",
            "15",
            "-p",
            "hello",
        ])
        .args(args)
        .output()
        .unwrap();
    turn.assert();
    output
}

fn json_events(output: &Output) -> Vec<Value> {
    String::from_utf8(output.stdout.clone())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn truncated_json_preserves_partial_response_and_fails() {
    let output = run(
        128_000,
        Some(24_576),
        24_576,
        "length",
        &["--format", "json"],
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let events = json_events(&output);
    assert_eq!(
        events[0]["data"]["token_limits"]["max_output_tokens"],
        24_576
    );
    let response = events.last().unwrap();
    assert_eq!(response["type"], "response", "{response}");
    assert_eq!(response["data"]["outcome"], "budget_exhausted");
    assert_eq!(response["data"]["stop_reason"], "max_tokens");
    assert_eq!(response["data"]["raw_reply"], "reply");
    assert_eq!(response["data"]["usage"]["total_tokens"], 14);
}

#[test]
fn truncated_text_keeps_the_diagnostic_off_stdout() {
    let output = run(
        32_768,
        Some(4096),
        1024,
        "length",
        &["--max-tokens", "1024"],
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "reply");
    assert!(String::from_utf8(output.stderr)
        .unwrap()
        .contains("budget_exhausted"));
}

#[test]
fn missing_catalog_limit_uses_window_fallback_and_completes() {
    let output = run(8192, None, 819, "stop", &[]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "reply");
}

#[test]
fn max_turns_json_reports_the_termination_reason_and_fails() {
    let output = run(
        128_000,
        Some(24_576),
        24_576,
        "stop",
        &["--format", "json", "--max-turns", "1"],
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let response = json_events(&output).pop().unwrap();
    assert_eq!(response["type"], "response", "{response}");
    assert_eq!(response["data"]["outcome"], "max_turns_reached");
    assert_eq!(response["data"]["stop_reason"], "max_turns");
    assert_eq!(response["data"]["raw_reply"], "reply");
}

#[test]
fn max_turns_text_keeps_the_diagnostic_off_stdout() {
    let output = run(128_000, Some(24_576), 24_576, "stop", &["--max-turns", "1"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "reply");
    assert!(String::from_utf8(output.stderr)
        .unwrap()
        .contains("max_turns_reached"));
}

#[test]
fn completed_json_reports_the_complete_outcome() {
    let output = run(8192, None, 819, "stop", &["--format", "json"]);
    assert!(output.status.success(), "{output:?}");
    let response = json_events(&output).pop().unwrap();
    assert_eq!(response["type"], "response", "{response}");
    assert_eq!(response["data"]["outcome"], "complete");
    assert!(response["data"]["stop_reason"].is_null(), "{response}");
}
