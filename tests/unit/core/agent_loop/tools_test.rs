/// Streams an empty-`call_id` tool call on the first turn, then a plain
/// completion so the loop terminates after the call is executed.
struct EmptyCallIdToolCallProvider {
    capabilities: ProviderCapabilities,
    calls: Arc<StdMutex<usize>>,
}

impl EmptyCallIdToolCallProvider {
    fn new() -> Self {
        Self {
            capabilities: ProviderCapabilities {
                supports_streaming: true,
                supports_tool_calls: true,
                supports_json_mode: false,
                max_context_window: 4096,
                model_name: "empty-call-id-test".to_string(),
            },
            calls: Arc::new(StdMutex::new(0)),
        }
    }
}

#[async_trait]
impl LlmProvider for EmptyCallIdToolCallProvider {
    async fn complete(&self, _request: &LlmRequest) -> Result<LlmResponse, LlmError> {
        panic!("streaming path should use complete_stream instead of complete");
    }

    async fn complete_stream(
        &self,
        _request: &LlmRequest,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        let call_number = {
            let mut calls = self.calls.lock().expect("call counter mutex poisoned");
            *calls += 1;
            *calls
        };

        on_chunk(StreamChunk {
            reset: false,
            delta_text: Some("trying to use a tool".to_string()),
            delta_reasoning: None,
            delta_tool_call: None,
        });

        if call_number >= 2 {
            return Ok(LlmResponse {
                message: AssistantMessage {
                    text: Some("done".to_string()),
                    reasoning_content: None,
                    tool_calls: Vec::new(),
                    usage: Usage {
                        cache_write_tokens: 0,
                        prompt_tokens: 10,
                        completion_tokens: 2,
                        reasoning_tokens: 0,
                        total_tokens: 12,
                        cached_tokens: 0,
                        ..Usage::default()
                    },
                    stop_reason: StopReason::EndTurn,
                },
                kv_cache_chunk_hashes: vec![],
            });
        }

        Ok(LlmResponse {
            message: AssistantMessage {
                text: Some("trying to use a tool".to_string()),
                reasoning_content: None,
                tool_calls: vec![ToolUseBlock {
                    call_id: String::new(),
                    tool_name: "bash".to_string(),
                    input: serde_json::json!({"command": "date"}),
                    arguments_unparsed: false,
                }],
                usage: Usage {
                    cache_write_tokens: 0,
                    prompt_tokens: 10,
                    completion_tokens: 5,
                    reasoning_tokens: 0,
                    total_tokens: 15,
                    cached_tokens: 0,
                    ..Usage::default()
                },
                stop_reason: StopReason::ToolUse,
            },
            kv_cache_chunk_hashes: vec![],
        })
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }
}

