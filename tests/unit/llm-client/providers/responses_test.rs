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
