use super::config::LlmProviderConfig;
use super::create::create_llm_provider;

mod model_entry_tests {
    use super::super::config::LlmModelEntry;

    #[test]
    fn model_entry_parses_full_and_partial_forms() {
        let full: LlmModelEntry = toml::from_str(
            r#"
            provider = "zai"
            model = "glm-5"
            api_base = "https://open.bigmodel.cn/api/paas/v4"
            api_key_env = "ZHIPU_API_KEY"
            "#,
        )
        .expect("full entry should parse");
        assert_eq!(full.provider, "zai");
        assert_eq!(full.model, "glm-5");
        assert_eq!(
            full.api_base.as_deref(),
            Some("https://open.bigmodel.cn/api/paas/v4")
        );
        assert_eq!(full.api_key_env.as_deref(), Some("ZHIPU_API_KEY"));

        let minimal: LlmModelEntry = toml::from_str(
            r#"
            provider = "deepseek"
            model = "deepseek-chat"
            "#,
        )
        .expect("minimal entry should parse");
        assert_eq!(minimal.provider, "deepseek");
        assert_eq!(minimal.model, "deepseek-chat");
        assert_eq!(minimal.api_base, None);
        assert_eq!(minimal.api_key_env, None);
        assert!(minimal.request_headers.is_empty());
    }

    #[test]
    fn model_entry_missing_required_keys_is_a_hard_error() {
        for broken in [
            "model = \"glm-5\"",               // missing provider
            "provider = \"zai\"",              // missing model
            "api_key_env = \"ZHIPU_API_KEY\"", // missing both
        ] {
            let result = toml::from_str::<LlmModelEntry>(broken);
            assert!(
                result.is_err(),
                "entry without required keys must not deserialize silently: {broken:?}"
            );
        }
    }

    #[test]
    fn model_entry_round_trips_through_toml() {
        let entry = LlmModelEntry {
            provider: "openai-compatible".to_string(),
            model: "qwen3.7-plus".to_string(),
            api_base: Some("https://example.com/compatible-mode/v1".to_string()),
            api_key_env: Some("QWEN_API_KEY".to_string()),
            request_headers: crate::RequestHeadersConfig {
                request_header: Some(
                    [("X-Gateway-Auth".to_string(), "alpha".to_string())]
                        .into_iter()
                        .collect(),
                ),
                request_header_env: None,
            },
        };
        let serialized = toml::to_string_pretty(&entry).expect("serialize entry");
        let restored: LlmModelEntry = toml::from_str(&serialized).expect("round-trip should parse");
        assert_eq!(restored, entry);

        let minimal = LlmModelEntry {
            provider: "deepseek".to_string(),
            model: "deepseek-chat".to_string(),
            api_base: None,
            api_key_env: None,
            request_headers: crate::RequestHeadersConfig::default(),
        };
        let serialized = toml::to_string_pretty(&minimal).expect("serialize minimal entry");
        // Optional keys are omitted, not placeholders.
        assert!(!serialized.contains("api_base"));
        assert!(!serialized.contains("api_key_env"));
        assert!(!serialized.contains("request_header"));
    }

    #[test]
    fn models_array_parses_inside_section_with_flattened_fields() {
        use serde::Deserialize;

        #[derive(Debug, Deserialize)]
        struct Section {
            #[serde(default)]
            models: Vec<LlmModelEntry>,
            #[serde(flatten)]
            request_headers: crate::RequestHeadersConfig,
        }

        let section: Section = toml::from_str(
            r#"
            [[models]]
            provider = "zai"
            model = "glm-5"
            api_key_env = "ZHIPU_API_KEY"

            [[models]]
            provider = "deepseek"
            model = "deepseek-chat"
            api_base = "https://api.deepseek.com/v1"

            [models.request_header]
            X-Gateway-Auth = "alpha"
            "#,
        )
        .expect("section should parse");
        assert_eq!(section.models.len(), 2);
        assert_eq!(section.models[0].provider, "zai");
        assert_eq!(section.models[1].provider, "deepseek");
        // The header table attaches to the most recent entry, not the
        // section-level flatten slot.
        assert!(section.request_headers.is_empty());
        assert_eq!(
            section.models[1]
                .request_headers
                .request_header
                .as_ref()
                .and_then(|map| map.get("X-Gateway-Auth").map(String::as_str)),
            Some("alpha")
        );
        assert!(section.models[0].request_headers.is_empty());
    }
}

#[test]
fn config_builder_sets_provider_key_and_model() {
    let config = LlmProviderConfig::new("openai", "gpt-4o").with_api_key("test-key");
    assert_eq!(config.provider, "openai");
    assert_eq!(config.api_key, Some("test-key".into()));
    assert_eq!(config.model, "gpt-4o");
}

#[test]
fn unknown_provider_is_rejected() {
    let config = LlmProviderConfig::new("unknown", "some-model");
    let result = create_llm_provider(&config, None, None);
    assert!(result.is_err());
}

#[test]
fn missing_api_key_is_rejected() {
    temp_env::with_var_unset("OPENAI_API_KEY", || {
        let config = LlmProviderConfig::new("openai", "gpt-4o");
        let result = create_llm_provider(&config, None, None);
        assert!(result.is_err());
    });
}

#[test]
fn ollama_requires_no_api_key() {
    let config = LlmProviderConfig::new("ollama", "llama3");
    let result = create_llm_provider(&config, None, None);
    assert!(result.is_ok());
}

#[test]
fn openai_compatible_requires_api_base() {
    let config =
        LlmProviderConfig::new("openai-compatible", "custom-model").with_api_key("test-key");
    let result = create_llm_provider(&config, None, None);
    assert!(result.is_err());
    match result {
        Err(error) => assert!(error.to_string().contains("API base required")),
        Ok(_) => panic!("expected missing api_base to fail"),
    }
}

// ── LlmProviderWrapper hook integration tests ────────────────────────────────

mod wrapper_tests {
    use std::any::Any;
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use agent_contracts::hook::{Hooker, HookerRegistry};
    use agent_contracts::runtime::runtime_view::RuntimeView;
    use agent_contracts::{LlmProvider, ProviderCapabilities};
    use agent_types::common::HookerId;
    use agent_types::hook::{HookInvokeError, HookInvokeInput, HookInvokeOutput, HookPointId};
    use agent_types::llm::{
        AssistantMessage, ChatMessage, ContentBlock, ErrorLlmHookResult, LlmError, LlmRequest,
        LlmResponse, MessageRole, PostLlmHookResult, PreLlmHookResult, ReasoningEffort, StopReason,
        StreamChunk, Usage,
    };
    use async_trait::async_trait;

    use super::super::wrapper::LlmProviderWrapper;

    // ── test data builders ───────────────────────────────────────────────────

    fn make_request(msg: &str) -> LlmRequest {
        LlmRequest {
            messages: vec![ChatMessage {
                role: MessageRole::User,
                blocks: vec![ContentBlock::Text {
                    text: msg.to_string(),
                }],
                message_id: None,
                timestamp_ms: 0,
                api_usage_tokens: None,
                reasoning_content: None,
                estimated_tokens: None,
            }],
            tools: vec![],
            tool_choice: Default::default(),
            max_tokens: None,
            temperature: None,
            response_format: Default::default(),
            reasoning_effort: ReasoningEffort::Off,
        }
    }

