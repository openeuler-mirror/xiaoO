use super::*;

#[path = "../../../loopback_env.rs"]
mod loopback_env;

#[tokio::test]
async fn controlled_open_requires_a_bound_backend() {
    use super::super::controlled_state::{PortableTodo, PortableTodoStatus};

    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let credential = temp.path().join("key");
    std::fs::write(&credential, "test-key").unwrap();
    let profile = ControlledModelProfile {
        provider: "openai".to_string(),
        model: "test-model".to_string(),
        api_base: Some("http://127.0.0.1:1/v1/chat/completions".to_string()),
        api_key_env: None,
        api_key_file: Some(credential.clone()),
        context_window: None,
        max_tokens: None,
        reserved_for_output: None,
        default_reasoning: ReasoningEffort::Default,
        reasoning_efforts: None,
    };

    let manager = Arc::new(BackendManager::new_controlled());
    let store = Arc::new(InMemorySessionStore::default());
    let error = ControlledSession::open_with_backend_manager(
        "unbound".to_string(),
        workspace.clone(),
        &profile,
        ControlledLimits::default(),
        manager.clone(),
        store.clone(),
        Arc::new(EmptyToolRegistry::new()),
        ControlledRole::default(),
        PortableContext::default(),
    )
    .await
    .err()
    .expect("a controlled session cannot open without a binding");

    assert!(matches!(
        error.downcast_ref::<crate::gateway::SessionServiceError>(),
        Some(crate::gateway::SessionServiceError::RuntimeBuild { message })
            if message == "controlled session has no operation backend binding"
    ));
    assert!(store.list_all().await.is_empty());
    assert_eq!(std::fs::read_dir(workspace).unwrap().count(), 0);

    let id = "failed-import";
    ControlledSession::bind_backend(
        &manager,
        id,
        Arc::new(TextOnlyBackend {
            session_id: id.to_owned(),
            root: BackendPath::from_raw(temp.path().to_str().unwrap()),
        }),
    )
    .await;
    assert!(manager.lease_bound_session(id).await.is_ok());
    std::fs::remove_file(credential).unwrap();
    let error = ControlledSession::open_with_backend_manager(
        id.to_owned(),
        temp.path().to_path_buf(),
        &profile,
        ControlledLimits::default(),
        manager.clone(),
        store.clone(),
        Arc::new(EmptyToolRegistry::new()),
        ControlledRole::default(),
        PortableContext {
            plan: vec![PortableTodo {
                id: None,
                content: "pending work".to_owned(),
                status: PortableTodoStatus::Pending,
            }],
            ..Default::default()
        },
    )
    .await
    .err()
    .expect("import assembly requires an available model credential");
    assert_eq!(error.to_string(), "model credential unavailable");
    assert!(store.list_all().await.is_empty());
    assert!(manager.lease_bound_session(id).await.is_err());
    assert!(checkpoint_todos(id).is_empty());
}

struct TimesOutThenReplies {
    attempts: std::sync::atomic::AtomicUsize,
    pending_attempts: usize,
    max_tokens: Mutex<Vec<Option<usize>>>,
    capabilities: ProviderCapabilities,
}

#[async_trait]
impl LlmProvider for TimesOutThenReplies {
    async fn complete(&self, request: &LlmRequest) -> Result<LlmResponse, LlmError> {
        use agent_types::llm::{AssistantMessage, StopReason, Usage};

        self.max_tokens.lock().unwrap().push(request.max_tokens);
        if self
            .attempts
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            < self.pending_attempts
        {
            std::future::pending::<()>().await;
        }
        Ok(LlmResponse {
            message: AssistantMessage {
                text: Some("done".into()),
                reasoning_content: None,
                tool_calls: Vec::new(),
                usage: Usage {
                    prompt_tokens: 4,
                    completion_tokens: 2,
                    total_tokens: 6,
                    ..Default::default()
                },
                stop_reason: StopReason::EndTurn,
            },
            kv_cache_chunk_hashes: Vec::new(),
        })
    }

    async fn complete_stream(
        &self,
        request: &LlmRequest,
        _: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        self.complete(request).await
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }
}

