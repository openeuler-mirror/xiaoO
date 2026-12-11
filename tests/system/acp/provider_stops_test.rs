use super::*;

async fn send_json(socket: &mut TcpStream, body: &Value) {
    let body = body.to_string();
    socket
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
}

async fn session(
    root: &Path,
    listener: &TcpListener,
    path: &str,
    provider: &str,
    streaming: bool,
    coding: bool,
) -> (Agent, String) {
    let endpoint = format!("http://{}{path}", listener.local_addr().unwrap());
    let mut config = profile("test", "test-model", &endpoint, "ACP_TEST_KEY")
        .replace("provider = \"openai\"", &format!("provider = {provider:?}"));
    if coding {
        config.insert_str(0, "default_role = \"test\"\n");
        config.push_str(
            "[roles.test]\ntools = [\"todo_write\"]\n[delegation]\npermission = \"preauthorized\"\n",
        );
    }
    start_configured_fixture(root, config, streaming).await
}

async fn prompt(agent: &mut Agent, session: &str) {
    agent
        .send(
            Some(3),
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":"reply once"}]}),
        )
        .await;
}

fn assert_max_tokens(response: &Value) {
    assert_eq!(response["result"]["stopReason"], "max_tokens", "{response}");
    assert_eq!(
        response["result"]["_meta"][USAGE],
        json!({"version":1,"inputTokens":5,"outputTokens":9,"status":"complete"})
    );
}

#[tokio::test]
async fn prompt_failure_reports_safe_model_diagnostics() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let config = format!(
        "[limits]\nretry_count = 0\nllm_attempt_timeout_ms = 500\n{}",
        profile("test", "test-model", &endpoint, "ACP_TEST_KEY")
    );
    let (mut agent, session) = start_configured_fixture(root.path(), config, false).await;
    let provider = tokio::spawn(async move {
        for (status, request_id) in [(401, "fixture-req"), (400, "isolated-test-token")] {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            socket.write_all(format!(
                "HTTP/1.1 {status} Error\r\nX-Request-Id: {request_id}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ).as_bytes()).await.unwrap();
        }
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        std::future::pending::<()>().await;
    });
    for (id, expected) in [
        (
            3,
            json!({"httpStatus":401,"requestId":"fixture-req","timedOut":false}),
        ),
        (4, json!({"httpStatus":400,"timedOut":false})),
        (5, json!({"timedOut":true})),
    ] {
        let response = agent
            .request(
                id,
                "session/prompt",
                json!({"sessionId":session,"prompt":[{"type":"text","text":"reply"}]}),
            )
            .await;
        assert_eq!(
            response["error"]["data"]["modelError"], expected,
            "{response}"
        );
    }
    provider.abort();
}

#[tokio::test]
async fn anthropic_crlf_stream_reports_max_tokens() {
    assert_anthropic_stop(true, "max_tokens").await;
}

#[tokio::test]
async fn anthropic_context_window_exhaustion_reports_max_tokens() {
    for streaming in [true, false] {
        assert_anthropic_stop(streaming, "model_context_window_exceeded").await;
    }
}

async fn assert_anthropic_stop(streaming: bool, stop: &'static str) {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (mut agent, id) =
        session(root.path(), &listener, "/v1", "anthropic", streaming, false).await;
    let text = "The Anthropic response reached its token budget.";
    let provider = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let (path, request) =
            read_authenticated_request(&mut socket, "x-api-key", "isolated-test-token").await;
        assert_eq!(path, "/v1/messages");
        assert_eq!(request["stream"].as_bool().unwrap_or(false), streaming);
        if streaming {
            let mut body = String::new();
            for event in [
                json!({"type":"message_start","message":{
                    "id":"msg_test","type":"message","role":"assistant","model":"test-model",
                    "content":[],"stop_reason":null,"usage":{"input_tokens":5,"output_tokens":0}
                }}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"output_tokens":9}}),
                json!({"type":"message_stop"}),
            ] {
                let name = event["type"].as_str().unwrap();
                body.push_str(&format!("event: {name}\r\ndata: {event}\r\n\r\n"));
            }
            send_sse(&mut socket, body).await;
        } else {
            send_json(
                &mut socket,
                &json!({
                    "id":"msg_test","type":"message","role":"assistant","model":"test-model",
                    "content":[{"type":"text","text":text}], "stop_reason":stop,
                    "usage":{"input_tokens":5,"output_tokens":9}
                }),
            )
            .await;
        }
    });

    prompt(&mut agent, &id).await;
    let (response, published) = agent.response(3).await;
    assert_max_tokens(&response);
    assert_eq!(published, text);
    provider.await.unwrap();
}