    fn make_response(text: &str) -> LlmResponse {
        LlmResponse {
            message: AssistantMessage {
                text: Some(text.to_string()),
                reasoning_content: None,
                tool_calls: vec![],
                usage: Usage {
                    cache_write_tokens: 0,
                    prompt_tokens: 10,
                    completion_tokens: 5,
                    reasoning_tokens: 0,
                    total_tokens: 15,
                    cached_tokens: 0,
                    ..Usage::default()
                },
                stop_reason: StopReason::EndTurn,
            },
            kv_cache_chunk_hashes: vec![],
        }
    }

    fn default_caps() -> ProviderCapabilities {
        ProviderCapabilities {
            supports_streaming: true,
            supports_tool_calls: false,
            supports_json_mode: false,
            max_context_window: 4096,
            model_name: "test-model".to_string(),
        }
    }

    fn extract_text(request: &LlmRequest) -> &str {
        match &request.messages[0].blocks[0] {
            ContentBlock::Text { text } => text.as_str(),
            other => panic!("expected Text block, got {:?}", other),
        }
    }

    // ── mock LLM provider ────────────────────────────────────────────────────

    struct MockLlmProvider {
        captured: Mutex<Option<LlmRequest>>,
        result: Result<LlmResponse, LlmError>,
        caps: ProviderCapabilities,
    }

    impl MockLlmProvider {
        fn ok(resp: LlmResponse) -> Arc<Self> {
            Arc::new(Self {
                captured: Mutex::new(None),
                result: Ok(resp),
                caps: default_caps(),
            })
        }

        fn err(e: LlmError) -> Arc<Self> {
            Arc::new(Self {
                captured: Mutex::new(None),
                result: Err(e),
                caps: default_caps(),
            })
        }