/// The off-path (compaction) stream a summary runs through.
async fn off_path_stream(
    provider: &LlmProviderWrapper,
    request: &LlmRequest,
) -> Result<LlmResponse, LlmError> {
    provider
        .complete_stream_background(
            request,
            llm_client::BackgroundStreamBudget::default(),
            &|_| {},
        )
        .await
}

#[tokio::test(start_paused = true)]
async fn timed_out_attempt_leaves_successful_retry_usage_partial() {
    use std::sync::atomic::Ordering;

    let provider = Arc::new(TimesOutThenReplies {
        attempts: Default::default(),
        pending_attempts: 1,
        max_tokens: Default::default(),
        capabilities: ProviderCapabilities {
            supports_streaming: true,
            supports_tool_calls: false,
            supports_json_mode: false,
            max_context_window: 4096,
            model_name: "test-model".into(),
        },
    });
    let usage = Arc::new(Mutex::new(TurnUsage::default()));
    let metered = Arc::new(MeteredProvider {
        inner: provider.clone(),
        usage: usage.clone(),
    });
    let wrapper = LlmProviderWrapper::new(metered, None, None);
    let request = LlmRequest {
        messages: vec![],
        tools: vec![],
        tool_choice: Default::default(),
        max_tokens: None,
        temperature: None,
        response_format: Default::default(),
        reasoning_effort: Default::default(),
    };

    off_path_stream(&wrapper, &request)
        .await
        .expect("the second attempt succeeds after the wrapper deadline drops the first");
    assert_eq!(provider.attempts.load(Ordering::Relaxed), 2);

    let report = usage.lock().unwrap().report(false);
    assert_eq!(report.status, "partial");
    assert_eq!(
        (report.input_tokens, report.output_tokens),
        (Some(4), Some(2))
    );
}

#[tokio::test(start_paused = true)]
async fn controlled_non_streaming_deadlines_are_optional() {
    let mut limits = ControlledLimits::default();
    assert_eq!(limits.retry_count, 3);
    for configured in [false, true] {
        let provider = Arc::new(TimesOutThenReplies {
            attempts: Default::default(),
            pending_attempts: usize::MAX,
            max_tokens: Default::default(),
            capabilities: ProviderCapabilities {
                supports_streaming: false,
                supports_tool_calls: false,
                supports_json_mode: false,
                max_context_window: 4096,
                model_name: "test-model".into(),
            },
        });
        limits.llm_attempt_timeout_ms = configured.then_some(10);
        let profile = ControlledModelProfile {
            provider: "openai".into(),
            model: "test-model".into(),
            api_base: None,
            api_key_env: Some("TEST_KEY".into()),
            api_key_file: None,
            context_window: None,
            max_tokens: None,
            reserved_for_output: None,
            default_reasoning: ReasoningEffort::Default,
            reasoning_efforts: None,
        };
        let wrapper = LlmProviderWrapper::new(provider.clone(), None, None)
            .with_request_policy(limits.request_policy(&profile));
        let request = agent_types::LlmRequest {
            messages: vec![],
            tools: vec![],
            tool_choice: Default::default(),
            max_tokens: None,
            temperature: None,
            response_format: Default::default(),
            reasoning_effort: Default::default(),
        };
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(400),
            wrapper.complete(&request),
        )
        .await;
        if configured {
            assert!(matches!(
                result,
                Ok(Err(LlmError::RetryExhausted { attempts: 4, .. }))
            ));
        } else {
            assert!(result.is_err());
        }
        assert_eq!(
            provider.attempts.load(std::sync::atomic::Ordering::Relaxed),
            if configured { 4 } else { 1 }
        );
    }
}

