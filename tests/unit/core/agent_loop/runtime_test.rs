use agent_types::compression::CompressedView;
use agent_types::tool::ToolExecutionResult;

struct StreamingTestProvider {
    capabilities: ProviderCapabilities,
}

impl StreamingTestProvider {
    fn new() -> Self {
        Self {
            capabilities: ProviderCapabilities {
                supports_streaming: true,
                supports_tool_calls: false,
                supports_json_mode: false,
                max_context_window: 4096,
                model_name: "streaming-test".to_string(),
            },
        }
    }
}

#[async_trait]
impl LlmProvider for StreamingTestProvider {
    async fn complete(&self, _request: &LlmRequest) -> Result<LlmResponse, LlmError> {
        panic!("streaming path should use complete_stream instead of complete");
    }

    async fn complete_stream(
        &self,
        _request: &LlmRequest,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        on_chunk(StreamChunk {
            reset: false,
            delta_text: Some("Hello".to_string()),
            delta_reasoning: None,
            delta_tool_call: None,
        });
        on_chunk(StreamChunk {
            reset: false,
            delta_text: Some(" world".to_string()),
            delta_reasoning: None,
            delta_tool_call: None,
        });

        Ok(LlmResponse {
            message: AssistantMessage {
                text: Some("Hello world".to_string()),
                reasoning_content: None,
                tool_calls: Vec::new(),
                usage: Usage {
                    cache_write_tokens: 0,
                    prompt_tokens: 3,
                    completion_tokens: 2,
                    reasoning_tokens: 0,
                    total_tokens: 5,
                    cached_tokens: 0,
                    ..Usage::default()
                },
                stop_reason: StopReason::EndTurn,
            },
            kv_cache_chunk_hashes: vec!["chunk-a".into(), "chunk-b".into()],
        })
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }
}

struct SequentialUsageProvider {
    capabilities: ProviderCapabilities,
    call_count: Arc<StdMutex<usize>>,
}

impl SequentialUsageProvider {
    fn new(call_count: Arc<StdMutex<usize>>) -> Self {
        Self {
            capabilities: ProviderCapabilities {
                supports_streaming: true,
                supports_tool_calls: false,
                supports_json_mode: false,
                max_context_window: 4096,
                model_name: "sequential-usage-test".to_string(),
            },
            call_count,
        }
    }
}

#[async_trait]
impl LlmProvider for SequentialUsageProvider {
    async fn complete(&self, _request: &LlmRequest) -> Result<LlmResponse, LlmError> {
        panic!("streaming path should use complete_stream instead of complete");
    }

    async fn complete_stream(
        &self,
        _request: &LlmRequest,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        let call_number = {
            let mut count = self
                .call_count
                .lock()
                .expect("provider call count mutex should not be poisoned");
            *count += 1;
            *count
        };

        let (text, usage) = if call_number == 1 {
            (
                "first turn".to_string(),
                Usage {
                    cache_write_tokens: 1,
                    prompt_tokens: 3,
                    completion_tokens: 2,
                    reasoning_tokens: 0,
                    total_tokens: 5,
                    cached_tokens: 1,
                    ..Usage::default()
                },
            )
        } else {
            (
                "second turn".to_string(),
                Usage {
                    cache_write_tokens: 3,
                    prompt_tokens: 7,
                    completion_tokens: 1,
                    reasoning_tokens: 0,
                    total_tokens: 8,
                    cached_tokens: 2,
                    ..Usage::default()
                },
            )
        };

        on_chunk(StreamChunk {
            reset: false,
            delta_text: Some(text.clone()),
            delta_reasoning: None,
            delta_tool_call: None,
        });

        Ok(LlmResponse {
            message: AssistantMessage {
                text: Some(text),
                reasoning_content: None,
                tool_calls: Vec::new(),
                usage,
                stop_reason: StopReason::EndTurn,
            },
            kv_cache_chunk_hashes: vec![],
        })
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }
}

struct FixedPromptBuilder;

#[async_trait]
impl PromptBuilder for FixedPromptBuilder {
    async fn build(&self, input: PromptBuildInput) -> Result<PromptBuildResult, PromptBuildError> {
        Ok(PromptBuildResult {
            request: LlmRequest::new(input.messages),
            estimated_input_tokens: 0,
            request_estimate: RequestEstimate::default(),
            system_parts: Vec::new(),
        })
    }
}

struct FixedBudgetPolicy {
    config: TokenBudgetConfig,
}

impl FixedBudgetPolicy {
    fn new(config: TokenBudgetConfig) -> Self {
        Self { config }
    }
}

impl TokenBudgetPolicy for FixedBudgetPolicy {
    fn total_budget(&self) -> usize {
        self.config.total_budget
    }

    fn reserved_for_output(&self) -> usize {
        self.config.reserved_for_output
    }

    fn reserved_for_system(&self) -> usize {
        self.config.reserved_for_system
    }

    fn hard_limit_ratio(&self) -> f64 {
        self.config.hard_limit_ratio
    }

    fn validate(&self) -> Result<(), BudgetError> {
        Ok(())
    }

    fn available_budget(&self) -> Result<usize, BudgetError> {
        Ok(self
            .config
            .total_budget
            .saturating_sub(self.config.reserved_for_output)
            .saturating_sub(self.config.reserved_for_system))
    }