        fn last_request(&self) -> Option<LlmRequest> {
            self.captured.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl LlmProvider for MockLlmProvider {
        async fn complete(&self, request: &LlmRequest) -> Result<LlmResponse, LlmError> {
            *self.captured.lock().unwrap() = Some(request.clone());
            self.result.clone()
        }

        async fn complete_stream(
            &self,
            request: &LlmRequest,
            _on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
        ) -> Result<LlmResponse, LlmError> {
            *self.captured.lock().unwrap() = Some(request.clone());
            self.result.clone()
        }

        fn capabilities(&self) -> &ProviderCapabilities {
            &self.caps
        }
    }

    struct SequencedMockLlmProvider {
        captured: Mutex<Vec<LlmRequest>>,
        results: Mutex<Vec<Result<LlmResponse, LlmError>>>,
        call_count: AtomicUsize,
        caps: ProviderCapabilities,
    }

    impl SequencedMockLlmProvider {
        fn new(results: Vec<Result<LlmResponse, LlmError>>) -> Arc<Self> {
            Arc::new(Self {
                captured: Mutex::new(Vec::new()),
                results: Mutex::new(results),
                call_count: AtomicUsize::new(0),
                caps: default_caps(),
            })
        }

        fn call_count(&self) -> usize {
            self.call_count.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl LlmProvider for SequencedMockLlmProvider {
        async fn complete(&self, request: &LlmRequest) -> Result<LlmResponse, LlmError> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            self.captured.lock().unwrap().push(request.clone());
            self.results.lock().unwrap().remove(0)
        }

        async fn complete_stream(
            &self,
            request: &LlmRequest,
            _on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
        ) -> Result<LlmResponse, LlmError> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            self.captured.lock().unwrap().push(request.clone());
            self.results.lock().unwrap().remove(0)
        }

        fn capabilities(&self) -> &ProviderCapabilities {
            &self.caps
        }
    }

    /// Every call never returns, so only a wrapper deadline or cancellation ends it.
    struct StalledProvider(ProviderCapabilities);

    #[async_trait]
    impl LlmProvider for StalledProvider {
        async fn complete(&self, _: &LlmRequest) -> Result<LlmResponse, LlmError> {
            std::future::pending().await
        }

        async fn complete_stream(
            &self,
            _: &LlmRequest,
            _: &(dyn Fn(StreamChunk) + Send + Sync),
        ) -> Result<LlmResponse, LlmError> {
            std::future::pending().await
        }

        fn capabilities(&self) -> &ProviderCapabilities {
            &self.0
        }
    }

    /// A provider whose `complete_stream` records the request and then emits
    /// nothing until the first-chunk read deadline fires — models a stream
    /// that stalls after the handshake. `complete` is never reached on the
    /// streaming path.
    struct PendingStreamProvider {
        captured: Mutex<Option<LlmRequest>>,
        caps: ProviderCapabilities,
    }

    /// The provider-side read deadline this mock models.
    const MODELLED_FIRST_CHUNK_BUDGET: std::time::Duration = std::time::Duration::from_secs(60);

    /// Pinned so attempt counts do not depend on `XIAOO_LLM_STREAM_MAX_RETRIES`.
    const PINNED_STREAM_RETRIES: u32 = 3;

    fn pinned_stream_policy() -> crate::RequestPolicy {
        crate::RequestPolicy {
            max_tokens: None,
            background_max_tokens: None,
            attempt_timeout: None,
            overall_timeout: None,
            retry_count: PINNED_STREAM_RETRIES,
        }
    }

    fn assert_pinned_stream_attempts(error: LlmError) {
        assert!(matches!(
            error,
            LlmError::RetryExhausted { attempts, .. } if attempts == PINNED_STREAM_RETRIES + 1
        ));
    }

    impl PendingStreamProvider {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                captured: Mutex::new(None),
                caps: default_caps(),
            })
        }
    }

    #[async_trait]
    impl LlmProvider for PendingStreamProvider {
        async fn complete(&self, _request: &LlmRequest) -> Result<LlmResponse, LlmError> {
            panic!("streaming path should use complete_stream instead of complete");
        }

        async fn complete_stream(
            &self,
            request: &LlmRequest,
            _on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
        ) -> Result<LlmResponse, LlmError> {
            *self.captured.lock().unwrap() = Some(request.clone());
            tokio::time::sleep(MODELLED_FIRST_CHUNK_BUDGET).await;
            Err(LlmError::Timeout)
        }

        fn capabilities(&self) -> &ProviderCapabilities {
            &self.caps
        }
    }

    // ── mock hooker registry ─────────────────────────────────────────────────

    struct MockHookerRegistry {
        hookers: HashMap<HookerId, Box<dyn Hooker>>,
        enabled: HashSet<HookerId>,
    }

    impl MockHookerRegistry {
        fn with_hookers(hookers: Vec<Box<dyn Hooker>>) -> Self {
            let mut map = HashMap::new();
            let mut enabled = HashSet::new();
            for h in hookers {
                enabled.insert(h.id().clone());
                map.insert(h.id().clone(), h);
            }
            Self {
                hookers: map,
                enabled,
            }
        }
    }

    impl HookerRegistry for MockHookerRegistry {
        fn get(&self, id: &HookerId) -> Option<&dyn Hooker> {
            self.hookers.get(id).map(Box::as_ref)
        }
        fn list(&self) -> Vec<&dyn Hooker> {
            self.hookers.values().map(Box::as_ref).collect()
        }
        fn list_for_hook_point(&self, hp: &HookPointId) -> Vec<&dyn Hooker> {
            self.hookers
                .values()
                .filter(|h| h.hook_point() == hp)
                .map(Box::as_ref)
                .collect()
        }
        fn is_enabled(&self, id: &HookerId) -> bool {
            self.enabled.contains(id)
        }
        fn policy_for(&self, _id: &HookerId) -> Option<&serde_json::Value> {
            None
        }
    }

    // ── minimal test runtime view ────────────────────────────────────────────
    // Only hookers() is used by LlmProviderWrapper; all other methods panic.

    struct TestRuntimeView {
        registry: MockHookerRegistry,
        trace_recorder: TestTraceRecorder,
        agent_context: TestAgentContext,
    }

    impl TestRuntimeView {
        fn new(registry: MockHookerRegistry) -> Arc<Self> {
            Arc::new(Self {
                registry,
                trace_recorder: TestTraceRecorder::default(),
                agent_context: TestAgentContext::default(),
            })
        }

        fn trace_kinds(&self) -> Vec<agent_contracts::TraceSpanKind> {
            self.trace_recorder.kinds.lock().unwrap().clone()
        }

        /// Outcomes of every span that was ended, in order.
        fn trace_outcomes(&self) -> Vec<agent_contracts::TraceOutcome> {
            self.trace_recorder.outcomes.lock().unwrap().clone()
        }
    }

    #[derive(Default)]
    struct TestTraceRecorder {
        kinds: Mutex<Vec<agent_contracts::TraceSpanKind>>,
        outcomes: Mutex<Vec<agent_contracts::TraceOutcome>>,
        final_fields: Mutex<Vec<serde_json::Value>>,
    }

    #[async_trait]
    impl agent_contracts::TraceRecorder for TestTraceRecorder {
        async fn begin_span(
            &self,
            kind: agent_contracts::TraceSpanKind,
            _name: std::borrow::Cow<'static, str>,
            _fields: serde_json::Value,
        ) -> agent_contracts::TraceSpanHandle {
            self.kinds.lock().unwrap().push(kind);
            agent_contracts::TraceSpanHandle::new("trace", "span", None)
        }

        async fn update_span(
            &self,
            _span: &agent_contracts::TraceSpanHandle,
            _fields: serde_json::Value,
        ) {
        }

        async fn end_span(
            &self,
            _span: agent_contracts::TraceSpanHandle,
            outcome: agent_contracts::TraceOutcome,
            fields: serde_json::Value,
        ) {
            self.outcomes.lock().unwrap().push(outcome);
            self.final_fields.lock().unwrap().push(fields);
        }

        async fn finalize_trace(
            &self,
            _outcome: agent_contracts::TraceOutcome,
            _fields: serde_json::Value,
        ) {
        }
    }

    impl RuntimeView for TestRuntimeView {
        fn state_store(&self) -> &dyn agent_contracts::ToolStateStore {
            panic!("not used in llm hook tests")
        }
        fn tool_events(&self) -> &dyn agent_contracts::ToolEventSink {
            panic!("not used in llm hook tests")
        }
        fn trace_recorder(&self) -> &dyn agent_contracts::TraceRecorder {
            &self.trace_recorder
        }
        fn agent_context(&self) -> &dyn agent_contracts::AgentContext {
            &self.agent_context
        }
        fn interaction(&self) -> &dyn agent_contracts::InteractionHandle {
            panic!("not used in llm hook tests")
        }
        fn hookers(&self) -> &dyn HookerRegistry {
            &self.registry
        }
    }

    #[derive(Default)]
    struct TestConversationView {
        messages: Vec<ChatMessage>,
    }

    impl agent_contracts::ConversationView for TestConversationView {
        fn recent_messages(&self, _limit: usize) -> Vec<ChatMessage> {
            self.messages.clone()
        }

        fn message_count(&self) -> usize {
            self.messages.len()
        }
    }

    struct TestAgentContext {
        conversation: TestConversationView,
        workspace: agent_types::common::WorkspaceRef,
        metadata: agent_types::common::AgentMetadata,
    }

    impl Default for TestAgentContext {
        fn default() -> Self {
            Self {
                conversation: TestConversationView::default(),
                workspace: agent_types::common::WorkspaceRef {
                    root: std::path::PathBuf::from("."),
                },
                metadata: agent_types::common::AgentMetadata {
                    agent_id: "test-agent".to_string(),
                    model: "test-model".to_string(),
                    session_id: Some("test-session".to_string()),
                    task_label: None,
                },
            }
        }
    }

    impl agent_contracts::AgentContext for TestAgentContext {
        fn conversation(&self) -> &dyn agent_contracts::ConversationView {
            &self.conversation
        }

        fn workspace(&self) -> &agent_types::common::WorkspaceRef {
            &self.workspace
        }

        fn metadata(&self) -> &agent_types::common::AgentMetadata {
            &self.metadata
        }
    }

    // ── test hooker implementations ──────────────────────────────────────────

    /// Pre-hook: returns Allow, leaving the request unchanged.
    struct AllowPreHooker {
        id: HookerId,
        hook_point: HookPointId,
    }

    impl AllowPreHooker {
        fn boxed(agent_id: &str) -> Box<dyn Hooker> {
            Box::new(Self {
                id: HookerId("test_allow_pre".to_string()),
                hook_point: HookPointId(format!("{}.Llm.complete.pre", agent_id)),
            })
        }
    }

    #[async_trait]
    impl Hooker for AllowPreHooker {
        fn id(&self) -> &HookerId {
            &self.id
        }
        fn hook_point(&self) -> &HookPointId {
            &self.hook_point
        }
        async fn invoke(
            &self,
            input: HookInvokeInput,
            _: &dyn RuntimeView,
        ) -> Result<HookInvokeOutput, HookInvokeError> {
            match input {
                HookInvokeInput::LlmPre { .. } => {
                    Ok(HookInvokeOutput::LlmPre(PreLlmHookResult::Allow))
                }
                _ => panic!("AllowPreHooker: unexpected input"),
            }
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// Pre-hook: replaces all messages with a single configured message.
    struct TransformPreHooker {
        id: HookerId,
        hook_point: HookPointId,
        new_msg: String,
    }

    impl TransformPreHooker {
        fn boxed(agent_id: &str, new_msg: &str) -> Box<dyn Hooker> {
            Box::new(Self {
                id: HookerId("test_transform_pre".to_string()),
                hook_point: HookPointId(format!("{}.Llm.complete.pre", agent_id)),
                new_msg: new_msg.to_string(),
            })
        }
    }

    #[async_trait]
    impl Hooker for TransformPreHooker {
        fn id(&self) -> &HookerId {
            &self.id
        }
        fn hook_point(&self) -> &HookPointId {
            &self.hook_point
        }
        async fn invoke(
            &self,
            input: HookInvokeInput,
            _: &dyn RuntimeView,
        ) -> Result<HookInvokeOutput, HookInvokeError> {
            match input {
                HookInvokeInput::LlmPre {
                    input: pre_input, ..
                } => {
                    let mut req = pre_input.request;
                    req.messages = vec![ChatMessage {
                        role: MessageRole::User,
                        blocks: vec![ContentBlock::Text {
                            text: self.new_msg.clone(),
                        }],
                        message_id: None,
                        timestamp_ms: 0,
                        api_usage_tokens: None,
                        reasoning_content: None,
                        estimated_tokens: None,
                    }];
                    Ok(HookInvokeOutput::LlmPre(PreLlmHookResult::Transform {
                        modified_request: req,
                    }))
                }
                _ => panic!("TransformPreHooker: unexpected input"),
            }
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// Post-hook: returns Accept, leaving the response unchanged.
    struct AcceptPostHooker {
        id: HookerId,
        hook_point: HookPointId,
    }

    impl AcceptPostHooker {
        fn boxed(agent_id: &str) -> Box<dyn Hooker> {
            Box::new(Self {
                id: HookerId("test_accept_post".to_string()),
                hook_point: HookPointId(format!("{}.Llm.complete.post", agent_id)),
            })
        }
    }

    #[async_trait]
    impl Hooker for AcceptPostHooker {
        fn id(&self) -> &HookerId {
            &self.id
        }
        fn hook_point(&self) -> &HookPointId {
            &self.hook_point
        }
        async fn invoke(
            &self,
            input: HookInvokeInput,
            _: &dyn RuntimeView,
        ) -> Result<HookInvokeOutput, HookInvokeError> {
            match input {
                HookInvokeInput::LlmPost { .. } => {
                    Ok(HookInvokeOutput::LlmPost(PostLlmHookResult::Accept))
                }
                _ => panic!("AcceptPostHooker: unexpected input"),
            }
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// Post-hook: replaces the response text with a configured string.
    struct TransformPostHooker {
        id: HookerId,
        hook_point: HookPointId,
        new_text: String,
    }

    impl TransformPostHooker {
        fn boxed(agent_id: &str, new_text: &str) -> Box<dyn Hooker> {
            Box::new(Self {
                id: HookerId("test_transform_post".to_string()),
                hook_point: HookPointId(format!("{}.Llm.complete.post", agent_id)),
                new_text: new_text.to_string(),
            })
        }
    }

    #[async_trait]
    impl Hooker for TransformPostHooker {
        fn id(&self) -> &HookerId {
            &self.id
        }
        fn hook_point(&self) -> &HookPointId {
            &self.hook_point
        }
        async fn invoke(
            &self,
            input: HookInvokeInput,
            _: &dyn RuntimeView,
        ) -> Result<HookInvokeOutput, HookInvokeError> {
            match input {
                HookInvokeInput::LlmPost {
                    input: post_input, ..
                } => {
                    let mut resp = post_input.response;
                    resp.message.text = Some(self.new_text.clone());
                    Ok(HookInvokeOutput::LlmPost(PostLlmHookResult::Transform {
                        modified_response: resp,
                    }))
                }
                _ => panic!("TransformPostHooker: unexpected input"),
            }
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// Error-hook: returns Propagate, letting the original error through.
    struct PropagateErrorHooker {
        id: HookerId,
        hook_point: HookPointId,
    }

    impl PropagateErrorHooker {
        fn boxed(agent_id: &str) -> Box<dyn Hooker> {
            Box::new(Self {
                id: HookerId("test_propagate_error".to_string()),
                hook_point: HookPointId(format!("{}.Llm.complete.error", agent_id)),
            })
        }
    }

    #[async_trait]
    impl Hooker for PropagateErrorHooker {
        fn id(&self) -> &HookerId {
            &self.id
        }
        fn hook_point(&self) -> &HookPointId {
            &self.hook_point
        }
        async fn invoke(
            &self,
            input: HookInvokeInput,
            _: &dyn RuntimeView,
        ) -> Result<HookInvokeOutput, HookInvokeError> {
            match input {
                HookInvokeInput::LlmError { .. } => {
                    Ok(HookInvokeOutput::LlmError(ErrorLlmHookResult::Propagate))
                }
                _ => panic!("PropagateErrorHooker: unexpected input"),
            }
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// Error-hook: returns Recover with a configured fallback response.
    struct RecoverErrorHooker {
        id: HookerId,
        hook_point: HookPointId,
        fallback_text: String,
    }

    impl RecoverErrorHooker {
        fn boxed(agent_id: &str, fallback_text: &str) -> Box<dyn Hooker> {
            Box::new(Self {
                id: HookerId("test_recover_error".to_string()),
                hook_point: HookPointId(format!("{}.Llm.complete.error", agent_id)),
                fallback_text: fallback_text.to_string(),
            })
        }
    }

    #[async_trait]
    impl Hooker for RecoverErrorHooker {
        fn id(&self) -> &HookerId {
            &self.id
        }
        fn hook_point(&self) -> &HookPointId {
            &self.hook_point
        }
        async fn invoke(
            &self,
            input: HookInvokeInput,
            _: &dyn RuntimeView,
        ) -> Result<HookInvokeOutput, HookInvokeError> {
            match input {
                HookInvokeInput::LlmError { .. } => {
                    Ok(HookInvokeOutput::LlmError(ErrorLlmHookResult::Recover {
                        response: make_response(&self.fallback_text),
                    }))
                }
                _ => panic!("RecoverErrorHooker: unexpected input"),
            }
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    // ── wrapper builder helpers ──────────────────────────────────────────────

    fn wrapper_with_hooks(
        provider: Arc<dyn LlmProvider>,
        hooks: Vec<Box<dyn Hooker>>,
        agent_id: &str,
    ) -> LlmProviderWrapper {
        let registry = MockHookerRegistry::with_hookers(hooks);
        let runtime = TestRuntimeView::new(registry);
        LlmProviderWrapper::new(provider, Some(agent_id.to_string()), Some(runtime))
    }

    fn wrapper_without_runtime(provider: Arc<dyn LlmProvider>) -> LlmProviderWrapper {
        LlmProviderWrapper::new(provider, None, None)
    }

    // ── complete() tests ─────────────────────────────────────────────────────

    /// Without a runtime view, the inner provider is called directly.
    #[tokio::test]
    async fn no_runtime_view_passes_request_through() {
        let mock = MockLlmProvider::ok(make_response("direct"));
        let wrapper = wrapper_without_runtime(mock.clone());
        let result = wrapper.complete(&make_request("hello")).await.unwrap();
        assert_eq!(result.message.text.as_deref(), Some("direct"));
        let captured = mock.last_request().unwrap();
        assert_eq!(extract_text(&captured), "hello");
    }

    #[tokio::test]
    async fn turn_output_limit_survives_rebinding_and_leaves_side_requests_alone() {
        let mock = MockLlmProvider::ok(make_response("ok"));
        let wrapper = wrapper_without_runtime(mock.clone())
            .with_turn_max_tokens(65_536)
            .for_agent("main".into());
        let runtime = TestRuntimeView::new(MockHookerRegistry::with_hookers(vec![]));
        let mut request = make_request("turn");
        request.max_tokens = Some(16_384);
        wrapper
            .complete_scoped(Some(runtime.as_ref()), &request)
            .await
            .unwrap();
        assert_eq!(mock.last_request().unwrap().max_tokens, Some(65_536));
        wrapper
            .complete_stream_scoped(Some(runtime.as_ref()), &request, &|_| {})
            .await
            .unwrap();
        assert_eq!(mock.last_request().unwrap().max_tokens, Some(65_536));
        request.max_tokens = Some(512);
        wrapper.complete_stream(&request, &|_| {}).await.unwrap();
        assert_eq!(mock.last_request().unwrap().max_tokens, Some(512));
    }

    #[tokio::test]
    async fn scoped_runtime_view_records_llm_call_on_each_runtime() {
        let mock = MockLlmProvider::ok(make_response("ok"));
        let wrapper = wrapper_without_runtime(mock);
        let runtime_a = TestRuntimeView::new(MockHookerRegistry::with_hookers(vec![]));
        let runtime_b = TestRuntimeView::new(MockHookerRegistry::with_hookers(vec![]));

        wrapper
            .complete_scoped(Some(runtime_a.as_ref()), &make_request("a"))
            .await
            .unwrap();
        wrapper
            .complete_scoped(Some(runtime_b.as_ref()), &make_request("b"))
            .await
            .unwrap();

        assert_eq!(
            runtime_a.trace_kinds(),
            vec![agent_contracts::TraceSpanKind::LlmCall]
        );
        assert_eq!(
            runtime_b.trace_kinds(),
            vec![agent_contracts::TraceSpanKind::LlmCall]
        );
    }

    /// Regression: a stream cancelled mid-flight must still close its
    /// LLM-call trace span (with `TraceOutcome::Cancelled`) instead of
    /// leaving it dangling. Before the cancel race moved into the wrapper,
    /// `agent_loop` dropped the `complete_stream_scoped` future on Esc;
    /// the `end_trace_span` calls in the Ok/Err arms never ran and every
    /// traced runtime (daemon / subagents) leaked an unterminated span per
    /// cancelled turn. The wrapper must also return `LlmError::Cancelled`
    /// (not the inner provider's never-arriving result) and skip error
    /// hooks.
    #[tokio::test]
    async fn cancelled_stream_closes_trace_span_with_cancelled_outcome() {
        let provider = PendingStreamProvider::new();
        let wrapper = LlmProviderWrapper::new(provider.clone(), None, None);
        let runtime = TestRuntimeView::new(MockHookerRegistry::with_hookers(vec![]));

        let result = wrapper
            .complete_stream_scoped_with_cancel(
                Some(runtime.as_ref()),
                &make_request("hello"),
                &|_chunk| {},
                // Already-fired cancellation, the deterministic equivalent
                // of "Esc pressed while tokens are flowing".
                std::future::ready::<()>(()),
            )
            .await;

        assert!(matches!(result, Err(LlmError::Cancelled)));
        // The provider saw the request before the stream hung.
        assert!(provider
            .captured
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|request| extract_text(request) == "hello"));
        // One span begun and — the regression — ended, with the cancelled
        // outcome.
        assert_eq!(
            runtime.trace_kinds(),
            vec![agent_contracts::TraceSpanKind::LlmCall]
        );
        assert_eq!(
            runtime.trace_outcomes(),
            vec![agent_contracts::TraceOutcome::Cancelled]
        );
    }

    /// The unbiased (no-cancel) `complete_stream_scoped` entry point must
    /// keep its old behaviour: the same provider that hangs forever under
    /// a fired cancel future is simply awaited, so this test only checks
    /// the delegation does not eagerly cancel with a pending future —
    /// using a SequencedMockLlmProvider that completes normally.
    #[tokio::test]
    async fn complete_stream_scoped_without_cancel_completes_normally() {
        let provider = SequencedMockLlmProvider::new(vec![Ok(make_response("ok"))]);
        let wrapper = LlmProviderWrapper::new(provider, None, None);
        let runtime = TestRuntimeView::new(MockHookerRegistry::with_hookers(vec![]));

        let result = wrapper
            .complete_stream_scoped(Some(runtime.as_ref()), &make_request("hello"), &|_chunk| {})
            .await;

        assert_eq!(result.unwrap().message.text.as_deref(), Some("ok"));
        assert_eq!(
            runtime.trace_outcomes(),
            vec![agent_contracts::TraceOutcome::Ok]
        );
    }

    /// An empty registry means no hooks fire; provider receives the original request.
    #[tokio::test]
    async fn empty_registry_request_unchanged() {
        let mock = MockLlmProvider::ok(make_response("ok"));
        let wrapper = wrapper_with_hooks(mock.clone(), vec![], "agent");
        wrapper.complete(&make_request("original")).await.unwrap();
        assert_eq!(extract_text(&mock.last_request().unwrap()), "original");
    }

    /// A pre-hook returning Allow does not modify the request.
    #[tokio::test]
    async fn pre_hook_allow_request_unchanged() {
        let mock = MockLlmProvider::ok(make_response("ok"));
        let wrapper =
            wrapper_with_hooks(mock.clone(), vec![AllowPreHooker::boxed("agent")], "agent");
        wrapper.complete(&make_request("original")).await.unwrap();
        assert_eq!(extract_text(&mock.last_request().unwrap()), "original");
    }

    /// A pre-hook returning Transform replaces the request seen by the inner provider.
    #[tokio::test]
    async fn pre_hook_transform_modifies_request_seen_by_provider() {
        let mock = MockLlmProvider::ok(make_response("ok"));
        let wrapper = wrapper_with_hooks(
            mock.clone(),
            vec![TransformPreHooker::boxed("agent", "transformed")],
            "agent",
        );
        wrapper.complete(&make_request("original")).await.unwrap();
        assert_eq!(extract_text(&mock.last_request().unwrap()), "transformed");
    }

    /// A post-hook returning Accept leaves the response unchanged.
    #[tokio::test]
    async fn post_hook_accept_preserves_response() {
        let mock = MockLlmProvider::ok(make_response("original-text"));
        let wrapper = wrapper_with_hooks(mock, vec![AcceptPostHooker::boxed("agent")], "agent");
        let result = wrapper.complete(&make_request("hi")).await.unwrap();
        assert_eq!(result.message.text.as_deref(), Some("original-text"));
    }

    /// A post-hook returning Transform replaces the response returned to the caller.
    #[tokio::test]
    async fn post_hook_transform_replaces_response() {
        let mock = MockLlmProvider::ok(make_response("original-text"));
        let wrapper = wrapper_with_hooks(
            mock,
            vec![TransformPostHooker::boxed("agent", "transformed-text")],
            "agent",
        );
        let result = wrapper.complete(&make_request("hi")).await.unwrap();
        assert_eq!(result.message.text.as_deref(), Some("transformed-text"));
    }

    /// An error-hook returning Propagate does not suppress the error.
    #[tokio::test]
    async fn error_hook_propagate_returns_original_error() {
        let mock = MockLlmProvider::err(LlmError::ApiError("upstream down".to_string()));
        let wrapper = wrapper_with_hooks(mock, vec![PropagateErrorHooker::boxed("agent")], "agent");
        let err = wrapper.complete(&make_request("hi")).await.unwrap_err();
        assert!(err.to_string().contains("upstream down"));
    }

    /// An error-hook returning Recover returns the fallback response instead of the error.
    #[tokio::test]
    async fn error_hook_recover_returns_fallback_response() {
        let mock = MockLlmProvider::err(LlmError::ApiError("upstream down".to_string()));
        let wrapper = wrapper_with_hooks(
            mock,
            vec![RecoverErrorHooker::boxed("agent", "fallback")],
            "agent",
        );
        let result = wrapper.complete(&make_request("hi")).await.unwrap();
        assert_eq!(result.message.text.as_deref(), Some("fallback"));
    }

    /// With no error hooks registered, errors propagate naturally.
    #[tokio::test]
    async fn no_error_hook_propagates_error() {
        let mock = MockLlmProvider::err(LlmError::Timeout);
        let wrapper = wrapper_with_hooks(mock, vec![], "agent");
        let err = wrapper.complete(&make_request("hi")).await.unwrap_err();
        assert!(matches!(err, LlmError::RetryExhausted { attempts: 6, .. }));
    }

    #[tokio::test]
    async fn zero_retries_preserve_the_http_error_and_allow_hook_recovery() {
        let mut server = mockito::Server::new_async().await;
        let limited = server
            .mock("POST", "/chat/completions")
            .with_status(429)
            .with_header("retry-after", "1")
            .with_body("busy")
            .expect(2)
            .create_async()
            .await;
        let provider = Arc::new(
            crate::OpenAiCompatibleProvider::new(crate::OpenAiCompatibleProviderConfig::new(
                format!("{}/chat/completions", server.url()),
                "test-key",
                default_caps(),
            ))
            .unwrap(),
        );
        let policy = crate::RequestPolicy {
            max_tokens: None,
            background_max_tokens: None,
            attempt_timeout: None,
            overall_timeout: None,
            retry_count: 0,
        };
        let request = make_request("hi");
        let error = wrapper_without_runtime(provider.clone())
            .with_request_policy(policy)
            .complete(&request)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            LlmError::RateLimited {
                response_status: Some(429),
                ..
            }
        ));
        let recovered = wrapper_with_hooks(
            provider,
            vec![RecoverErrorHooker::boxed("agent", "fallback")],
            "agent",
        )
        .with_request_policy(policy)
        .complete(&request)
        .await
        .unwrap();
        assert_eq!(recovered.message.text.as_deref(), Some("fallback"));
        limited.assert_async().await;
    }

    #[tokio::test(start_paused = true)]
    async fn background_stream_keeps_its_deadline_and_rides_the_turn_token() {
        use std::time::Duration;

        let foreground = Duration::from_secs(1);
        let provider = wrapper_without_runtime(Arc::new(StalledProvider(default_caps())))
            .with_request_policy(crate::RequestPolicy {
                max_tokens: None,
                background_max_tokens: None,
                attempt_timeout: Some(foreground),
                overall_timeout: None,
                retry_count: 0,
            });
        let request = make_request("hi");
        let start = tokio::time::Instant::now();
        assert!(matches!(
            provider.complete(&request).await,
            Err(LlmError::Timeout)
        ));
        assert_eq!(start.elapsed(), foreground);

        // The off-path streaming budget is independent of the foreground policy.
        let attempt_timeout = Duration::from_secs(2);
        let start = tokio::time::Instant::now();
        let result = provider
            .complete_stream_background(
                &request,
                crate::BackgroundStreamBudget::from_secs(attempt_timeout.as_secs())
                    .expect("valid budget"),
                &|_| {},
            )
            .await;
        assert!(matches!(result, Err(LlmError::RetryExhausted { .. })));
        // 2 attempts x 2s + a backoff below the 5s transport-error cap.
        let elapsed = start.elapsed();
        assert!(
            (2 * attempt_timeout..2 * attempt_timeout + Duration::from_secs(5)).contains(&elapsed),
            "{elapsed:?}"
        );

        // The off-path stream also stops on the turn token.
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let result = provider
            .with_completion_cancel(cancel)
            .complete_stream_background(&request, crate::BackgroundStreamBudget::default(), &|_| {})
            .await;
        assert!(matches!(result, Err(LlmError::Cancelled)));
    }

    #[tokio::test]
    async fn rate_limited_complete_retries_once_and_succeeds() {
        let mock = SequencedMockLlmProvider::new(vec![
            Err(LlmError::RateLimited {
                retry_after_ms: 1,
                message: "busy".to_string(),
                response_status: None,
            }),
            Ok(make_response("recovered")),
        ]);
        let wrapper = wrapper_without_runtime(mock.clone());

        let result = wrapper.complete(&make_request("hi")).await.unwrap();

        assert_eq!(result.message.text.as_deref(), Some("recovered"));
        assert_eq!(mock.call_count(), 2);
    }

    /// A registered but disabled hooker must not fire.
    #[tokio::test]
    async fn disabled_pre_hook_does_not_modify_request() {
        let hook = TransformPreHooker::boxed("agent", "should-not-appear");
        // Build registry then clear enabled set to simulate disabled state.
        let mut registry = MockHookerRegistry::with_hookers(vec![hook]);
        registry.enabled.clear();

        let mock = MockLlmProvider::ok(make_response("ok"));
        let runtime = TestRuntimeView::new(registry);
        let wrapper =
            LlmProviderWrapper::new(mock.clone(), Some("agent".to_string()), Some(runtime));
        wrapper.complete(&make_request("original")).await.unwrap();
        assert_eq!(extract_text(&mock.last_request().unwrap()), "original");
    }

    /// Multiple transform pre-hooks execute sequentially in hook-id alphabetical order.
    /// The last hook in the chain wins.
    #[tokio::test]
    async fn chained_pre_hooks_apply_in_order() {
        struct NamedTransformPre {
            id: HookerId,
            hook_point: HookPointId,
            new_msg: String,
        }

        #[async_trait]
        impl Hooker for NamedTransformPre {
            fn id(&self) -> &HookerId {
                &self.id
            }
            fn hook_point(&self) -> &HookPointId {
                &self.hook_point
            }
            async fn invoke(
                &self,
                input: HookInvokeInput,
                _: &dyn RuntimeView,
            ) -> Result<HookInvokeOutput, HookInvokeError> {
                match input {
                    HookInvokeInput::LlmPre { input: pre, .. } => {
                        let mut req = pre.request;
                        req.messages = vec![ChatMessage {
                            role: MessageRole::User,
                            blocks: vec![ContentBlock::Text {
                                text: self.new_msg.clone(),
                            }],
                            message_id: None,
                            timestamp_ms: 0,
                            api_usage_tokens: None,
                            reasoning_content: None,
                            estimated_tokens: None,
                        }];
                        Ok(HookInvokeOutput::LlmPre(PreLlmHookResult::Transform {
                            modified_request: req,
                        }))
                    }
                    _ => panic!("NamedTransformPre: unexpected input"),
                }
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }

        // IDs are sorted alphabetically; "aaa_" sorts before "zzz_".
        let hook_a: Box<dyn Hooker> = Box::new(NamedTransformPre {
            id: HookerId("aaa_first".to_string()),
            hook_point: HookPointId("agent.Llm.complete.pre".to_string()),
            new_msg: "after-first".to_string(),
        });
        let hook_b: Box<dyn Hooker> = Box::new(NamedTransformPre {
            id: HookerId("zzz_second".to_string()),
            hook_point: HookPointId("agent.Llm.complete.pre".to_string()),
            new_msg: "after-second".to_string(),
        });

        let mock = MockLlmProvider::ok(make_response("done"));
        let wrapper = wrapper_with_hooks(mock.clone(), vec![hook_a, hook_b], "agent");
        wrapper.complete(&make_request("original")).await.unwrap();

        // second hook ran last and produced "after-second"
        assert_eq!(extract_text(&mock.last_request().unwrap()), "after-second");
    }

    // ── complete_stream() tests ──────────────────────────────────────────────

    /// Stream: pre-hook transform modifies the request before the inner provider is called.
    #[tokio::test]
    async fn stream_pre_hook_transform_modifies_request() {
        let mock = MockLlmProvider::ok(make_response("stream-ok"));
        let wrapper = wrapper_with_hooks(
            mock.clone(),
            vec![TransformPreHooker::boxed("agent", "stream-transformed")],
            "agent",
        );
        wrapper
            .complete_stream(&make_request("original"), &|_| {})
            .await
            .unwrap();
        assert_eq!(
            extract_text(&mock.last_request().unwrap()),
            "stream-transformed"
        );
    }

    /// Stream: post-hook transform replaces the aggregated response.
    #[tokio::test]
    async fn stream_post_hook_transform_replaces_response() {
        let mock = MockLlmProvider::ok(make_response("stream-original"));
        let wrapper = wrapper_with_hooks(
            mock,
            vec![TransformPostHooker::boxed("agent", "stream-modified")],
            "agent",
        );
        let result = wrapper
            .complete_stream(&make_request("hi"), &|_| {})
            .await
            .unwrap();
        assert_eq!(result.message.text.as_deref(), Some("stream-modified"));
    }

    /// Retry exhaustion remains terminal even when a hook offers recovery.
    #[tokio::test]
    async fn stream_retry_exhaustion_cannot_be_recovered_by_hook() {
        let mock = MockLlmProvider::err(LlmError::StreamError {
            message: "broken pipe".to_string(),
        });
        let wrapper = wrapper_with_hooks(
            mock,
            vec![RecoverErrorHooker::boxed("agent", "stream-fallback")],
            "agent",
        )
        .with_request_policy(pinned_stream_policy());
        let result = wrapper
            .complete_stream(&make_request("hi"), &|_| {})
            .await
            .unwrap_err();
        assert_pinned_stream_attempts(result);
    }

    /// Stream: without a runtime view, errors propagate directly.
    #[tokio::test]
    async fn stream_no_runtime_error_propagates() {
        let mock = MockLlmProvider::err(LlmError::Timeout);
        let wrapper = wrapper_without_runtime(mock).with_request_policy(pinned_stream_policy());
        let err = wrapper
            .complete_stream(&make_request("hi"), &|_| {})
            .await
            .unwrap_err();
        assert_pinned_stream_attempts(err);
    }

    #[tokio::test]
    async fn rate_limited_stream_retries_once_and_succeeds() {
        let mock = SequencedMockLlmProvider::new(vec![
            Err(LlmError::RateLimited {
                retry_after_ms: 1,
                message: "busy".to_string(),
                response_status: None,
            }),
            Ok(make_response("stream-recovered")),
        ]);
        let wrapper = wrapper_without_runtime(mock.clone());

        let result = wrapper
            .complete_stream(&make_request("hi"), &|_| {})
            .await
            .unwrap();

        assert_eq!(result.message.text.as_deref(), Some("stream-recovered"));
        assert_eq!(mock.call_count(), 2);
    }
    #[tokio::test(start_paused = true)]
    async fn hung_stream_exhausts_budget_and_resets_each_retry() {
        let wrapper = wrapper_without_runtime(PendingStreamProvider::new())
            .with_request_policy(pinned_stream_policy());
        let resets = AtomicUsize::new(0);
        let started = tokio::time::Instant::now();
        let error = wrapper
            .complete_stream(&make_request("hi"), &|chunk| {
                if chunk.reset {
                    resets.fetch_add(1, Ordering::SeqCst);
                }
            })
            .await
            .unwrap_err();
        assert_pinned_stream_attempts(error);
        assert_eq!(
            resets.load(Ordering::SeqCst),
            PINNED_STREAM_RETRIES as usize
        );
        // Attempts run to the modelled first-chunk deadline plus a small backoff.
        assert!(started.elapsed() >= MODELLED_FIRST_CHUNK_BUDGET * (PINNED_STREAM_RETRIES + 1));
    }
    #[tokio::test(start_paused = true)]
    async fn cancelling_during_retry_stops_the_remaining_budget() {
        let wrapper = wrapper_without_runtime(PendingStreamProvider::new())
            .with_request_policy(pinned_stream_policy());
        let started = tokio::time::Instant::now();
        let error = wrapper
            .complete_stream_scoped_with_cancel(None, &make_request("hi"), &|_| {}, async {
                tokio::time::sleep(std::time::Duration::from_secs(21)).await;
            })
            .await
            .unwrap_err();
        assert!(matches!(error, LlmError::Cancelled));
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(21));
    }
    #[tokio::test(start_paused = true)]
    async fn provider_in_another_task_can_complete_without_activity_reports() {
        struct SpawnedProvider {
            caps: ProviderCapabilities,
            calls: AtomicUsize,
        }
        #[async_trait]
        impl LlmProvider for SpawnedProvider {
            async fn complete(&self, _: &LlmRequest) -> Result<LlmResponse, LlmError> {
                unreachable!()
            }
            async fn complete_stream(
                &self,
                _: &LlmRequest,
                _: &(dyn Fn(StreamChunk) + Send + Sync),
            ) -> Result<LlmResponse, LlmError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async {
                    tokio::time::sleep(std::time::Duration::from_secs(100)).await;
                    Ok(make_response("done"))
                })
                .await
                .unwrap()
            }
            fn capabilities(&self) -> &ProviderCapabilities {
                &self.caps
            }
        }
        let raw = Arc::new(SpawnedProvider {
            caps: default_caps(),
            calls: AtomicUsize::new(0),
        });
        let wrapper = wrapper_without_runtime(raw.clone());
        let started = tokio::time::Instant::now();
        let response = wrapper
            .complete_stream(&make_request("hi"), &|_| {})
            .await
            .unwrap();
        assert_eq!(response.message.text.as_deref(), Some("done"));
        assert_eq!(raw.calls.load(Ordering::SeqCst), 1);
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(100));
    }

    #[tokio::test]
    async fn real_provider_streams_http_heartbeats_through_wrapper_without_activity_scope() {
        let mut server = mockito::Server::new_async().await;
        let data = serde_json::json!({"id":"stream-test", "object":"chat.completion.chunk",
            "created":0, "model":"test", "choices":[{"index":0,
            "delta":{"content":"done"}, "finish_reason":"stop"}]});
        let http = server
            .mock("POST", "/chat/completions")
            .with_header("content-type", "text/event-stream")
            .with_body(format!(
                ": ping\n\ndata: {data}\n\n: ping\n\ndata: [DONE]\n\n"
            ))
            .expect(1)
            .create_async()
            .await;
        let wrapper = super::create_llm_provider(
            &super::LlmProviderConfig::new("openai-compatible", "test")
                .with_api_key("test")
                .with_api_base(format!("{}/chat/completions", server.url())),
            None,
            None,
        )
        .unwrap();
        let text = Mutex::new(String::new());
        let resets = AtomicUsize::new(0);
        let response = wrapper
            .complete_stream(&make_request("hi"), &|chunk| {
                if chunk.reset {
                    resets.fetch_add(1, Ordering::SeqCst);
                }
                if let Some(delta) = chunk.delta_text {
                    text.lock().unwrap().push_str(&delta);
                }
            })
            .await
            .unwrap();
        assert_eq!(response.message.text.as_deref(), Some("done"));
        assert_eq!(*text.lock().unwrap(), "done");
        assert_eq!(resets.load(Ordering::SeqCst), 0);
        http.assert_async().await;
    }

    #[tokio::test]
    async fn native_stream_retries_missing_terminal_frame_only_before_output() {
        use serde_json::json;

        let prefix = "published prefix";
        for (delta, expected_text, expected_reasoning, retry) in [
            (json!({"content":prefix}), prefix, "", false),
            (json!({"reasoning_content":prefix}), "", prefix, false),
            (json!({"role":"assistant"}), "complete", "", true),
        ] {
            let mut server = mockito::Server::new_async().await;
            let chunk = json!({
                "id":"stream-test", "object":"chat.completion.chunk", "created":0,
                "model":"test", "choices":[{"index":0,"delta":delta,"finish_reason":null}]
            });
            let interrupted = server
                .mock("POST", "/chat/completions")
                .with_header("content-type", "text/event-stream")
                .with_body(format!("data: {chunk}\n\n"))
                .expect(1)
                .create_async()
                .await;
            let complete = json!({
                "id":"stream-test", "object":"chat.completion.chunk", "created":0,
                "model":"test", "choices":[{"index":0,"delta":{"content":"complete"},"finish_reason":"stop"}]
            });
            let replay = server
                .mock("POST", "/chat/completions")
                .with_header("content-type", "text/event-stream")
                .with_body(format!("data: {complete}\n\ndata: [DONE]\n\n"))
                .expect(usize::from(retry))
                .create_async()
                .await;
            let provider = super::create_llm_provider(
                &super::LlmProviderConfig::new("openai-compatible", "test")
                    .with_api_key("test")
                    .with_api_base(format!("{}/chat/completions", server.url())),
                None,
                None,
            )
            .unwrap();
            assert!(provider.request_policy().is_none());

            let published = Mutex::new((String::new(), String::new()));
            let resets = AtomicUsize::new(0);
            let result = provider
                .complete_stream(&make_request("hi"), &|chunk| {
                    if chunk.reset {
                        resets.fetch_add(1, Ordering::SeqCst);
                    }
                    let mut published = published.lock().unwrap();
                    published
                        .0
                        .push_str(chunk.delta_text.as_deref().unwrap_or_default());
                    published
                        .1
                        .push_str(chunk.delta_reasoning.as_deref().unwrap_or_default());
                })
                .await;

            interrupted.assert_async().await;
            replay.assert_async().await;
            if retry {
                assert_eq!(result.unwrap().message.text.as_deref(), Some("complete"));
            } else {
                assert!(matches!(
                    result,
                    Err(LlmError::ParseError(message))
                        if message == "stream ended without a finish reason or [DONE]"
                ));
            }
            assert_eq!(
                published.into_inner().unwrap(),
                (expected_text.to_owned(), expected_reasoning.to_owned())
            );
            assert_eq!(resets.load(Ordering::SeqCst), usize::from(retry));
        }
    }

    #[tokio::test]
    async fn custom_headers_survive_url_fallback_and_retry_in_both_call_styles() {
        const SECRET: &str = "request-header-value-trace-test";
        for stream in [false, true] {
            let mut server = mockito::Server::new_async().await;
            let fallback = server
                .mock("POST", "/v1")
                .match_header("x-engine-task-type", "review")
                .match_header("x-engine-task-id", SECRET)
                .with_status(404)
                .expect(2)
                .create_async()
                .await;
            let retry = server
                .mock("POST", "/v1/chat/completions")
                .match_header("x-engine-task-type", "review")
                .match_header("x-engine-task-id", SECRET)
                .with_status(429)
                .with_header("retry-after", "1ms")
                .with_body(format!("busy: {SECRET}"))
                .expect(1)
                .create_async()
                .await;
            let mut success_body = serde_json::json!({
                "id": "chatcmpl-test", "object": "chat.completion", "created": 0, "model": "test",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": SECRET},
                    "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            });
            let (content_type, body) = if stream {
                success_body["object"] = serde_json::json!("chat.completion.chunk");
                success_body["choices"] = serde_json::json!([{
                    "index": 0, "delta": {"content": SECRET}, "finish_reason": "stop"
                }]);
                (
                    "text/event-stream",
                    format!("data: {success_body}\n\ndata: [DONE]\n\n"),
                )
            } else {
                ("application/json", success_body.to_string())
            };
            let accepted = server
                .mock("POST", "/v1/chat/completions")
                .match_header("x-engine-task-type", "review")
                .match_header("x-engine-task-id", SECRET)
                .match_header("authorization", "Bearer test-key")
                .match_header("content-type", "application/json")
                .with_header("content-type", content_type)
                .with_body(body)
                .expect(1)
                .create_async()
                .await;
            let config = super::LlmProviderConfig::new("openai-compatible", "test")
                .with_api_key("test-key")
                .with_api_base(format!("{}/v1", server.url()))
                .with_request_headers(crate::RequestHeadersConfig {
                    request_header: Some(
                        [
                            ("x-engine-task-type".into(), "review".into()),
                            ("x-engine-task-id".into(), SECRET.into()),
                        ]
                        .into(),
                    ),
                    request_header_env: None,
                });
            let runtime = TestRuntimeView::new(MockHookerRegistry::with_hookers(vec![]));
            let wrapper = super::create_llm_provider(&config, None, None)
                .unwrap()
                .for_agent("test-agent".into());
            let result = if stream {
                wrapper
                    .complete_stream_scoped(Some(runtime.as_ref()), &make_request("hi"), &|_| {})
                    .await
            } else {
                wrapper
                    .complete_scoped(Some(runtime.as_ref()), &make_request("hi"))
                    .await
            };
            assert_eq!(result.unwrap().message.text.as_deref(), Some(SECRET));
            let fields = runtime
                .trace_recorder
                .final_fields
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .to_string();
            assert!(fields.contains("[REDACTED]"));
            assert!(!fields.contains(SECRET));
            fallback.assert_async().await;
            retry.assert_async().await;
            accepted.assert_async().await;
        }
    }

    #[tokio::test]
    async fn custom_headers_do_not_follow_cross_origin_redirects() {
        let mut target = mockito::Server::new_async().await;
        let mut gateway = mockito::Server::new_async().await;
        let unexpected = target
            .mock("POST", "/redirected")
            .expect(0)
            .create_async()
            .await;
        let redirect = gateway
            .mock("POST", "/chat/completions")
            .match_header("x-secret", "custom-header-redirect-secret")
            .with_status(307)
            .with_header("location", &format!("{}/redirected", target.url()))
            .expect(1)
            .create_async()
            .await;
        let config = super::LlmProviderConfig::new("openai-compatible", "test")
            .with_api_key("test-key")
            .with_api_base(format!("{}/chat/completions", gateway.url()))
            .with_request_headers(crate::RequestHeadersConfig {
                request_header: Some(
                    [("x-secret".into(), "custom-header-redirect-secret".into())].into(),
                ),
                request_header_env: None,
            });
        let wrapper = super::create_llm_provider(&config, None, None).unwrap();
        let error = wrapper
            .complete(&make_request("hi"))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("307"), "{error}");
        redirect.assert_async().await;
        unexpected.assert_async().await;
    }
}