#[tokio::test]
async fn run_agent_loop_synthesizes_missing_call_id_and_executes_tool() {
    let provider = wrapped(Arc::new(EmptyCallIdToolCallProvider::new()));
    let runtime = test_runtime(provider);
    let input = AgentLoopInput::new("现在几点")
        .with_agent_id(AgentId("test-agent".to_string()))
        .with_visible_tools(dummy_visible_tools())
        .with_runtime_view(Arc::new(NoopRuntimeView::new()));
    let mut loop_state = LoopState::new(uuid::Uuid::new_v4().to_string());

    let outcome = run_agent_loop(&runtime, &mut loop_state, input)
        .await
        .expect("loop should execute the call after synthesizing its id");

    assert!(matches!(
        outcome,
        LoopRunResult::Complete(AgentOutcome::Complete { .. })
    ));
    // turn 1: synthesize + run the tool; turn 2: model stops and the loop
    // completes without injecting a checklist that could replace the answer.
    assert_eq!(loop_state.turn_count, 2);
    assert_eq!(loop_state.token_usage.prompt_tokens, 20);
    assert_eq!(loop_state.token_usage.completion_tokens, 7);
    assert_eq!(loop_state.token_usage.total_tokens, 27);
    assert_eq!(loop_state.last_token_usage.total_tokens, 12);

    let messages = loop_state.messages.read();
    assert!(
        messages
            .iter()
            .filter_map(ChatMessage::text_content)
            .all(|text| !text.contains("You are about to finish")),
        "completion should not inject a checklist as a new user request"
    );
    let tool_use = messages.iter().find_map(|m| {
        m.blocks.iter().find_map(|b| match b {
            ContentBlock::ToolUse {
                call_id, tool_name, ..
            } => Some((call_id.clone(), tool_name.clone())),
            _ => None,
        })
    });
    assert_eq!(
        tool_use,
        Some(("call_0_0".to_string(), "bash".to_string())),
        "empty call_id should be synthesized to a stable turn-scoped id and preserved"
    );
    let paired = messages.iter().any(|m| {
        matches!(m.role, MessageRole::Tool)
            && m.blocks.iter().any(|b| {
                matches!(
                    b,
                    ContentBlock::ToolResult { call_id, .. } if call_id == "call_0_0"
                )
            })
    });
    assert!(
        paired,
        "synthesized tool_use must pair with a tool_result on the same id"
    );
}

/// Fixture mirroring the provider shape that omits `call_id`s entirely.
fn assistant_with_tool_calls(calls: &[(&str, &str)]) -> AssistantMessage {
    AssistantMessage {
        text: None,
        reasoning_content: None,
        tool_calls: calls
            .iter()
            .map(|(call_id, tool_name)| ToolUseBlock {
                call_id: call_id.to_string(),
                tool_name: tool_name.to_string(),
                input: serde_json::json!({}),
                arguments_unparsed: false,
            })
            .collect(),
        usage: Usage::default(),
        stop_reason: StopReason::ToolUse,
    }
}

#[test]
fn synthesize_missing_call_ids_fills_only_empty_ids_uniquely() {
    let mut msg = assistant_with_tool_calls(&[
        ("", "grep"),          // missing id → synthesized
        ("   ", "bash"),       // whitespace-only id → treated as missing
        ("call_real", "edit"), // provider-supplied id → preserved
    ]);

    synthesize_missing_call_ids(&mut msg, 3);

    assert_eq!(msg.tool_calls[0].call_id, "call_3_0");
    assert_eq!(msg.tool_calls[1].call_id, "call_3_1");
    assert_eq!(msg.tool_calls[2].call_id, "call_real");
    assert!(msg.tool_calls.iter().all(is_valid_tool_call));
    assert_ne!(msg.tool_calls[0].call_id, msg.tool_calls[1].call_id);

    let mut next = assistant_with_tool_calls(&[("", "grep")]);
    synthesize_missing_call_ids(&mut next, 4);
    assert_eq!(next.tool_calls[0].call_id, "call_4_0");
    assert_ne!(next.tool_calls[0].call_id, msg.tool_calls[0].call_id);
}

#[test]
fn synthesize_missing_call_ids_does_not_rescue_empty_tool_name() {
    let mut msg = assistant_with_tool_calls(&[("", "")]);
    synthesize_missing_call_ids(&mut msg, 0);
    assert_eq!(msg.tool_calls[0].call_id, "call_0_0");
    assert!(!is_valid_tool_call(&msg.tool_calls[0]));
}

#[test]
fn unparseable_arguments_mark_the_tool_call_invalid() {
    // 截断的 tool_call 参数会以 `null` 执行，产出误导性的 "expected struct"
    // 失败并掩盖截断，故必须判为无效调用。
    let mut msg = assistant_with_tool_calls(&[("call_cut", "bash")]);
    msg.tool_calls[0].arguments_unparsed = true;
    assert!(!is_valid_tool_call(&msg.tool_calls[0]));
}