    fn history_limit(&self) -> Result<usize, BudgetError> {
        self.available_budget()
    }
}

struct VisibleToolSpec {
    id: ToolId,
    name: ToolName,
    description: String,
    input_schema: InputSchemaRef,
    output_contract: OutputContract,
    effect_profile: EffectProfile,
}

impl ToolSpecView for VisibleToolSpec {
    fn id(&self) -> &ToolId {
        &self.id
    }

    fn name(&self) -> &ToolName {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> &InputSchemaRef {
        &self.input_schema
    }

    fn output_contract(&self) -> &OutputContract {
        &self.output_contract
    }

    fn effect_profile(&self) -> &EffectProfile {
        &self.effect_profile
    }
}

fn dummy_visible_tools() -> Vec<Arc<dyn ToolSpecView>> {
    vec![Arc::new(VisibleToolSpec {
        id: ToolId("tool.bash".to_string()),
        name: ToolName("bash".to_string()),
        description: "Execute a shell command".to_string(),
        input_schema: InputSchemaRef {
            schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string" }
                },
                "required": ["command"]
            }),
        },
        output_contract: OutputContract {
            description: "Command output".to_string(),
        },
        effect_profile: EffectProfile {
            reads_filesystem: true,
            writes_filesystem: false,
            network_access: false,
            side_effects: true,
        },
    })]
}

fn test_runtime(provider: Arc<LlmProviderWrapper>) -> AgentRuntime {
    test_runtime_with_max_turns(provider, 4)
}

fn test_runtime_with_max_turns(provider: Arc<LlmProviderWrapper>, max_turns: u32) -> AgentRuntime {
    test_runtime_with_registry(provider, max_turns, Arc::new(EmptyToolRegistry::new()))
}

fn test_runtime_with_registry(
    provider: Arc<LlmProviderWrapper>,
    max_turns: u32,
    tool_registry: Arc<dyn ToolRegistry>,
) -> AgentRuntime {
    let prompt_builder: Arc<dyn PromptBuilder> = Arc::new(FixedPromptBuilder);
    let compression_pipeline: Arc<dyn CompressionPipeline> =
        Arc::new(compact::PassthroughCompressionPipeline::new());
    let skill_registry: Arc<dyn SkillRegistry> = Arc::new(EmptySkillRegistry::new());
    let budget_config = TokenBudgetConfig {
        total_budget: 4096,
        reserved_for_output: 512,
        reserved_for_system: 256,
        hard_limit_ratio: 1.0,
    };
    let budget_policy: Arc<dyn TokenBudgetPolicy> =
        Arc::new(FixedBudgetPolicy::new(budget_config.clone()));

    AgentRuntime::builder()
        .llm_provider(provider)
        .compression_pipeline(compression_pipeline)
        .prompt_builder(prompt_builder)
        .system_prompt("You are a coding agent.")
        .tool_registry(tool_registry)
        .skill_registry(skill_registry)
        .feature_flags(FeatureFlags::default())
        .max_turns(max_turns)
        .token_budget_config(budget_config)
        .token_budget_policy(budget_policy)
        .build()
        .expect("test runtime should build")
}

/// Wraps a raw provider without hooks — the default shape used by the
/// loop-level tests in this module.
fn wrapped(provider: Arc<dyn LlmProvider>) -> Arc<LlmProviderWrapper> {
    Arc::new(LlmProviderWrapper::new(provider, None, None))
}

#[derive(Default)]
struct RecordingLoopEventSink {
    assistant_messages: Mutex<Vec<String>>,
}

impl RecordingLoopEventSink {
    fn take_assistant_messages(&self) -> Vec<String> {
        self.assistant_messages
            .lock()
            .expect("assistant message recorder mutex should not be poisoned")
            .clone()
    }
}

impl LoopEventSink for RecordingLoopEventSink {
    fn on_turn_start(&self, _agent_id: &AgentId, _turn: u32) {}

    fn on_assistant_message(&self, _agent_id: &AgentId, text: &str) {
        self.assistant_messages
            .lock()
            .expect("assistant message recorder mutex should not be poisoned")
            .push(text.to_string());
    }

    fn on_tool_result(&self, _agent_id: &AgentId, _event: &ToolResultEvent) {}

    fn on_loop_end(&self, _agent_id: &AgentId, _summary: &LoopEndSummary) {}
}

#[tokio::test]
async fn run_agent_loop_emits_streaming_assistant_snapshots() {
    let provider = wrapped(Arc::new(StreamingTestProvider::new()));
    let runtime = test_runtime(provider);
    let sink = Arc::new(RecordingLoopEventSink::default());
    let input = AgentLoopInput::new("hello")
        .with_agent_id(AgentId("test-agent".to_string()))
        .with_event_sink(sink.clone());
    let mut loop_state = LoopState::new(uuid::Uuid::new_v4().to_string());

    let outcome = run_agent_loop(&runtime, &mut loop_state, input)
        .await
        .expect("streaming test loop should succeed");

    assert!(matches!(
        outcome,
        LoopRunResult::Complete(AgentOutcome::Complete { .. })
    ));
    // Throttling (STREAM_EMIT_MIN_DELTA_CHARS=32) suppresses in-stream
    // emits for short responses like "Hello world" (11 chars); the
    // post-stream flush emits the final text exactly once.
    let emitted = sink.take_assistant_messages();
    assert!(
        !emitted.is_empty(),
        "sink should receive at least the final flush emit"
    );
    assert_eq!(emitted.last().map(String::as_str), Some("Hello world"));
    assert_eq!(loop_state.token_usage.total_tokens, 5);
    assert_eq!(
        loop_state
            .messages
            .read()
            .last()
            .and_then(ChatMessage::text_content),
        Some("Hello world")
    );
}