#[tokio::test]
async fn responses_token_limit_takes_precedence_over_refusal() {
    for streaming in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut agent, id) = session(
            root.path(),
            &listener,
            "/v1",
            "openai-responses",
            streaming,
            false,
        )
        .await;
        let refusal = "I cannot complete that request.";
        let provider = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (path, request) = read_request_with_path(&mut socket).await;
            assert_eq!(path, "/v1/responses");
            assert_eq!(request["stream"], streaming);
            let response = json!({
                "status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},
                "output":[{"type":"message","role":"assistant","content":[{"type":"refusal","refusal":refusal}]}],
                "usage":{"input_tokens":5,"output_tokens":9,"total_tokens":14}
            });
            if streaming {
                let event = json!({"type":"response.incomplete","response":response});
                send_sse(
                    &mut socket,
                    format!("event: response.incomplete\ndata: {event}\n\n"),
                )
                .await;
            } else {
                send_json(&mut socket, &response).await;
            }
        });
        prompt(&mut agent, &id).await;
        let (response, published) = agent.response(3).await;
        assert_max_tokens(&response);
        assert_eq!(published, refusal);
        provider.await.unwrap();
    }
}

#[tokio::test]
async fn openai_stream_missing_terminal_frame_cannot_execute_tools() {
    assert_interrupted_openai_stream(false).await;
}

#[tokio::test]
async fn openai_candidate_fallback_stops_after_publishing_text() {
    assert_interrupted_openai_stream(true).await;
}

async fn assert_interrupted_openai_stream(malformed: bool) {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let path = if malformed {
        "/candidate"
    } else {
        "/v1/chat/completions"
    };
    let (mut agent, id) = session(root.path(), &listener, path, "openai", true, true).await;
    let text = "This reply already reached the client — before the stop.";
    let thought = "The client also received this part of the reasoning.";
    let provider = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let (request_path, request) = read_request_with_path(&mut socket).await;
        assert_eq!(request_path, path);
        assert!(
            request["tools"].to_string().contains("todo_write"),
            "{request}"
        );
        let chunk = json!({
            "id":"test","object":"chat.completion.chunk","created":0,"model":"test-model",
            "choices":[{"index":0,"delta":{
                "content":text,"reasoning_content":thought,
                "tool_calls":[{"index":0,"id":"call_unfinished","type":"function","function":{
                    "name":"todo_write","arguments":"{\"todos\":[{\"content\":\"must never run\",\"status\":\"completed\"}]}"
                }}]
            },"finish_reason":null}]
        });
        let mut body = format!("data: {chunk}\n\n");
        if malformed {
            body.push_str("data: {malformed\n\n");
        }
        send_sse(&mut socket, body).await;
        listener
    });

    prompt(&mut agent, &id).await;
    let (response, published, reasoning) = agent.response_with_updates(3).await;
    assert_eq!(published, text);
    assert_eq!(reasoning, thought);
    assert_eq!(response["error"]["code"], -32000, "{response}");
    assert_eq!(
        response["error"]["message"],
        format!(
            "prompt delivery interrupted after publishing {} text bytes and {} reasoning bytes",
            text.len(),
            thought.len(),
        ),
        "{response}"
    );
    let listener = provider.await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_err(),
        "a published stream must not be requested again"
    );
}

#[tokio::test]
async fn openai_reasoning_only_truncation_preserves_thoughts_and_usage() {
    for streaming in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut agent, id) = session(
            root.path(),
            &listener,
            "/v1/chat/completions",
            "openai",
            streaming,
            false,
        )
        .await;
        let thought = "Reasoning continued until the provider ran out of output tokens.";
        let provider = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = receive_request(&mut socket).await;
            assert_eq!(request["stream"].as_bool().unwrap_or(false), streaming);
            let choice = if streaming { "delta" } else { "message" };
            let body = json!({
                "id":"test","object":if streaming { "chat.completion.chunk" } else { "chat.completion" },
                "created":0,"model":"test-model",
                "choices":[{"index":0, (choice):{
                    "role":"assistant","content":null,"reasoning_content":thought
                },"finish_reason":"length"}],
                "usage":{"prompt_tokens":5,"completion_tokens":9,"total_tokens":14,
                    "completion_tokens_details":{"reasoning_tokens":9}}
            });
            if streaming {
                send_sse(&mut socket, format!("data: {body}\n\ndata: [DONE]\n\n")).await;
            } else {
                send_json(&mut socket, &body).await;
            }
        });

        prompt(&mut agent, &id).await;
        let (response, published, reasoning) = agent.response_with_updates(3).await;
        assert_max_tokens(&response);
        assert!(published.is_empty());
        assert_eq!(reasoning, thought);
        let exported = agent
            .request(
                4,
                "_org.openeuler.xiaoo/session/export",
                json!({"sessionId":id}),
            )
            .await;
        let state = &exported["result"]["state"];
        assert_eq!(
            state["history"][1],
            json!({"type":"thought","text":thought})
        );
        assert_eq!(state["messages"][1]["reasoning_content"], thought);
        assert_eq!(state["messages"][1]["blocks"], json!([]));
        provider.await.unwrap();
    }
}