#[test]
fn filter_ask_user_question_output_replaces_secret_with_display_value() {
    let input_with_display = json!({
        "answers": [{
            "kind": "text",
            "prompt": "Enter password",
            "value": "real_password_123",
            "display_value": "<SECRET>"
        }]
    })
    .to_string();

    let filtered = filter_ask_user_question_output(&input_with_display);

    let filtered_json: serde_json::Value = serde_json::from_str(&filtered).unwrap();
    assert_eq!(filtered_json["answers"][0]["value"], "<SECRET>");
    assert!(filtered_json["answers"][0].get("display_value").is_none());

    let input_without_display = json!({
        "answers": [{
            "kind": "text",
            "prompt": "Enter name",
            "value": "John"
        }]
    })
    .to_string();

    let filtered2 = filter_ask_user_question_output(&input_without_display);
    let filtered2_json: serde_json::Value = serde_json::from_str(&filtered2).unwrap();
    assert_eq!(filtered2_json["answers"][0]["value"], "John");

    let input_choice = json!({
        "answers": [{
            "kind": "choice",
            "prompt": "Select option",
            "value": "option1"
        }]
    })
    .to_string();

    let filtered3 = filter_ask_user_question_output(&input_choice);
    let filtered3_json: serde_json::Value = serde_json::from_str(&filtered3).unwrap();
    assert_eq!(filtered3_json["answers"][0]["value"], "option1");

    let invalid = "not a json";
    let filtered4 = filter_ask_user_question_output(invalid);
    assert_eq!(filtered4, "not a json");
}

/// A `Tool`-role message carrying a single tool_result block — the input
/// shape both secret-scanning behaviors consume.
fn tool_result_message(call_id: &str, tool_name: &str, output: String) -> ChatMessage {
    ChatMessage {
        role: MessageRole::Tool,
        blocks: vec![ContentBlock::ToolResult {
            call_id: call_id.to_string(),
            tool_name: tool_name.to_string(),
            output,
            is_error: false,
        }],
        message_id: None,
        timestamp_ms: 0,
        api_usage_tokens: None,
        reasoning_content: None,
        estimated_tokens: None,
    }
}

#[test]
fn extract_secrets_from_messages_redacts_sensitive_values() {
    // Only answers carrying display_value (i.e. user-marked is_secret)
    // enter the secrets table.
    let message_with_secret = tool_result_message(
        "call_1",
        "ask_user_question",
        json!({
            "answers": [{
                "kind": "text",
                "prompt": "Password",
                "value": "secret123",
                "display_value": "<SECRET>"
            }]
        })
        .to_string(),
    );

    let message_with_normal_text = tool_result_message(
        "call_2",
        "ask_user_question",
        json!({
            "answers": [{
                "kind": "text",
                "prompt": "Username",
                "value": "john"
            }]
        })
        .to_string(),
    );

    let messages = vec![message_with_secret, message_with_normal_text];
    let secrets = extract_secrets_from_messages(&messages);

    assert_eq!(secrets.len(), 1);
    assert_eq!(secrets[0], "secret123");
    assert!(!secrets.contains(&"john".to_string()));

    let message_multiple = tool_result_message(
        "call_3",
        "ask_user_question",
        json!({
            "answers": [
                {
                    "kind": "text",
                    "prompt": "Username",
                    "value": "admin"
                },
                {
                    "kind": "text",
                    "prompt": "Password",
                    "value": "pass123",
                    "display_value": "<SECRET>"
                }
            ]
        })
        .to_string(),
    );

    let secrets2 = extract_secrets_from_messages(&[message_multiple]);
    assert_eq!(secrets2.len(), 1);
    assert_eq!(secrets2[0], "pass123");
    assert!(!secrets2.contains(&"admin".to_string()));

    // tool_results from tools other than ask_user_question do not
    // contribute secrets.
    let message_other_tool = tool_result_message(
        "call_4",
        "bash",
        "some output with password123".to_string(),
    );

    let secrets3 = extract_secrets_from_messages(&[message_other_tool]);
    assert_eq!(secrets3.len(), 0);
}

