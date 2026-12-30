// 空回合守卫回归。事故形态：`text=None`、`tool_calls=[]`、`reasoning_content`
// 半句截断、`stop_reason=EndTurn`（流被提前切断却补发终止帧）——修复前以
// `reply=""` 静默置 idle。

/// 按序返回预设响应的 provider。
struct ScriptedProvider {
    capabilities: ProviderCapabilities,
    script: Vec<AssistantMessage>,
    call_count: Arc<StdMutex<usize>>,
}

impl ScriptedProvider {
    fn new(script: Vec<AssistantMessage>) -> Self {
        Self {
            capabilities: ProviderCapabilities {
                supports_streaming: true,
                supports_tool_calls: false,
                supports_json_mode: false,
                max_context_window: 4096,
                model_name: "scripted-test".to_string(),
            },
            script,
            call_count: Arc::new(StdMutex::new(0)),
        }
    }
}

/// 事故形态：只有半截 reasoning，无正文、无工具调用、零 usage。
fn reasoning_only(reasoning: &str, stop_reason: StopReason) -> AssistantMessage {
    AssistantMessage {
        text: None,
        reasoning_content: Some(reasoning.to_string()),
        tool_calls: Vec::new(),
        usage: Usage::default(),
        stop_reason,
    }
}

fn text_reply(text: &str) -> AssistantMessage {
    AssistantMessage {
        text: Some(text.to_string()),
        reasoning_content: None,
        tool_calls: Vec::new(),
        usage: Usage::default(),
        stop_reason: StopReason::EndTurn,
    }
}

#[async_trait]
impl LlmProvider for ScriptedProvider {
    async fn complete(&self, _request: &LlmRequest) -> Result<LlmResponse, LlmError> {
        panic!("streaming path should use complete_stream instead of complete");
    }

    async fn complete_stream(
        &self,
        _request: &LlmRequest,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        let index = {
            let mut count = self
                .call_count
                .lock()
                .expect("scripted provider mutex poisoned");
            *count += 1;
            *count - 1
        };
        let message = self
            .script
            .get(index)
            .cloned()
            .expect("scripted provider ran out of responses");
        on_chunk(StreamChunk {
            reset: false,
            delta_text: message.text.clone(),
            delta_reasoning: message.reasoning_content.clone(),
            delta_tool_call: None,
        });

        Ok(LlmResponse {
            message,
            kv_cache_chunk_hashes: vec![],
        })
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }
}

/// Runs the loop over `script`; returns its result, the provider call count
/// and the loop state.
async fn run_script(
    script: Vec<AssistantMessage>,
) -> (Result<LoopRunResult, AgentError>, usize, LoopState) {
    let provider = Arc::new(ScriptedProvider::new(script));
    let call_count = Arc::clone(&provider.call_count);
    let runtime = test_runtime(wrapped(provider));
    let mut loop_state = LoopState::new(uuid::Uuid::new_v4().to_string());
    let result = run_agent_loop(&runtime, &mut loop_state, AgentLoopInput::new("do work")).await;
    let calls = *call_count.lock().expect("scripted provider mutex poisoned");
    (result, calls, loop_state)
}

#[tokio::test]
async fn empty_response_gets_one_nudge_then_recovers() {
    let (result, calls, loop_state) = run_script(vec![
        reasoning_only("Target patch 0001 modifies same", StopReason::EndTurn),
        text_reply("recovered answer"),
    ])
    .await;

    assert_eq!(calls, 2, "the nudge should trigger exactly one retry");
    match result.expect("loop should recover after the nudge") {
        LoopRunResult::Complete(AgentOutcome::Complete { reply, .. }) => {
            assert_eq!(reply, "recovered answer")
        }
        _ => panic!("expected Complete after recovery"),
    }
    assert!(
        loop_state.messages.read().iter().any(|message| {
            message.role == MessageRole::User
                && message
                    .text_content()
                    .is_some_and(|text| text.contains("no text and no tool calls"))
        }),
        "history should contain the nudge reminder"
    );
}

#[tokio::test]
async fn empty_turn_fails_after_one_nudge_unless_content_filtered() {
    for (script, expected, calls) in [
        (
            vec![
                reasoning_only("cut off mid thought", StopReason::EndTurn),
                reasoning_only("still cut off", StopReason::EndTurn),
            ],
            "empty assistant response",
            2,
        ),
        (
            vec![
                reasoning_only("filtered", StopReason::ContentFilter),
                text_reply("must not be requested"),
            ],
            "content filter",
            1,
        ),
    ] {
        let (result, actual_calls, _) = run_script(script).await;
        match result {
            Err(AgentError::LlmProvider(message)) => assert!(
                message.contains(expected),
                "unexpected error message: {message}"
            ),
            Err(other) => panic!("expected LlmProvider error, got {other}"),
            Ok(_) => panic!("loop should fail with: {expected}"),
        }
        assert_eq!(actual_calls, calls, "{expected}");
    }
}

#[tokio::test]
async fn max_tokens_reasoning_only_keeps_budget_exhausted_semantics() {
    let (result, _, loop_state) = run_script(vec![reasoning_only(
        "Reasoning continued until the provider ran out",
        StopReason::MaxTokens,
    )])
    .await;

    match result.expect("max tokens is a soft termination, not an error") {
        LoopRunResult::Complete(AgentOutcome::BudgetExhausted { partial_reply, .. }) => {
            assert_eq!(partial_reply, None)
        }
        _ => panic!("expected BudgetExhausted, got a different outcome"),
    }
    assert!(
        loop_state
            .messages
            .read()
            .iter()
            .any(|message| message.role == MessageRole::Assistant
                && message.reasoning_content.is_some()),
        "reasoning must be preserved in history"
    );
}