#[tokio::test]
async fn run_agent_loop_applies_max_turns_per_run_not_session_total() {
    let provider = wrapped(Arc::new(StreamingTestProvider::new()));
    let runtime = test_runtime_with_max_turns(provider, 2);
    let mut loop_state = LoopState::new(uuid::Uuid::new_v4().to_string());
    loop_state.turn_count = 10;

    let outcome = run_agent_loop(
        &runtime,
        &mut loop_state,
        AgentLoopInput::new("revise plan"),
    )
    .await
    .expect("loop should complete despite prior session turns");

    assert!(matches!(
        outcome,
        LoopRunResult::Complete(AgentOutcome::Complete { .. })
    ));
    assert_eq!(loop_state.turn_count, 11);
}

#[tokio::test]
async fn run_agent_loop_surfaces_max_turns_when_final_turn_yields_text() {
    // Regression: with `max_turns = 1`, `build_messages` withholds tools
    // on turn 1 (the final turn) so the model replies with text only.
    // `decide` must still return `MaxTurnsReached` — not `Complete` — so
    // the `*.Session.lifecycle.state` hook payload carries
    // `outcome = "max_turns_reached"`. Previously the `MaxTurnsReached`
    // branch was only reachable when the assistant emitted tool calls,
    // which the no-tools final turn makes impossible.
    let provider = wrapped(Arc::new(StreamingTestProvider::new()));
    let runtime = test_runtime_with_max_turns(provider, 1);
    let mut loop_state = LoopState::new(uuid::Uuid::new_v4().to_string());

    let outcome = run_agent_loop(&runtime, &mut loop_state, AgentLoopInput::new("hi"))
        .await
        .expect("loop should terminate at max_turns");

    match outcome {
        LoopRunResult::Complete(AgentOutcome::MaxTurnsReached { partial_reply, .. }) => {
            assert_eq!(partial_reply.as_deref(), Some("Hello world"));
            assert_eq!(loop_state.turn_count, 1);
        }
        _ => panic!("expected MaxTurnsReached, got a different outcome"),
    }
}

#[test]
fn loop_stop_rule_matches_only_configured_successful_tool() {
    let provider = wrapped(Arc::new(StreamingTestProvider::new()));
    let runtime = test_runtime(provider);
    let mut loop_state = LoopState::new(uuid::Uuid::new_v4().to_string());
    let input = AgentLoopInput::new("plan").with_stop_rules([LoopStopRule::AfterSuccessfulTool {
        tool_name: "todo_write".to_string(),
    }]);
    let estimator = UnifiedTokenEstimator::new();
    let ctx = loop_context(runtime.snapshot(), &mut loop_state, input, &estimator);
    let result = ToolExecutionResult::Completed {
        final_call: agent_types::tool::FinalToolCall {
            call_id: "call_1".to_string(),
            tool_name: "todo_write".to_string(),
            input: serde_json::json!({}),
            ..Default::default()
        },
        raw_outcome: RawToolOutcome::Success {
            output: "ok".to_string(),
        },
        pre_hook_results: Vec::new(),
        post_hook_results: Vec::new(),
    };
    let failed_result = ToolExecutionResult::Completed {
        final_call: agent_types::tool::FinalToolCall {
            call_id: "call_2".to_string(),
            tool_name: "todo_write".to_string(),
            input: serde_json::json!({}),
            ..Default::default()
        },
        raw_outcome: RawToolOutcome::Error {
            message: "bad input".to_string(),
        },
        pre_hook_results: Vec::new(),
        post_hook_results: Vec::new(),
    };

    assert!(should_stop_after_tool_result(&ctx, &result));
    assert!(!should_stop_after_tool_result(&ctx, &failed_result));
}

#[tokio::test]
async fn run_agent_loop_resets_usage_for_new_user_task() {
    let call_count = Arc::new(StdMutex::new(0));
    let provider = wrapped(Arc::new(SequentialUsageProvider::new(call_count)));
    let runtime = test_runtime(provider);
    let mut loop_state = LoopState::new(uuid::Uuid::new_v4().to_string());

    run_agent_loop(&runtime, &mut loop_state, AgentLoopInput::new("first"))
        .await
        .expect("first loop run should succeed");
    assert_eq!(loop_state.token_usage.prompt_tokens, 3);
    assert_eq!(loop_state.token_usage.completion_tokens, 2);
    assert_eq!(loop_state.token_usage.total_tokens, 5);

    let outcome = run_agent_loop(&runtime, &mut loop_state, AgentLoopInput::new("second"))
        .await
        .expect("second loop run should succeed");

    assert_eq!(loop_state.token_usage.prompt_tokens, 7);
    assert_eq!(loop_state.token_usage.completion_tokens, 1);
    assert_eq!(loop_state.token_usage.total_tokens, 8);

    match outcome {
        LoopRunResult::Complete(AgentOutcome::Complete { token_usage, .. }) => {
            assert_eq!(token_usage.prompt_tokens, 7);
            assert_eq!(token_usage.completion_tokens, 1);
            assert_eq!(token_usage.total_tokens, 8);
            assert_eq!(token_usage.cached_tokens, 2);
            assert_eq!(token_usage.cache_write_tokens, 3);
        }
        _ => panic!("unexpected outcome"),
    }
}