#[test]
fn is_parallel_safe_allows_pure_readers_and_serializes_everything_else() {
    // Pure readers (filesystem or network) may run concurrently.
    let reader = EffectProfile {
        reads_filesystem: true,
        writes_filesystem: false,
        network_access: false,
        side_effects: false,
    };
    let network_reader = EffectProfile {
        reads_filesystem: false,
        writes_filesystem: false,
        network_access: true,
        side_effects: false,
    };
    assert!(is_parallel_safe(&reader));
    assert!(is_parallel_safe(&network_reader));

    // Writers, side-effecting tools and interactive prompts must serialize.
    for profile in [
        EffectProfile {
            reads_filesystem: true,
            writes_filesystem: true,
            network_access: false,
            side_effects: false,
        },
        EffectProfile {
            reads_filesystem: true,
            writes_filesystem: true,
            network_access: false,
            side_effects: true,
        },
        EffectProfile {
            reads_filesystem: false,
            writes_filesystem: false,
            network_access: false,
            side_effects: true,
        },
        // an interactive prompt declares no read/network and must serialize
        EffectProfile::default(),
    ] {
        assert!(!is_parallel_safe(&profile));
    }
}

#[tokio::test]
async fn conversational_run_with_visible_tools_completes_in_one_turn() {
    let provider = wrapped(Arc::new(StreamingTestProvider::new()));
    let runtime = test_runtime(provider);
    let input = AgentLoopInput::new("explain how this code works")
        .with_agent_id(AgentId("test-agent".to_string()))
        .with_visible_tools(dummy_visible_tools())
        .with_runtime_view(Arc::new(NoopRuntimeView::new()));
    let mut loop_state = LoopState::new(uuid::Uuid::new_v4().to_string());

    let outcome = run_agent_loop(&runtime, &mut loop_state, input)
        .await
        .expect("conversational loop should complete");

    assert!(matches!(
        outcome,
        LoopRunResult::Complete(AgentOutcome::Complete { .. })
    ));
    assert!(
        !loop_state.tool_executed,
        "no tool ran, so the run is conversational"
    );
    assert_eq!(loop_state.turn_count, 1);
}

struct AlwaysSucceedsExecutor {
    spec: Arc<VisibleToolSpec>,
}

#[async_trait]
impl ToolExecutor for AlwaysSucceedsExecutor {
    fn spec(&self) -> &dyn ToolSpecView {
        self.spec.as_ref()
    }

    async fn invoke(
        &self,
        call: &FinalToolCall,
        _runtime: &dyn RuntimeView,
    ) -> Result<ToolExecutorOutput, ToolExecutionError> {
        Ok(ToolExecutorOutput::Completed {
            raw_outcome: RawToolOutcome::Success {
                output: format!("ran {}", call.call_id),
            },
        })
    }
}

struct SingleToolRegistry {
    spec: Arc<VisibleToolSpec>,
    executor: Arc<dyn ToolExecutor>,
}

impl SingleToolRegistry {
    fn spec() -> Arc<VisibleToolSpec> {
        Arc::new(VisibleToolSpec {
            id: ToolId("tool.peek".to_string()),
            name: ToolName("peek".to_string()),
            description: "Read-only peek".to_string(),
            input_schema: InputSchemaRef {
                schema: serde_json::json!({"type": "object"}),
            },
            output_contract: OutputContract {
                description: "peeked".to_string(),
            },
            effect_profile: EffectProfile {
                reads_filesystem: true,
                writes_filesystem: false,
                network_access: false,
                side_effects: false,
            },
        })
    }

    fn new() -> Self {
        Self::with_executor(|spec| Arc::new(AlwaysSucceedsExecutor { spec }))
    }

    fn with_executor(
        make_executor: impl FnOnce(Arc<VisibleToolSpec>) -> Arc<dyn ToolExecutor>,
    ) -> Self {
        let spec = Self::spec();
        let executor = make_executor(Arc::clone(&spec));
        Self { spec, executor }
    }

