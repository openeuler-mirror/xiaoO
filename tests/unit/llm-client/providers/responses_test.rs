use super::*;
use crate::{create_llm_provider, LlmProviderConfig};
use agent_llm::{ChatMessageExt, LlmRequestExt};
use mockito::Matcher;

#[tokio::test]
async fn responses_requires_explicit_provider_selection() {
    let mut server = mockito::Server::new_async().await;
    let chat = server.mock("POST", "/v1/chat/completions")
        .match_body(Matcher::PartialJson(json!({"messages":[{"role":"user","content":"hello"}]})))
        .with_header("content-type", "application/json")
        .with_body(r#"{"id":"fixture","model":"fixture","choices":[{"message":{"role":"assistant","content":"chat"},"finish_reason":"stop","index":0}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#)
        .create_async().await;
    let responses = server.mock("POST", "/v1/responses")
        .match_body(Matcher::PartialJson(json!({"store":false,"input":[{"role":"user","content":"hello"}]})))
        .with_header("content-type", "application/json")
        .with_body(r#"{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"responses"}]}]}"#)
        .create_async().await;
    let request = LlmRequest::new(vec![ChatMessage::user("hello")]);
    for (profile, route, expected) in [
        ("openai", "/v1/chat/completions", "chat"),
        ("openai-responses", "/v1", "responses"),
    ] {
        let provider = create_llm_provider(
            &LlmProviderConfig::new(profile, "fixture")
                .with_api_key("fixture-key")
                .with_api_base(format!("{}{route}", server.url())),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            provider
                .complete(&request)
                .await
                .unwrap()
                .message
                .text
                .as_deref(),
            Some(expected)
        );
    }
    chat.assert_async().await;
    responses.assert_async().await;
}

#[test]
fn responses_compaction_drops_reasoning_for_removed_tool_message() {
    let provider = ResponsesProvider::new(
        "http://127.0.0.1/v1",
        "fixture".into(),
        "fixture-key".into(),
        HeaderMap::new(),
    )
    .unwrap();
    provider
        .parse(json!({"status":"completed","output":[
            {"type":"reasoning","id":"rs_fixture","encrypted_content":"opaque-fixture"},
            {"type":"function_call","call_id":"call_fixture","name":"todo_write","arguments":"{}"}
        ]}))
        .unwrap();
    let state = provider.state();
    assert!(state.snapshot().is_some());
    state.prune(&[ChatMessage::assistant("compacted conversation", 0)]);
    assert!(state.snapshot().is_none());
}

#[test]
fn responses_preserves_reasoning_order_relative_to_tool_calls() {
    let provider = ResponsesProvider::new(
        "http://127.0.0.1/v1",
        "fixture".into(),
        "fixture-key".into(),
        HeaderMap::new(),
    )
    .unwrap();
    provider
        .parse(json!({"status":"completed","output":[
            {"type":"reasoning","id":"first","encrypted_content":"opaque-first"},
            {"type":"function_call","call_id":"first-call","name":"todo_write","arguments":"{}"},
            {"type":"reasoning","id":"second","encrypted_content":"opaque-second"},
            {"type":"function_call","call_id":"second-call","name":"todo_write","arguments":"{}"}
        ]}))
        .unwrap();

    let mut message = ChatMessage::assistant("", 0);
    message.blocks = ["first-call", "second-call"]
        .into_iter()
        .map(|call_id| ContentBlock::ToolUse {
            call_id: call_id.to_owned(),
            tool_name: "todo_write".to_owned(),
            input: json!({}),
        })
        .collect();
    let body = provider
        .body(&LlmRequest::new(vec![message]), true)
        .unwrap();
    assert_eq!(
        body["input"],
        json!([
            {"type":"reasoning","id":"first","encrypted_content":"opaque-first","summary":[]},
            {"type":"function_call","call_id":"first-call","name":"todo_write","arguments":"{}"},
            {"type":"reasoning","id":"second","encrypted_content":"opaque-second","summary":[]},
            {"type":"function_call","call_id":"second-call","name":"todo_write","arguments":"{}"}
        ])
    );
}

fn tool_reply(call_id: &str, reasoning: Value, input: Value) -> Value {
    json!({"status":"completed","output":[
        reasoning,
        {"type":"function_call","call_id":call_id,"name":"todo_write","arguments":input.to_string()}
    ]})
}

fn tool_messages(response: LlmResponse) -> [ChatMessage; 2] {
    assert!(matches!(response.message.stop_reason, StopReason::ToolUse));
    let [call]: [ToolUseBlock; 1] = response.message.tool_calls.try_into().unwrap();
    let result = ChatMessage::tool_result(&call.call_id, &call.tool_name, "done", false, 0);
    let mut message = ChatMessage::assistant("", 0);
    message.blocks = vec![ContentBlock::ToolUse {
        call_id: call.call_id,
        tool_name: call.tool_name,
        input: call.input,
    }];
    [message, result]
}

#[test]
fn responses_retains_continuation_across_long_tool_conversations() {
    for (turns, ciphertext) in [(257, "opaque".to_owned()), (9, "Z".repeat(256 * 1024))] {
        let provider = ResponsesProvider::new(
            "http://127.0.0.1/v1",
            "fixture".into(),
            "fixture-key".into(),
            HeaderMap::new(),
        )
        .unwrap();
        let mut messages = Vec::new();
        for turn in 0..turns {
            let reasoning = json!({
                "type":"reasoning","id":format!("rs_{turn}"),"encrypted_content":ciphertext
            });
            let response = provider
                .parse(tool_reply(&format!("call_{turn}"), reasoning, json!({})))
                .unwrap();
            messages.extend(tool_messages(response));
        }
        let snapshot = provider.state().snapshot().unwrap();
        assert_eq!(snapshot.entries.len(), turns);
        snapshot.validate(&messages).unwrap();
        let body = provider.body(&LlmRequest::new(messages), false).unwrap();
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), turns * 3);
        for (turn, group) in input.chunks_exact(3).enumerate() {
            let call_id = format!("call_{turn}");
            assert_eq!(group[0]["id"], format!("rs_{turn}"));
            assert_eq!(group[1]["call_id"], call_id);
            assert_eq!(group[2]["call_id"], call_id);
        }
    }
}