#[tokio::test]
async fn http_rate_limit_leaves_successful_stream_retry_usage_complete() {
    let stream = concat!(
        r#"data: {"id":"test","object":"chat.completion.chunk","created":1,"model":"test-model","choices":[{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}]}"#,
        "\n\n",
        r#"data: {"id":"test","object":"chat.completion.chunk","created":1,"model":"test-model","choices":[],"usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6}}"#,
        "\n\ndata: [DONE]\n\n",
    );
    let report = controlled_stream_usage(vec![
        (
            "429 Too Many Requests\r\nRetry-After: 0",
            "rate limited".into(),
        ),
        ("200 OK\r\nContent-Type: text/event-stream", stream.into()),
    ])
    .await;

    assert_eq!(report.status, "complete");
    assert_eq!(
        (report.input_tokens, report.output_tokens),
        (Some(4), Some(2))
    );
}

#[tokio::test]
async fn controlled_stream_distinguishes_conflicting_totals_from_explicit_zero_usage() {
    for (total, status, count) in [
        (Some(17), "unavailable", None),
        (Some(0), "complete", Some(0)),
        (None, "unavailable", None),
    ] {
        let mut stream = concat!(
            r#"data: {"id":"test","object":"chat.completion.chunk","created":1,"model":"test-model","choices":[{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}]}"#,
            "\n\n",
        )
        .to_owned();
        if let Some(total) = total {
            let usage = serde_json::json!({
                "id": "test",
                "object": "chat.completion.chunk",
                "created": 1,
                "model": "test-model",
                "choices": [],
                "usage": {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": total},
            });
            stream.push_str(&format!("data: {usage}\n\n"));
        }
        stream.push_str("data: [DONE]\n\n");
        let report =
            controlled_stream_usage(vec![("200 OK\r\nContent-Type: text/event-stream", stream)])
                .await;

        assert_eq!(report.status, status, "total: {total:?}");
        assert_eq!((report.input_tokens, report.output_tokens), (count, count));
    }
}

#[test]
fn conflicting_usage_total_preserves_recorded_breakdown() {
    use agent_types::llm::{AssistantMessage, StopReason, Usage};
    let usage = Mutex::new(TurnUsage::default());
    for (prompt_tokens, completion_tokens, total_tokens) in [(4, 2, 6), (0, 0, 17)] {
        let result = Ok(LlmResponse {
            message: AssistantMessage {
                text: None,
                reasoning_content: None,
                tool_calls: vec![],
                usage: Usage {
                    prompt_tokens,
                    completion_tokens,
                    total_tokens,
                    explicitly_reported: true,
                    ..Default::default()
                },
                stop_reason: StopReason::EndTurn,
            },
            kv_cache_chunk_hashes: vec![],
        });
        UsageAttempt {
            usage: &usage,
            finished: false,
        }
        .finish(&result);
    }
    let report = usage.into_inner().unwrap().report(false);
    assert_eq!(report.status, "partial");
    assert_eq!(report.input_tokens, Some(4));
    assert_eq!(report.output_tokens, Some(2));
}

async fn controlled_stream_usage(responses: Vec<(&'static str, String)>) -> ControlledTurnUsage {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let server = tokio::spawn(async move {
        for (head, body) in responses {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut content_length = None;
            loop {
                let mut line = String::new();
                assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = Some(value.trim().parse::<usize>().unwrap());
                    }
                }
            }
            let mut request = vec![0; content_length.unwrap()];
            socket.read_exact(&mut request).await.unwrap();
            let request: serde_json::Value = serde_json::from_slice(&request).unwrap();
            assert_eq!(request["stream"], true);
            assert_eq!(request["stream_options"]["include_usage"], true);
            let response = format!(
                "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });

    let temp = tempfile::tempdir().unwrap();
    let credential = temp.path().join("key");
    std::fs::write(&credential, "test-key").unwrap();
    let profile = ControlledModelProfile {
        provider: "openai".into(),
        model: "test-model".into(),
        api_base: Some(endpoint),
        api_key_env: None,
        api_key_file: Some(credential),
        context_window: None,
        max_tokens: None,
        reserved_for_output: None,
        default_reasoning: ReasoningEffort::Default,
        reasoning_efforts: None,
    };
    let usage = Arc::new(Mutex::new(TurnUsage::default()));
    let model = ControlledModel::from(&profile)
        .resolve(usage.clone(), ControlledLimits::default())
        .await
        .unwrap();
    let request = LlmRequest {
        messages: vec![],
        tools: vec![],
        tool_choice: Default::default(),
        max_tokens: None,
        temperature: None,
        response_format: Default::default(),
        reasoning_effort: Default::default(),
    };
    let response = model
        .provider
        .complete_stream(&request, &|_| {})
        .await
        .expect("the controlled stream succeeds");
    server.await.unwrap();
    assert_eq!(response.message.text.as_deref(), Some("done"));

    let report = usage.lock().unwrap().report(false);
    report
}

#[tokio::test(start_paused = true)]
async fn user_model_keeps_output_limits_and_uses_default_request_transport() {
    let temp = tempfile::tempdir().unwrap();
    let key = temp.path().join("key");
    std::fs::write(&key, "legacy-test-key").unwrap();
    let profile = ControlledModelProfile {
        provider: "ollama".into(),
        model: "fixture".into(),
        api_base: None,
        api_key_env: None,
        api_key_file: Some(key),
        context_window: None,
        max_tokens: Some(4096),
        reserved_for_output: Some(4096),
        default_reasoning: ReasoningEffort::Default,
        reasoning_efforts: None,
    };
    let input = profile.user_input(Default::default()).unwrap();
    let budget = TokenBudgetConfig {
        total_budget: 140_000,
        reserved_for_output: 4096,
        reserved_for_system: 2048,
        hard_limit_ratio: 1.0,
    };
    let limits = ControlledLimits {
        retry_count: 0,
        llm_attempt_timeout_ms: Some(123),
        summary_llm_max_tokens: Some(320),
        ..Default::default()
    };
    let usage = Arc::new(Mutex::new(TurnUsage::default()));
    let settings = UserModelSettings {
        token_budget: budget.clone(),
        compact: compact::CompactOverrides {
            summary_llm_max_tokens: Some(767),
            ..Default::default()
        },
        kvcache_enabled: true,
        kvcache_debug_enabled: true,
    };
    let user = ControlledModel(&profile, Some((&input, &settings)), Default::default())
        .resolve(usage.clone(), limits)
        .await
        .unwrap();
    assert_eq!(user.settings.token_budget, budget);
    assert!(user.settings.kvcache_enabled && user.settings.kvcache_debug_enabled);
    assert_eq!(user.settings.compact.summary_llm_max_tokens, Some(767));
    assert_eq!(user.provider.repair_retries(), 1);
    let user_policy = user.provider.request_policy().unwrap();
    assert_eq!(user_policy.max_tokens, Some(4096));
    assert_eq!(user_policy.background_max_tokens, Some(320));
    let stub = Arc::new(TimesOutThenReplies {
        attempts: Default::default(),
        pending_attempts: 1,
        max_tokens: Default::default(),
        capabilities: user.provider.capabilities().clone(),
    });
    let provider = user.provider.as_ref().clone().with_inner(stub.clone());
    let request = LlmRequest {
        messages: vec![],
        tools: vec![],
        tool_choice: Default::default(),
        max_tokens: Some(4096),
        temperature: None,
        response_format: Default::default(),
        reasoning_effort: Default::default(),
    };
    let started = tokio::time::Instant::now();
    provider.complete(&request).await.unwrap();
    assert!(started.elapsed() >= std::time::Duration::from_secs(180));
    off_path_stream(&provider, &request).await.unwrap();
    assert_eq!(
        *stub.max_tokens.lock().unwrap(),
        vec![Some(4096), Some(4096), Some(320)]
    );
    let defaults = ControlledLimits::default().request_policy(&profile);
    off_path_stream(&provider.with_default_request_transport(defaults), &request)
        .await
        .unwrap();
    assert_eq!(
        stub.max_tokens.lock().unwrap().last(),
        Some(&Some(compact::DEFAULT_SUMMARY_LLM_MAX_TOKENS))
    );
    let legacy = ControlledModel::from(&profile)
        .resolve(usage, limits)
        .await
        .unwrap();
    assert_eq!(legacy.provider.repair_retries(), 0);
    let policy = legacy.provider.request_policy().unwrap();
    assert_eq!(policy.retry_count, 0);
    assert_eq!(policy.attempt_timeout.unwrap().as_millis(), 123);
    assert_eq!(policy.max_tokens, Some(4096));
    assert_eq!(policy.background_max_tokens, Some(320));
}

#[tokio::test]
async fn user_model_checks_provider_output_limits_before_opening() {
    let profile = ControlledModelProfile {
        provider: "anthropic".into(),
        model: "claude-sonnet-4".into(),
        api_base: None,
        api_key_env: None,
        api_key_file: None,
        context_window: Some(200_000),
        max_tokens: Some(1024),
        reserved_for_output: Some(1024),
        default_reasoning: ReasoningEffort::High,
        reasoning_efforts: Some(vec![ReasoningEffort::High]),
    };
    let mut assembly = profile.assembly_input(Default::default());
    assembly.api_key = Some("test-provider-key".into());
    let input = UserModelInput::prepare(assembly).unwrap();
    let settings = UserModelSettings {
        token_budget: profile.token_budget(),
        compact: Default::default(),
        kvcache_enabled: false,
        kvcache_debug_enabled: false,
    };
    let error = ControlledModel(&profile, Some((&input, &settings)), Default::default())
        .resolve(
            Arc::new(Mutex::new(TurnUsage::default())),
            ControlledLimits::default(),
        )
        .await
        .err()
        .expect("incompatible Anthropic output limit");
    assert_eq!(
        error.to_string(),
        "configuration error: Anthropic reasoning effort requires at least 2048 output tokens, got 1024"
    );
}

#[tokio::test]
async fn dropping_prompt_restores_session_tools() {
    use agent_contracts::tool::ToolRegistryBuilder;
    use agent_types::common::ids::ToolName;
    use agent_types::events::{LoopEndSummary, ToolResultEvent};
    use agent_types::tool::{ToolRegistryConfig, ToolVisibilityConfig};
    use tokio::sync::Notify;
    use tool::ToolRegistryBuilderImpl;

    #[derive(Default)]
    struct TurnStarted(Notify);

    impl LoopEventSink for TurnStarted {
        fn on_turn_start(&self, _: &AgentId, _: u32) {
            self.0.notify_one();
        }
        fn on_assistant_message(&self, _: &AgentId, _: &str) {}
        fn on_tool_result(&self, _: &AgentId, _: &ToolResultEvent) {}
        fn on_loop_end(&self, _: &AgentId, _: &LoopEndSummary) {}
    }

    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().to_path_buf();
    let credential = cwd.join("key");
    std::fs::write(&credential, "test-key").unwrap();
    let profile = ControlledModelProfile {
        provider: "openai".into(),
        model: "test-model".into(),
        api_base: Some("http://127.0.0.1:1/v1/chat/completions".into()),
        api_key_env: None,
        api_key_file: Some(credential),
        context_window: None,
        max_tokens: None,
        reserved_for_output: None,
        default_reasoning: ReasoningEffort::Default,
        reasoning_efforts: None,
    };
    let id = "dropped-prompt";
    let tools = ToolRegistryBuilderImpl::new()
        .with_sources(vec![Box::new(BuiltinToolSource::new(Default::default()))])
        .with_config(ToolRegistryConfig {
            visibility: ToolVisibilityConfig {
                per_agent_allowed_tools: [(
                    AgentId("main".into()),
                    vec![ToolName("todo_write".into())],
                )]
                .into(),
            },
        })
        .build()
        .unwrap();
    let session = ControlledSession::open_bound(
        id.into(),
        cwd.clone(),
        &profile,
        ControlledLimits::default(),
        Arc::new(TextOnlyBackend {
            session_id: id.into(),
            root: BackendPath::from_raw(cwd.to_str().unwrap()),
        }),
        Arc::from(tools),
        ControlledRole::default(),
        PortableContext::default(),
    )
    .await
    .unwrap();
    session.resolver.model.write().await.provider = Arc::new(LlmProviderWrapper::new(
        Arc::new(TimesOutThenReplies {
            attempts: Default::default(),
            pending_attempts: 1,
            max_tokens: Default::default(),
            capabilities: ProviderCapabilities {
                supports_streaming: true,
                supports_tool_calls: false,
                supports_json_mode: false,
                max_context_window: 4096,
                model_name: "test-model".into(),
            },
        }),
        None,
        None,
    ));

    let cancel = CancellationToken::new();
    let started = Arc::new(TurnStarted::default());
    let mut prompt = Box::pin(session.prompt(
        "hello".into(),
        Vec::new(),
        ReasoningEffort::Default,
        started.clone(),
        cancel.clone(),
    ));
    tokio::select! {
        _ = started.0.notified() => {}
        _ = &mut prompt => panic!("the prompt completed before the turn started"),
    }
    let input = SessionRuntimeBuildInput::from_open_request(&session.entry);
    let resolve_tool_names = || async {
        session
            .resolver
            .resolve(&input, None)
            .await
            .unwrap()
            .tool_registry
            .unwrap()
            .filter_for(&AgentId("main".into()))
            .visible_tools()
            .into_iter()
            .map(|spec| spec.name().0.clone())
            .collect::<Vec<_>>()
    };
    assert!(resolve_tool_names().await.is_empty());
    drop(prompt);
    assert_eq!(resolve_tool_names().await, ["todo_write"]);

    cancel.cancel();
    session.close().await.unwrap();
}

#[tokio::test]
async fn portable_context_uses_fresh_runtime_and_todo_identities() {
    use super::super::controlled_state::{PortableTodo, PortableTodoStatus};

    let temp = tempfile::tempdir().unwrap();
    let credential = temp.path().join("key");
    std::fs::write(&credential, "test-key").unwrap();
    let profile = ControlledModelProfile {
        provider: "openai".into(),
        model: "test-model".into(),
        api_base: Some("http://127.0.0.1:1/v1/chat/completions".into()),
        api_key_env: None,
        api_key_file: Some(credential),
        context_window: None,
        max_tokens: None,
        reserved_for_output: None,
        default_reasoning: ReasoningEffort::Default,
        reasoning_efforts: None,
    };
    let mut sessions = Vec::new();
    for id in ["restored-a", "restored-b"] {
        let session = ControlledSession::open(
            id.into(),
            temp.path().to_owned(),
            &profile,
            ControlledLimits::default(),
            ControlledRole::default(),
            PortableContext {
                messages: Vec::new(),
                responses: None,
                plan: vec![PortableTodo {
                    id: Some("task".into()),
                    content: "saved todo".into(),
                    status: PortableTodoStatus::Pending,
                }],
            },
        )
        .await
        .unwrap();
        let record = session.store.load(id).await.unwrap();
        assert_eq!(record.session_id, id);
        assert_eq!(record.conversation_id, id);
        assert_eq!(record.loop_state.unwrap().session_id, id);
        assert_eq!(checkpoint_todos(id)[0].content, "saved todo");
        let resolved = session
            .resolver
            .resolve(
                &SessionRuntimeBuildInput::from_open_request(&session.entry),
                None,
            )
            .await
            .unwrap();
        assert_eq!(resolved.descriptor.max_turns, Some(0));
        assert_eq!(resolved.descriptor.token_budget.reserved_for_output, 2048);
        assert_eq!(
            resolved.llm_provider.request_policy().unwrap().max_tokens,
            None
        );
        sessions.push(session);
    }
    sessions[0].close().await.unwrap();
    assert!(checkpoint_todos("restored-a").is_empty());
    assert_eq!(checkpoint_todos("restored-b")[0].content, "saved todo");
    sessions[1].close().await.unwrap();
}

#[tokio::test]
async fn duplicate_controlled_binding_preserves_the_original_lease() {
    let manager = BackendManager::new_controlled();
    let session_id = "controlled";
    let binding = |id: &str| {
        let root = BackendPath::from_raw("/client/workspace");
        let instance = BackendInstance {
            backend_id: BackendId(id.into()),
            provider: BackendProviderKind("acp".into()),
            instance_id: BackendInstanceId(id.into()),
            session_id: session_id.into(),
            state: BackendLifecycleState::Active,
            workspace_root: root.clone(),
            endpoint: None,
            snapshot: None,
            capabilities: Default::default(),
            resources: Default::default(),
            metadata: serde_json::Value::Null,
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        let backend = Arc::new(TextOnlyBackend {
            session_id: id.into(),
            root,
        });
        (instance, backend)
    };
    let (original, backend) = binding("original");
    manager.bind_controlled(original, backend).await.unwrap();
    let lease = manager.lease_bound_session(session_id).await.unwrap();

    let (replacement, backend) = binding("replacement");
    let error = manager
        .bind_controlled(replacement, backend)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        crate::backend::BackendError::Conflict { message }
            if message == "controlled session controlled already has an operation backend binding"
    ));
    let current = manager.lease_bound_session(session_id).await.unwrap();
    assert_eq!(current.instance().backend_id.0, "original");
    assert!(Arc::ptr_eq(&lease.backend(), &current.backend()));
}

fn credential_profile(provider: &str, base: Option<&str>) -> ControlledModelProfile {
    serde_json::from_value(serde_json::json!({
        "provider": provider, "model": "fixture", "api_base": base
    }))
    .unwrap()
}

#[test]
fn blank_credentials_do_not_match_or_redact_text() {
    let keys = SessionCredentials::default();
    for blank in ["", " ", "\t"] {
        keys.protect(blank);
        keys.model_key(blank, &credential_profile("ollama", None));
    }
    let mut text = "a b\tc".to_owned();
    assert!(!keys.contains(&serde_json::json!(text)));
    assert!(!keys.redact(&mut text));
    assert_eq!(text, "a b\tc");
}

#[test]
fn tool_input_redaction_reports_changes_and_visits_every_field() {
    let keys = SessionCredentials::default();
    keys.protect("12345");
    let mut input = serde_json::json!([{"12345": "key=12345"}, 12345]);
    assert!(keys.redact_input(&mut input).unwrap());
    assert_eq!(input, serde_json::json!([{"*****": "key=*****"}, "*****"]));
    assert!(!keys.redact_input(&mut input).unwrap());
    let mut collision = serde_json::json!({"12345": 1, "*****": 2});
    assert!(keys.redact_input(&mut collision).is_err());
}

#[test]
fn model_placeholders_do_not_mask_code_or_exempt_short_secrets() {
    let keys = SessionCredentials::default();
    let mut code = "ollama local host=localhost test cargo test".to_owned();
    for key in ["test", "local", "ollama"] {
        keys.model_key(key, &credential_profile("ollama", None));
    }
    assert!(!keys.redact(&mut code));
    keys.model_key("k9!", &credential_profile("ollama", None));
    keys.protect("test");
    let mut output = "test k9!".to_owned();
    assert!(!SessionCredentials::default().redact(&mut output));
    assert!(keys.redact(&mut output));
    assert_eq!(output, "**** ***");
}

#[test]
fn only_loopback_model_keys_allow_placeholders() {
    let keys = SessionCredentials::default();
    let mut text = "Run a local test".to_owned();
    for base in [
        "http://127.0.0.1:11434",
        "http://[::1]",
        "unix:///run/model.sock",
    ] {
        let local = credential_profile("openai", Some(base));
        keys.model_key("test", &local);
        keys.model_key("local", &local);
        assert!(!keys.redact(&mut text));
    }
    let remote = credential_profile("ollama", Some("https://localhost.example"));
    for key in ["test", "local"] {
        keys.model_key(key, &remote);
        keys.model_key(key, &credential_profile("ollama", None));
    }
    assert!(keys.contains(&Value::String(text.clone())));
    assert!(keys.redact(&mut text));
    assert_eq!(text, "Run a ***** ****");
}

#[test]
fn credentials_in_json_tool_output_match_raw_and_escaped_text() {
    let keys = SessionCredentials::default();
    let secret = "key\"with\\slash\nend";
    keys.protect(secret);
    let encoded = serde_json::json!({"key": secret}).to_string();
    assert!(keys.contains(&Value::String(encoded.clone())));
    let mut output = format!("{secret} {encoded}");
    assert!(keys.redact(&mut output));
    assert!(!keys.contains(&Value::String(output)));
}