    fn visible(&self) -> Vec<Arc<dyn ToolSpecView>> {
        vec![Arc::clone(&self.spec) as Arc<dyn ToolSpecView>]
    }
}

impl ToolRegistry for SingleToolRegistry {
    fn get_executor(&self, id: &ToolId) -> Option<Arc<dyn ToolExecutor>> {
        (id == self.spec.id()).then(|| Arc::clone(&self.executor))
    }

    fn get_spec(&self, id: &ToolId) -> Option<&dyn ToolSpecView> {
        (id == self.spec.id()).then(|| self.spec.as_ref() as &dyn ToolSpecView)
    }

    fn list_specs(&self) -> Vec<&dyn ToolSpecView> {
        vec![self.spec.as_ref()]
    }

    fn filter_for(&self, _agent_id: &AgentId) -> Box<dyn ToolFilter> {
        tool_filter_from_specs(&self.visible(), self)
    }
}

struct TwoToolCallProvider {
    capabilities: ProviderCapabilities,
    calls: Arc<StdMutex<usize>>,
    first_stop: StopReason,
}

impl TwoToolCallProvider {
    fn new() -> Self {
        Self {
            capabilities: ProviderCapabilities {
                supports_streaming: true,
                supports_tool_calls: true,
                supports_json_mode: false,
                max_context_window: 4096,
                model_name: "two-tool-call-test".to_string(),
            },
            calls: Arc::new(StdMutex::new(0)),
            first_stop: StopReason::ToolUse,
        }
    }
}

#[async_trait]
impl LlmProvider for TwoToolCallProvider {
    async fn complete(&self, _request: &LlmRequest) -> Result<LlmResponse, LlmError> {
        panic!("streaming path should use complete_stream instead of complete");
    }

    async fn complete_stream(
        &self,
        _request: &LlmRequest,
        _on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        let call_number = {
            let mut calls = self.calls.lock().expect("call counter mutex poisoned");
            *calls += 1;
            *calls
        };

        if call_number == 1 {
            return Ok(LlmResponse {
                message: AssistantMessage {
                    text: Some("calling tools".to_string()),
                    reasoning_content: None,
                    tool_calls: vec![
                        ToolUseBlock {
                            call_id: "call_a".to_string(),
                            tool_name: "peek".to_string(),
                            input: serde_json::json!({}),
                            arguments_unparsed: false,
                        },
                        ToolUseBlock {
                            call_id: "call_b".to_string(),
                            tool_name: "peek".to_string(),
                            input: serde_json::json!({}),
                            arguments_unparsed: false,
                        },
                    ],
                    usage: Usage {
                        cache_write_tokens: 0,
                        cached_tokens: 0,
                        prompt_tokens: 5,
                        completion_tokens: 3,
                        reasoning_tokens: 0,
                        total_tokens: 8,
                        ..Usage::default()
                    },
                    stop_reason: self.first_stop.clone(),
                },
                kv_cache_chunk_hashes: vec![],
            });
        }

        Ok(LlmResponse {
            message: AssistantMessage {
                text: Some("done".to_string()),
                reasoning_content: None,
                tool_calls: Vec::new(),
                usage: Usage {
                    cache_write_tokens: 0,
                    cached_tokens: 0,
                    prompt_tokens: 5,
                    completion_tokens: 1,
                    reasoning_tokens: 0,
                    total_tokens: 6,
                    ..Usage::default()
                },
                stop_reason: StopReason::EndTurn,
            },
            kv_cache_chunk_hashes: vec![],
        })
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }
}