#[test]
fn responses_skips_duplicate_and_invalid_continuation_without_losing_tool_replies() {
    let provider = ResponsesProvider::new(
        "http://127.0.0.1/v1",
        "fixture".into(),
        "fixture-key".into(),
        HeaderMap::new(),
    )
    .unwrap();
    let mut messages = Vec::new();
    for (call_id, reasoning, input) in [
        (
            "repeated",
            json!({"type":"reasoning","id":"first","encrypted_content":"original"}),
            json!({"turn":1}),
        ),
        (
            "repeated",
            json!({"type":"reasoning","id":"second","encrypted_content":"duplicate"}),
            json!({"turn":2}),
        ),
        (
            "invalid",
            json!({"type":"reasoning","encrypted_content":"missing-id"}),
            json!({}),
        ),
    ] {
        let response = provider
            .parse(tool_reply(call_id, reasoning, input))
            .unwrap();
        messages.extend(tool_messages(response));
    }
    let snapshot = provider.state().snapshot().unwrap();
    assert_eq!(snapshot.entries.len(), 1);
    assert_eq!(snapshot.entries[0].items[0].id, "first");
    let body = provider.body(&LlmRequest::new(messages), false).unwrap();
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 7);
    assert_eq!(input[0]["type"], "reasoning");
    assert_eq!(input[0]["id"], "first");
    for (pair, call_id) in input[1..]
        .chunks_exact(2)
        .zip(["repeated", "repeated", "invalid"])
    {
        assert_eq!(pair[0]["type"], "function_call");
        assert_eq!(pair[0]["call_id"], call_id);
        assert_eq!(pair[1]["type"], "function_call_output");
        assert_eq!(pair[1]["call_id"], call_id);
    }
}