/// A provider that streams a couple of chunks and then never completes —
/// models an LLM response still streaming when Esc arrives. `streamed`
/// flips once the chunks have been delivered so tests can cancel at a
/// deterministic point (after content exists, before the call returns).
struct PendingStreamProvider {
    capabilities: ProviderCapabilities,
    streamed: Arc<std::sync::atomic::AtomicBool>,
}

impl PendingStreamProvider {
    fn new() -> Self {
        Self {
            capabilities: ProviderCapabilities {
                supports_streaming: true,
                supports_tool_calls: false,
                supports_json_mode: false,
                max_context_window: 4096,
                model_name: "pending-stream-test".to_string(),
            },
            streamed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }
}

#[async_trait]
impl LlmProvider for PendingStreamProvider {
    async fn complete(&self, _request: &LlmRequest) -> Result<LlmResponse, LlmError> {
        panic!("streaming path should use complete_stream instead of complete");
    }

    async fn complete_stream(
        &self,
        _request: &LlmRequest,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        on_chunk(StreamChunk {
            reset: false,
            delta_text: Some("Partial answer before ".to_string()),
            delta_reasoning: None,
            delta_tool_call: None,
        });
        on_chunk(StreamChunk {
            reset: false,
            delta_text: Some("Esc was pressed".to_string()),
            delta_reasoning: None,
            delta_tool_call: None,
        });
        self.streamed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // The response never completes: the stream is "still streaming"
        // until the cancel branch of `llm_call` aborts it.
        std::future::pending::<()>().await;
        unreachable!("pending future never resolves")
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }
}

/// Layer-2 regression: cancelling mid-stream must abort the in-flight LLM
/// call (not wait for it to finish naturally), synthesize the partial
/// assistant message from the streamed buffers, and end the run through
/// `ReturnCancelled` with the partial persisted into the message history.
/// Deliberately runs WITHOUT an event sink: `stream_assistant_chunk` must
/// accumulate the streamed buffers regardless, or the partial would be
/// empty for sinkless callers.
#[tokio::test]
async fn cancel_mid_stream_persists_partial_assistant_message() {
    let provider = Arc::new(PendingStreamProvider::new());
    let streamed = Arc::clone(&provider.streamed);
    let runtime = test_runtime(wrapped(provider));
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut loop_state =
        LoopState::new_with_cancel(uuid::Uuid::new_v4().to_string(), cancel.clone());

    let loop_task = tokio::spawn(async move {
        run_agent_loop(&runtime, &mut loop_state, AgentLoopInput::new("hello"))
            .await
            .expect("cancelled loop run should still return Ok")
    });

    // Wait until the stream has actually delivered its chunks, then cancel
    // — the deterministic equivalent of "Esc while tokens are flowing".
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !streamed.load(std::sync::atomic::Ordering::SeqCst) {
        assert!(
            std::time::Instant::now() < deadline,
            "stream never delivered its chunks"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    cancel.cancel();

    let result = loop_task
        .await
        .expect("loop task should not panic after cancellation");

    match result {
        LoopRunResult::Complete(AgentOutcome::Cancelled {
            partial_reply,
            messages,
            ..
        }) => {
            assert_eq!(
                partial_reply.as_deref(),
                Some("Partial answer before Esc was pressed")
            );
            // The partial assistant message must be part of the persisted
            // history (this is what `/save` snapshots after the drain).
            assert!(messages.iter().any(|message| {
                message.role == MessageRole::Assistant
                    && message.text_content() == Some("Partial answer before Esc was pressed")
            }));
            // The user prompt is retained ahead of the partial.
            assert_eq!(
                messages.first().and_then(ChatMessage::text_content),
                Some("hello")
            );
        }
        _ => panic!("expected Cancelled outcome, got a different variant"),
    }
}

/// Layer-2 regression: cancelling before the stream produced any content
/// (Esc before the first token) must behave like the entry-point cancel
/// check — `Cancelled` outcome, no synthesized assistant message, history
/// unchanged.
#[tokio::test]
async fn cancel_before_stream_starts_yields_cancelled_without_partial() {
    let provider = wrapped(Arc::new(StreamingTestProvider::new()));
    let runtime = test_runtime(provider);
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    let mut loop_state = LoopState::new_with_cancel(uuid::Uuid::new_v4().to_string(), cancel);

    let outcome = run_agent_loop(&runtime, &mut loop_state, AgentLoopInput::new("hello"))
        .await
        .expect("pre-cancelled loop run should still return Ok");

    match outcome {
        LoopRunResult::Complete(AgentOutcome::Cancelled {
            partial_reply,
            messages,
            ..
        }) => {
            assert_eq!(partial_reply, None);
            assert!(!messages
                .iter()
                .any(|message| message.role == MessageRole::Assistant));
            assert_eq!(
                messages.last().and_then(ChatMessage::text_content),
                Some("hello")
            );
        }
        _ => panic!("expected Cancelled outcome, got a different variant"),
    }
}

#[tokio::test]
async fn retry_exhaustion_ends_turn_until_new_user_input() {
    struct FailingThenHealthyProvider {
        calls: std::sync::atomic::AtomicUsize,
        healthy: StreamingTestProvider,
    }
    #[async_trait]
    impl LlmProvider for FailingThenHealthyProvider {
        async fn complete(&self, _: &LlmRequest) -> Result<LlmResponse, LlmError> {
            unreachable!()
        }
        async fn complete_stream(
            &self,
            request: &LlmRequest,
            on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
        ) -> Result<LlmResponse, LlmError> {
            if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 4 {
                return Err(LlmError::Timeout);
            }
            self.healthy.complete_stream(request, on_chunk).await
        }
        fn capabilities(&self) -> &ProviderCapabilities {
            self.healthy.capabilities()
        }
    }
    let raw = Arc::new(FailingThenHealthyProvider {
        calls: std::sync::atomic::AtomicUsize::new(0),
        healthy: StreamingTestProvider::new(),
    });
    let runtime = test_runtime(wrapped(raw.clone()));
    let mut state = LoopState::new(uuid::Uuid::new_v4().to_string());
    let error = run_agent_loop(&runtime, &mut state, AgentLoopInput::new("first"))
        .await
        .err()
        .expect("turn must fail");
    assert!(error.to_string().contains("4 attempts"));
    assert_eq!(raw.calls.load(std::sync::atomic::Ordering::SeqCst), 4);
    run_agent_loop(&runtime, &mut state, AgentLoopInput::new("try again"))
        .await
        .unwrap();
    assert_eq!(raw.calls.load(std::sync::atomic::Ordering::SeqCst), 5);
}

fn long_tool_history(estimator: &UnifiedTokenEstimator) -> Vec<ChatMessage> {
    (0..6)
        .map(|i| {
            let mut message = ChatMessage::new(
                MessageRole::Tool,
                vec![ContentBlock::ToolResult {
                    call_id: format!("call-{i}"),
                    tool_name: "read".into(),
                    output: "x".repeat(20_000),
                    is_error: false,
                }],
                Some(format!("m{i}")),
                0,
                None,
            );
            estimator.update_message_cache(&mut message);
            message
        })
        .collect()
}

/// Builds the `LoopContext` shape shared by the budget/compression tests
/// (turn 1 plus the given input).
/// 关闭形态视图：这些测试不触发 L2 发现（门控失败即对匹配器零调用）。
fn loop_context<'a>(
    snapshot: RuntimeSnapshot,
    state: &'a mut LoopState,
    input: AgentLoopInput,
    estimator: &'a UnifiedTokenEstimator,
) -> LoopContext<'a> {
    LoopContext {
        snapshot,
        state,
        input,
        turn: TurnState::new(1),
        estimator,
        skill_discovery: SkillDiscoveryView::new(
            &FeatureFlags {
                skill_discovery: false,
                ..FeatureFlags::default()
            },
            agent_contracts::skill::matching::empty_skill_matcher(),
        ),
    }
}

#[tokio::test]
async fn completed_request_releases_prompt_but_keeps_input_estimate() {
    let runtime = test_runtime(wrapped(Arc::new(StreamingTestProvider::new())));
    let estimator = UnifiedTokenEstimator::new();
    let mut state = LoopState::new("request-release".into());
    state.messages.write().push(ChatMessage::user("task"));
    let mut snapshot = runtime.snapshot();
    snapshot.feature_flags.kvcache_enabled = true;
    let mut ctx = loop_context(
        snapshot,
        &mut state,
        AgentLoopInput::new("task"),
        &estimator,
    );
    build_messages(&mut ctx).await.unwrap();
    let estimate = ctx
        .turn
        .build_messages_output
        .as_ref()
        .unwrap()
        .estimated_input_tokens;
    assert!(estimate > 0);
    llm_call_with_recovery(&mut ctx).await.unwrap();
    assert!(ctx.turn.build_messages_output.is_none());
    assert_eq!(ctx.turn.estimated_input_tokens, estimate);
    assert_eq!(ctx.state.messages.read().len(), 1);
    assert_eq!(
        serde_json::to_value(&ctx.state.kv_cache_map).unwrap(),
        json!({"chunk-a": "", "chunk-b": ""})
    );
}

#[test]
fn compression_trigger_as_str() {
    assert_eq!(CompressionTrigger::Automatic.as_str(), "automatic");
    assert_eq!(
        CompressionTrigger::ContextLimitRetry.as_str(),
        "context_limit_retry"
    );
    assert_eq!(
        CompressionTrigger::PreCheckExceeded.as_str(),
        "pre_check_exceeded"
    );
}

#[test]
fn compression_trigger_is_forced() {
    assert!(!CompressionTrigger::Automatic.is_forced());
    assert!(CompressionTrigger::ContextLimitRetry.is_forced());
    assert!(CompressionTrigger::PreCheckExceeded.is_forced());
}

#[test]
fn request_level_analysis_counts_system_and_tools() {
    let provider = wrapped(Arc::new(StreamingTestProvider::new()));
    let mut snapshot = test_runtime(provider.clone()).snapshot();
    snapshot.compression_pipeline = compact::build_context_manager(None, provider).unwrap();
    let budget = TokenBudgetConfig {
        total_budget: 8_000,
        reserved_for_output: 512,
        reserved_for_system: 256,
        hard_limit_ratio: 1.0,
    };
    snapshot.token_budget_policy = Arc::new(FixedBudgetPolicy::new(budget));
    let history = vec![ChatMessage::user("hello")];

    let history_only = snapshot
        .compression_pipeline
        .analyze(&history, &*snapshot.token_budget_policy);
    let with_fixed = snapshot.compression_pipeline.analyze_request(
        &RequestEstimate {
            system_tokens: 6_000,
            tools_tokens: 500,
            history_tokens: history_only.history_tokens,
        },
        &*snapshot.token_budget_policy,
    );

    assert!(
        !history_only.needs_compression(),
        "the history alone must stay below the threshold"
    );
    assert!(
        with_fixed.needs_compression(),
        "system + tools must count against the same budget the pre-check uses"
    );
    assert_eq!(with_fixed.fixed_tokens, 6_500);
    assert_eq!(
        with_fixed.estimated_tokens,
        with_fixed.history_tokens + 6_500
    );
}

#[test]
fn calibration_anchor_only_scales_estimates_up() {
    let estimate = RequestEstimate {
        system_tokens: 100,
        tools_tokens: 50,
        history_tokens: 1_000,
    };
    let anchor = |real_prompt_tokens| {
        Some(TokenCalibration {
            real_prompt_tokens,
            estimated_input_tokens: 1_150,
        })
    };

    assert_eq!(
        calibrated_estimate(None, estimate),
        (estimate, EstimateSource::Estimate, 1.0)
    );
    assert_eq!(
        calibrated_estimate(anchor(2_300), estimate),
        (estimate.scaled(2.0), EstimateSource::Mixed, 2.0)
    );
    assert_eq!(
        calibrated_estimate(anchor(500), estimate),
        (estimate, EstimateSource::Real, 1.0),
        "a real usage below the estimate is not a discount"
    );
    for factor in [1.0, 0.5, f64::NAN] {
        assert_eq!(estimate.scaled(factor), estimate);
    }
}

#[test]
fn pruning_invalidates_cached_message_estimates_and_is_idempotent() {
    let estimator = UnifiedTokenEstimator::new();
    let mut messages = long_tool_history(&estimator);
    let before = estimator.estimate_messages_tokens(&messages);
    prune_stale_tool_output(&mut messages);
    for message in &mut messages {
        estimator.update_message_cache(message);
    }
    let after = estimator.estimate_messages_tokens(&messages);
    assert!(
        after < before,
        "pruned messages must not retain their old token counts"
    );
    let pruned = messages.clone();
    prune_stale_tool_output(&mut messages);
    for message in &mut messages {
        estimator.update_message_cache(message);
    }
    assert_eq!(messages, pruned);
    assert_eq!(estimator.estimate_messages_tokens(&messages), after);
}

struct CompactSummaryProvider {
    caps: ProviderCapabilities,
    truncate: bool,
    calls: StdMutex<usize>,
}

impl CompactSummaryProvider {
    fn new(truncate: bool) -> Self {
        Self {
            caps: ProviderCapabilities {
                supports_json_mode: true,
                max_context_window: 20_000,
                model_name: "summary-model".into(),
                ..StreamingTestProvider::new().capabilities
            },
            truncate,
            calls: StdMutex::new(0),
        }
    }
}

#[async_trait]
impl LlmProvider for CompactSummaryProvider {
    async fn complete(&self, _: &LlmRequest) -> Result<LlmResponse, LlmError> {
        panic!("summary completion is streaming")
    }
    async fn complete_stream(
        &self,
        request: &LlmRequest,
        _: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        assert!(matches!(
            request.response_format,
            agent_types::ResponseFormat::JsonObject
        ));
        assert_eq!(request.max_tokens, Some(4096));
        *self.calls.lock().unwrap() += 1;
        let (stop_reason, text) = if self.truncate {
            (StopReason::MaxTokens, r#"{"previous_context":["private"#)
        } else {
            (
                StopReason::EndTurn,
                r#"{"previous_context":[],"new_context":["Retain the task and tool outcomes."]}"#,
            )
        };
        Ok(LlmResponse {
            message: AssistantMessage {
                text: Some(text.into()),
                reasoning_content: None,
                tool_calls: vec![],
                usage: Default::default(),
                stop_reason,
            },
            kv_cache_chunk_hashes: vec![],
        })
    }
    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }
}

/// A snapshot whose real `ContextManager` runs against `total_budget`.
fn compression_snapshot(provider: Arc<LlmProviderWrapper>, total_budget: usize) -> RuntimeSnapshot {
    let mut snapshot = test_runtime(provider.clone()).snapshot();
    snapshot.compression_pipeline = compact::build_context_manager(None, provider).unwrap();
    let budget = TokenBudgetConfig {
        total_budget,
        reserved_for_output: 512,
        reserved_for_system: 256,
        hard_limit_ratio: 1.0,
    };
    snapshot.token_budget_config = budget.clone();
    snapshot.token_budget_policy = Arc::new(FixedBudgetPolicy::new(budget));
    snapshot
}

fn request_estimate_for(
    ctx: &LoopContext<'_>,
    estimator: &UnifiedTokenEstimator,
) -> RequestEstimate {
    RequestEstimate {
        system_tokens: estimator.estimate_text_tokens(ctx.snapshot.system_prompt.as_ref()),
        history_tokens: estimator.estimate_messages_tokens(&ctx.state.messages.read()),
        ..RequestEstimate::default()
    }
}

/// A real `ContextManager` over 8 user messages of `size` chars, with a
/// failing summary.
fn failing_summary_context<'a>(
    state: &'a mut LoopState,
    estimator: &'a UnifiedTokenEstimator,
    size: usize,
) -> (Arc<CompactSummaryProvider>, LoopContext<'a>) {
    let model = Arc::new(CompactSummaryProvider::new(true));
    *state.messages.write() = vec![ChatMessage::user("x".repeat(size)); 8];
    state.compression_meta.compact_summary = Some("previous".into());
    let ctx = loop_context(
        compression_snapshot(wrapped(model.clone()), 20_000),
        state,
        AgentLoopInput::new("next"),
        estimator,
    );
    (model, ctx)
}

