use super::*;
use agent_types::{
    ChatMessage, ContentBlock, LlmRequest, MessageRole, ReasoningEffort, ResponseFormat, Tool,
    ToolChoice,
};

/// `agent-contracts` must not depend on `agent-llm`, so no `ChatMessageExt`.
fn message(role: MessageRole, text: &str) -> ChatMessage {
    ChatMessage {
        role,
        blocks: vec![ContentBlock::Text {
            text: text.to_string(),
        }],
        message_id: None,
        timestamp_ms: 0,
        api_usage_tokens: None,
        reasoning_content: None,
        estimated_tokens: None,
    }
}

fn tool(name: &str, description: &str) -> Tool {
    Tool {
        name: name.to_string(),
        description: description.to_string(),
        parameters: serde_json::json!({"type": "object"}),
    }
}

#[test]
fn text_estimation_separates_ascii_and_non_ascii() {
    let estimator = UnifiedTokenEstimator::new();
    assert_eq!(estimator.estimate_text_tokens(""), 0);

    let ascii = "x".repeat(400);
    assert_eq!(estimator.estimate_text_tokens(&ascii), 100);
    let mut mixed = ascii.clone();
    mixed.push('中');
    assert_eq!(
        estimator.estimate_text_tokens(&mixed),
        101,
        "one non-ASCII character must not switch the whole string to the CJK divisor"
    );
}

#[test]
fn message_estimation_honors_the_cache_and_the_reasoning_rule() {
    let estimator = UnifiedTokenEstimator::new();
    let mut cached = message(MessageRole::User, "Test message");
    let uncached = estimator.estimate_message_tokens(&cached);
    estimator.update_message_cache(&mut cached);
    assert_eq!(cached.estimated_tokens, Some(uncached));
    // The cache is authoritative: a rewriter must invalidate it.
    cached.estimated_tokens = Some(1);
    assert_eq!(estimator.estimate_message_tokens(&cached), 1);

    for role in [MessageRole::Assistant, MessageRole::User] {
        for with_tool in [false, true] {
            let mut message = message(role.clone(), "visible");
            if with_tool {
                message.blocks.push(ContentBlock::ToolUse {
                    call_id: "c".into(),
                    tool_name: "lookup".into(),
                    input: serde_json::json!({}),
                });
            }
            let before = estimator.estimate_message_tokens(&message);
            message.reasoning_content = Some("r".repeat(400));
            let expected = if role == MessageRole::Assistant && with_tool {
                100
            } else {
                0
            };
            assert_eq!(
                estimator.estimate_message_tokens(&message),
                before + expected
            );
        }
    }
}

#[test]
fn request_estimation_splits_system_tools_and_history() {
    let estimator = UnifiedTokenEstimator::new();
    let request = LlmRequest {
        messages: vec![
            message(MessageRole::System, "system prompt"),
            message(MessageRole::User, "hello"),
            message(MessageRole::Assistant, "hi there"),
        ],
        tools: vec![tool("read", "read a file"), tool("write", "write a file")],
        tool_choice: ToolChoice::Auto,
        max_tokens: None,
        temperature: None,
        response_format: ResponseFormat::Text,
        reasoning_effort: ReasoningEffort::Default,
    };

    let estimate = estimator.estimate_request(&request);

    assert!(estimate.system_tokens > 0);
    assert!(estimate.tools_tokens > 0);
    assert!(estimate.history_tokens > 0);
    assert_eq!(
        estimate.history_tokens,
        estimator.estimate_messages_tokens(&request.messages[1..])
    );

    // Tool specs are measured, not counted.
    let large = estimator.estimate_tool_spec_tokens(&tool(
        "read_file",
        &"read a file from disk with a long description ".repeat(20),
    ));
    assert!(
        large > estimator.estimate_tool_spec_tokens(&tool("a", "b")) * 10,
        "a large spec must cost proportionally more than a small one"
    );
}