#[tokio::test]
async fn mid_batch_stop_still_records_every_executed_result() {
    let registry = Arc::new(SingleToolRegistry::new());
    let visible = registry.visible();
    let provider = wrapped(Arc::new(TwoToolCallProvider::new()));
    let runtime = test_runtime_with_registry(provider, 4, registry);
    let input = AgentLoopInput::new("go")
        .with_agent_id(AgentId("test-agent".to_string()))
        .with_visible_tools(visible)
        .with_runtime_view(Arc::new(NoopRuntimeView::new()))
        .with_stop_rules([LoopStopRule::AfterSuccessfulTool {
            tool_name: "peek".to_string(),
        }]);
    let mut loop_state = LoopState::new(uuid::Uuid::new_v4().to_string());

    let outcome = run_agent_loop(&runtime, &mut loop_state, input)
        .await
        .expect("loop should complete via the stop rule");

    assert!(matches!(
        outcome,
        LoopRunResult::Complete(AgentOutcome::Complete { .. })
    ));
    assert_eq!(loop_state.turn_count, 1);

    let messages = loop_state.messages.read();
    let tool_use_ids: Vec<String> = messages
        .iter()
        .flat_map(|m| m.blocks.iter())
        .filter_map(|b| match b {
            ContentBlock::ToolUse { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect();
    let tool_result_ids: Vec<String> = messages
        .iter()
        .flat_map(|m| m.blocks.iter())
        .filter_map(|b| match b {
            ContentBlock::ToolResult { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect();

    assert_eq!(
        tool_use_ids,
        vec!["call_a".to_string(), "call_b".to_string()],
        "both tool calls should be in history"
    );
    assert_eq!(
        tool_result_ids,
        vec!["call_a".to_string(), "call_b".to_string()],
        "every executed tool_use must keep its paired tool_result even when an \
             earlier call in the batch triggered the stop rule"
    );
}

#[tokio::test]
async fn tool_batch_preserves_build_failures_between_successful_calls() {
    let registry = SingleToolRegistry::new();
    let filter = tool_filter_from_specs(&registry.visible(), &registry);
    let runtime = NoopRuntimeView::new();

    for serialize in [false, true] {
        let calls = [("first", "peek"), ("missing", "unknown"), ("last", "peek")]
            .into_iter()
            .map(|(id, name)| {
                tool_exec::build_tool_call(
                    agent_types::tool::RawToolCall {
                        call_id: id.into(),
                        tool_name: name.into(),
                        input: json!({}),
                    },
                    filter.as_ref(),
                )
            })
            .collect();
        let results = tool_exec::execute_tool_batch(calls, &runtime, serialize).await;
        assert_eq!(
            results
                .iter()
                .map(ToolExecutionResult::call_id)
                .collect::<Vec<_>>(),
            ["first", "missing", "last"]
        );
        assert!(matches!(&results[1], ToolExecutionResult::Failed { .. }));
        for (index, expected) in [(0, "ran first"), (2, "ran last")] {
            assert!(matches!(
                &results[index],
                ToolExecutionResult::Completed {
                    raw_outcome: RawToolOutcome::Success { output }, ..
                } if output == expected
            ));
        }
    }
}

/// Blocks until the turn is cancelled, then reports `Cancelled` the same way
/// the MCP executor does. Models a slow tool that observes the turn token.
struct BlockingCancelledExecutor {
    spec: Arc<VisibleToolSpec>,
    started: Arc<std::sync::atomic::AtomicBool>,
    cancel: tokio_util::sync::CancellationToken,
}

#[async_trait]
impl ToolExecutor for BlockingCancelledExecutor {
    fn spec(&self) -> &dyn ToolSpecView {
        self.spec.as_ref()
    }

    async fn invoke(
        &self,
        _call: &FinalToolCall,
        _runtime: &dyn RuntimeView,
    ) -> Result<ToolExecutorOutput, ToolExecutionError> {
        self.started
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.cancel.cancelled().await;
        Err(ToolExecutionError::Cancelled {
            message: "cancelled by test".to_string(),
        })
    }
}

/// Cancelling a turn while tools are running must not persist any tool_result,
/// and must drop the assistant `tool_use` blocks that would otherwise dangle
/// in the transcript (issue #184 review follow-up).
#[tokio::test]
async fn cancelled_tool_batch_leaves_no_tool_results_in_history() {
    let provider = wrapped(Arc::new(TwoToolCallProvider::new()));
    let cancel = tokio_util::sync::CancellationToken::new();
    let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let registry = SingleToolRegistry::with_executor({
        let cancel = cancel.clone();
        let started = Arc::clone(&started);
        move |spec| {
            Arc::new(BlockingCancelledExecutor {
                spec,
                started,
                cancel,
            })
        }
    });
    let visible = registry.visible();
    let runtime = test_runtime_with_registry(provider, 4, Arc::new(registry));
    let mut loop_state =
        LoopState::new_with_cancel(uuid::Uuid::new_v4().to_string(), cancel.clone());

    let loop_task = tokio::spawn(async move {
        run_agent_loop(
            &runtime,
            &mut loop_state,
            AgentLoopInput::new("use the slow tool")
                .with_agent_id(AgentId("test-agent".to_string()))
                .with_visible_tools(visible)
                .with_runtime_view(Arc::new(NoopRuntimeView::new())),
        )
        .await
        .expect("a cancelled run still returns Ok")
    });

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !started.load(std::sync::atomic::Ordering::SeqCst) {
        assert!(
            std::time::Instant::now() < deadline,
            "tool never started"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    cancel.cancel();

    let result = loop_task.await.expect("loop task must not panic");
    let LoopRunResult::Complete(AgentOutcome::Cancelled { messages, .. }) = result else {
        panic!("expected a cancelled outcome");
    };

    assert!(
        !messages
            .iter()
            .any(|message| message.role == MessageRole::Tool),
        "a cancelled turn must not persist tool_result messages: {messages:?}"
    );
    assert!(
        !messages.iter().any(|message| {
            message.role == MessageRole::Assistant
                && message
                    .blocks
                    .iter()
                    .any(|block| matches!(block, ContentBlock::ToolUse { .. }))
        }),
        "a cancelled turn must not leave dangling tool_use blocks: {messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.text_content() == Some("calling tools")),
        "assistant text must survive when its tool_use blocks are dropped"
    );
}

#[tokio::test]
async fn native_turn_reports_provider_budget_exhaustion_without_tools() {
    let registry = Arc::new(SingleToolRegistry::new());
    let input = AgentLoopInput::new("go")
        .with_agent_id(AgentId("test-agent".into()))
        .with_visible_tools(registry.visible())
        .with_runtime_view(Arc::new(NoopRuntimeView::new()));
    let provider = Arc::new(TwoToolCallProvider {
        first_stop: StopReason::MaxTokens,
        ..TwoToolCallProvider::new()
    });
    let runtime = test_runtime_with_registry(wrapped(provider.clone()), 4, registry);
    let mut state = LoopState::new(uuid::Uuid::new_v4().to_string());

    let outcome = run_agent_loop(&runtime, &mut state, input).await.unwrap();
    let LoopRunResult::Complete(AgentOutcome::BudgetExhausted {
        partial_reply,
        messages,
        token_usage,
        turn_count,
        ..
    }) = outcome
    else {
        panic!("provider truncation must exhaust the native turn's budget");
    };
    assert_eq!(partial_reply.as_deref(), Some("calling tools"));
    assert_eq!(token_usage.total_tokens, 8);
    assert_eq!(turn_count, 1);
    assert_eq!(*provider.calls.lock().unwrap(), 1);
    assert_eq!(
        messages.last().unwrap().blocks,
        vec![ContentBlock::Text {
            text: "calling tools".into()
        }]
    );
    assert!(messages
        .iter()
        .flat_map(|message| &message.blocks)
        .all(|block| !matches!(
            block,
            ContentBlock::ToolUse { .. } | ContentBlock::ToolResult { .. }
        )));
}