#[tokio::test]
async fn a_failed_summary_degrades_instead_of_failing_the_turn() {
    let estimator = UnifiedTokenEstimator::new();
    // 8 x 3004 tokens against a 19.5k input budget: Blocking, unsendable.
    for trigger in [
        CompressionTrigger::Automatic,
        CompressionTrigger::PreCheckExceeded,
        CompressionTrigger::ContextLimitRetry,
    ] {
        let mut state = LoopState::new("history".into());
        let (model, mut ctx) = failing_summary_context(&mut state, &estimator, 12_000);

        let compacted = compress(&mut ctx, trigger)
            .await
            .expect("a summary failure must not fail a pass whose request cannot be sent as-is");
        assert!(compacted, "{} must rewrite history", trigger.as_str());
        assert!(ctx.turn.compacted_this_turn);

        let summary = ctx
            .state
            .compression_meta
            .compact_summary
            .clone()
            .expect("a degraded pass keeps a summary");
        // The previous summary text survives the dropped window.
        assert!(summary.contains("previous"), "{summary}");
        assert!(
            summary.contains("No model summary was generated"),
            "{summary}"
        );
        assert!(!summary.contains("private"), "{summary}");
        // The model sees the same text.
        assert!(ctx
            .state
            .messages
            .read()
            .iter()
            .flat_map(|message| &message.blocks)
            .any(|block| matches!(block, ContentBlock::Text { text }
                if text.starts_with("auto_compact:\n")
                    && text.contains("No model summary was generated"))));

        // The turn keeps running: the pre-check no longer hard-fails.
        ctx.turn.request_estimate = Some(request_estimate_for(&ctx, &estimator));
        pre_check_token_budget(&mut ctx)
            .await
            .expect("the pre-check must not hard-fail on a summary error");
        assert_eq!(
            *model.calls.lock().unwrap(),
            2,
            "the summary was attempted once"
        );
    }
}

/// Degrading would drop history for nothing, so the failure surfaces.
#[tokio::test]
async fn a_failed_summary_defers_only_when_the_request_still_fits() {
    let estimator = UnifiedTokenEstimator::new();
    let mut state = LoopState::new("history".into());
    // 8 x 2004 tokens: AutoCompact inside a 19.5k input budget, still sendable.
    let (model, mut ctx) = failing_summary_context(&mut state, &estimator, 8_000);
    let original = ctx.state.messages.read().clone();
    let meta = ctx.state.compression_meta.clone();

    let compacted = compress(&mut ctx, CompressionTrigger::Automatic)
        .await
        .expect("a sendable turn defers its failed compression");
    assert!(!compacted);
    assert_eq!(*ctx.state.messages.read(), original);
    assert_eq!(ctx.state.compression_meta, meta);
    assert_eq!(*model.calls.lock().unwrap(), 2);

    ctx.turn.request_estimate = Some(request_estimate_for(&ctx, &estimator));
    pre_check_token_budget(&mut ctx)
        .await
        .expect("a sendable turn continues with unchanged history");
    assert_eq!(*ctx.state.messages.read(), original);
    assert_eq!(ctx.state.compression_meta, meta);
}

#[tokio::test]
async fn real_summary_compaction_keeps_format_and_refreshes_retained_caches() {
    let provider = wrapped(Arc::new(CompactSummaryProvider::new(false)));
    let snapshot = compression_snapshot(provider, 20_000);
    let estimator = UnifiedTokenEstimator::new();
    let mut state = LoopState::new("summary-session".into());
    let mut messages = vec![ChatMessage::user("original task")];
    for i in 0..4 {
        let mut message = ChatMessage::text(MessageRole::Assistant, "earlier findings", 0);
        message.message_id = Some(format!("history-{i}"));
        estimator.update_message_cache(&mut message);
        messages.push(message);
    }
    messages.extend(long_tool_history(&estimator));
    let original_count = messages.len();
    *state.messages.write() = messages;
    let shared_history = state.messages_arc();
    let mut ctx = loop_context(
        snapshot,
        &mut state,
        AgentLoopInput::new("task"),
        &estimator,
    );
    compress(&mut ctx, CompressionTrigger::Automatic)
        .await
        .unwrap();
    let history = shared_history.read();
    assert!(history.len() < original_count);
    assert!(ctx
        .state
        .compression_meta
        .compact_summary
        .as_ref()
        .expect("summary must trigger")
        .starts_with("Conversation summary:\n"));
    assert!(history.iter().any(|message| message.blocks.iter().any(
        |block| matches!(block, ContentBlock::Text { text }
            if text.starts_with("auto_compact:\n") && text.contains("- Framework note:"))
    )));
    let outputs = history
        .iter()
        .flat_map(|message| &message.blocks)
        .filter_map(|block| {
            if let ContentBlock::ToolResult {
                call_id, output, ..
            } = block
            {
                Some((call_id.as_str(), output.as_str()))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(outputs.len(), 5, "summary must retain the tool-output tail");
    for (index, (call_id, output)) in outputs.iter().enumerate() {
        assert_eq!(*call_id, format!("call-{}", index + 1));
        if index < 3 {
            assert_eq!(*output, "[older tool output pruned to save context — re-run the tool or read the file if you still need it]");
        } else {
            assert_eq!(*output, "x".repeat(20_000));
        }
    }
    for message in history.iter() {
        let mut uncached = message.clone();
        uncached.estimated_tokens = None;
        assert_eq!(
            message.estimated_tokens,
            Some(estimator.estimate_message_tokens(&uncached))
        );
    }
}

struct BookkeepingOnlyPipeline;

fn bookkeeping_analysis(estimate: RequestEstimate) -> agent_types::compression::ContextAnalysis {
    let estimated = estimate.total_tokens();
    agent_types::compression::ContextAnalysis {
        severity: agent_types::compression::ContextSeverity::Normal,
        estimated_tokens: estimated,
        should_compact: false,
        available_tokens: 100_000,
        usage_ratio: estimated as f64 / 100_000.0,
        history_tokens: estimate.history_tokens,
        fixed_tokens: estimate.fixed_tokens(),
        input_budget: 100_000,
        estimate_source: EstimateSource::Estimate,
        calibration_factor: 1.0,
    }
}

#[async_trait]
impl CompressionPipeline for BookkeepingOnlyPipeline {
    fn analyze(
        &self,
        messages: &[ChatMessage],
        _: &dyn TokenBudgetPolicy,
    ) -> agent_types::compression::ContextAnalysis {
        bookkeeping_analysis(RequestEstimate {
            history_tokens: UnifiedTokenEstimator::new().estimate_messages_tokens(messages),
            ..RequestEstimate::default()
        })
    }

    fn analyze_request(
        &self,
        estimate: &RequestEstimate,
        _: &dyn TokenBudgetPolicy,
    ) -> agent_types::compression::ContextAnalysis {
        bookkeeping_analysis(*estimate)
    }

    async fn compress(
        &self,
        messages: &[ChatMessage],
        _: &dyn TokenBudgetPolicy,
        meta: &agent_types::compression::CompressionMeta,
        _force: bool,
        _request: Option<&RequestTokenCaliber>,
    ) -> Result<CompressedView, agent_contracts::CompressionError> {
        let mut messages = messages.to_vec();
        for message in &mut messages {
            message.estimated_tokens = None;
            message.api_usage_tokens = Some(17);
            message.timestamp_ms += 1;
            message.message_id = Some("refreshed-local-id".into());
        }
        Ok(CompressedView {
            messages,
            removed_count: 0,
            summary: None,
            updated_meta: meta.clone(),
            estimated_tokens: 0,
        })
    }
}

#[tokio::test]
async fn forced_compression_preserves_tool_output_after_bookkeeping_changes() {
    let provider = wrapped(Arc::new(StreamingTestProvider::new()));
    let runtime = test_runtime(provider);
    let mut snapshot = runtime.snapshot();
    snapshot.compression_pipeline = Arc::new(BookkeepingOnlyPipeline);
    let estimator = UnifiedTokenEstimator::new();
    let original = long_tool_history(&estimator);
    let mut state = LoopState::new("bookkeeping-session".into());
    *state.messages.write() = original.clone();
    let mut ctx = loop_context(
        snapshot,
        &mut state,
        AgentLoopInput::new("task"),
        &estimator,
    );
    compress(&mut ctx, CompressionTrigger::PreCheckExceeded)
        .await
        .unwrap();
    let messages = ctx.state.messages.read();
    assert_eq!(messages.len(), original.len());
    for (message, before) in messages.iter().zip(&original) {
        assert_eq!(message.role, before.role);
        assert_eq!(
            message.blocks, before.blocks,
            "bookkeeping must not trigger pruning"
        );
        assert_eq!(message.reasoning_content, before.reasoning_content);
        assert_ne!(message.message_id, before.message_id);
        assert_ne!(message.timestamp_ms, before.timestamp_ms);
        assert_eq!(message.api_usage_tokens, Some(17));
        assert_eq!(message.estimated_tokens, before.estimated_tokens);
    }
}
