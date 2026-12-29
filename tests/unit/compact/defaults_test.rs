use super::*;
use crate::CompactionPolicy;
use agent_contracts::{LlmProvider, ProviderCapabilities, TokenEstimator, UnifiedTokenEstimator};
use agent_llm::ChatMessageExt;
use agent_types::{
    compression::ContextSeverity, ChatMessage, CompressionMeta, ContentBlock, LlmError, LlmRequest,
    LlmResponse, MessageRole, StreamChunk, TokenBudgetConfig,
};
use async_trait::async_trait;
use std::sync::Arc;

/// Minimal no-op provider: `analyze` never calls the LLM, so this is safe
/// to use when only exercising the analyzer side of the pipeline.
struct NoopLlmProvider;

#[async_trait]
impl LlmProvider for NoopLlmProvider {
    async fn complete(&self, _request: &LlmRequest) -> Result<LlmResponse, LlmError> {
        Err(LlmError::ProviderNotFound("NoopLlmProvider".to_string()))
    }

    async fn complete_stream(
        &self,
        _request: &LlmRequest,
        _on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        Err(LlmError::ProviderNotFound("NoopLlmProvider".to_string()))
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        // `analyze` does not read capabilities; a static placeholder is
        // enough for tests that never invoke the LLM.
        static CAPS: std::sync::OnceLock<ProviderCapabilities> = std::sync::OnceLock::new();
        CAPS.get_or_init(|| ProviderCapabilities {
            supports_streaming: false,
            supports_tool_calls: false,
            supports_json_mode: false,
            max_context_window: 0,
            model_name: "noop".to_string(),
        })
    }
}

fn wrapper() -> Arc<LlmProviderWrapper> {
    Arc::new(LlmProviderWrapper::new(
        Arc::new(NoopLlmProvider) as Arc<dyn LlmProvider>,
        None,
        None,
    ))
}

fn large_messages() -> Vec<ChatMessage> {
    // ~200k chars -> well above any history_limit derived from a small
    // total_budget, so a real ContextManager MUST report Blocking.
    let big = "x".repeat(200_000);
    vec![ChatMessage::new(
        MessageRole::User,
        vec![ContentBlock::Text { text: big }],
        None,
        0,
        None,
    )]
}

/// Regression guard: `build_context_manager(None, _)` MUST yield a real
/// `ContextManager`, NOT a `PassthroughCompressionPipeline`. The passthrough
/// analyzer hard-codes `severity = Normal` / `should_compact = false`, so
/// observing `Blocking` here proves the no-op fallback is gone.
#[tokio::test]
async fn none_overrides_builds_real_context_manager() {
    let pipeline = build_context_manager(None, wrapper()).expect("must build with defaults");

    let budget = TokenBudgetConfig {
        total_budget: 4096,
        reserved_for_output: 512,
        reserved_for_system: 256,
        hard_limit_ratio: 1.0,
    };
    let policy = CompactionPolicy::from_budget(&budget);

    let messages = large_messages();
    let analysis = pipeline.analyze(&messages, &policy);

    assert!(
        analysis.should_compact,
        "real ContextManager must flag should_compact on oversized input"
    );
    assert_eq!(
        analysis.severity,
        ContextSeverity::Blocking,
        "severity must be Blocking for oversized input, got {:?}",
        analysis.severity
    );
}

/// Overrides take effect: a tiny `blocking_ratio` keeps the same pipeline
/// shape but lowers the threshold so even a modest message trips Blocking.
#[tokio::test]
async fn overrides_are_applied() {
    let overrides = CompactOverrides {
        auto_compact_ratio: Some(0.2),
        blocking_ratio: Some(0.3),
        ..Default::default()
    };
    let pipeline =
        build_context_manager(Some(&overrides), wrapper()).expect("must build with overrides");

    let budget = TokenBudgetConfig {
        total_budget: 4096,
        reserved_for_output: 512,
        reserved_for_system: 256,
        hard_limit_ratio: 1.0,
    };
    let policy = CompactionPolicy::from_budget(&budget);

    let messages = large_messages();
    let analysis = pipeline.analyze(&messages, &policy);
    assert!(
        analysis.should_compact,
        "lowered thresholds must still flag oversized input"
    );
}

struct SummaryProvider {
    capabilities: ProviderCapabilities,
    responses: std::sync::Mutex<std::collections::VecDeque<(agent_types::StopReason, String)>>,
    requests: std::sync::Mutex<Vec<LlmRequest>>,
}

impl SummaryProvider {
    fn scripted(json: bool, responses: Vec<(agent_types::StopReason, String)>) -> Arc<Self> {
        Self::with_window(json, 128_000, responses)
    }

    fn with_window(
        json: bool,
        window: usize,
        responses: Vec<(agent_types::StopReason, String)>,
    ) -> Arc<Self> {
        Arc::new(Self {
            capabilities: ProviderCapabilities {
                supports_streaming: true,
                supports_tool_calls: false,
                supports_json_mode: json,
                max_context_window: window,
                model_name: "summary-model".into(),
            },
            responses: std::sync::Mutex::new(responses.into()),
            requests: Default::default(),
        })
    }
}

#[async_trait]
impl LlmProvider for SummaryProvider {
    async fn complete(&self, _request: &LlmRequest) -> Result<LlmResponse, LlmError> {
        panic!("summary must use streaming completion")
    }

    async fn complete_stream(
        &self,
        request: &LlmRequest,
        _on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        assert_eq!(
            matches!(
                request.response_format,
                agent_types::ResponseFormat::JsonObject
            ),
            self.capabilities.supports_json_mode,
            "summary request must honor the provider's JSON capability"
        );
        self.requests.lock().unwrap().push(request.clone());
        let (stop_reason, text) = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected summary retry");
        Ok(LlmResponse {
            message: agent_types::AssistantMessage {
                text: Some(text),
                reasoning_content: None,
                tool_calls: vec![],
                usage: Default::default(),
                stop_reason,
            },
            kv_cache_chunk_hashes: vec![],
        })
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }
}

/// Streams a provider error, rebuilt per attempt because the wrapper may retry.
struct FailingProvider {
    capabilities: ProviderCapabilities,
    error: fn(&str) -> LlmError,
    message: String,
}

impl FailingProvider {
    fn new(window: usize, error: fn(&str) -> LlmError, message: &str) -> Arc<Self> {
        Arc::new(Self {
            capabilities: ProviderCapabilities {
                supports_streaming: true,
                supports_tool_calls: false,
                supports_json_mode: true,
                max_context_window: window,
                model_name: "failing".into(),
            },
            error,
            message: message.to_string(),
        })
    }
}

#[async_trait]
impl LlmProvider for FailingProvider {
    async fn complete(&self, _request: &LlmRequest) -> Result<LlmResponse, LlmError> {
        panic!("summary must use streaming completion")
    }

    async fn complete_stream(
        &self,
        _request: &LlmRequest,
        _on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        Err((self.error)(&self.message))
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }
}

/// One task message plus `count` distinct assistant messages of ~`chars` chars,
/// so dedupe cannot collapse the source.
fn history(count: usize, chars: usize) -> Vec<ChatMessage> {
    let mut messages = vec![ChatMessage::user("original task")];
    for i in 0..count {
        let text = format!("m{i} {}", "detail ".repeat(chars / 7));
        let mut message = ChatMessage::text(MessageRole::Assistant, text, i as u64);
        message.message_id = Some(format!("m{i}"));
        messages.push(message);
    }
    messages
}

fn policy_for(total_budget: usize) -> CompactionPolicy {
    CompactionPolicy::from_budget(&TokenBudgetConfig {
        total_budget,
        reserved_for_output: 512,
        reserved_for_system: 256,
        hard_limit_ratio: 1.0,
    })
}

/// Mirrors `ContextManager::summary_request_limit`.
fn input_ceiling(window: usize, summary_llm_max_tokens: usize) -> usize {
    window
        .saturating_sub(summary_llm_max_tokens)
        .saturating_sub((window as f64 * SUMMARY_INPUT_SAFETY_RATIO) as usize)
}

struct Run {
    provider: Arc<dyn LlmProvider>,
    overrides: Option<CompactOverrides>,
    messages: Vec<ChatMessage>,
    total_budget: usize,
    force: bool,
    meta: CompressionMeta,
}

impl Run {
    fn new(
        provider: Arc<dyn LlmProvider>,
        messages: Vec<ChatMessage>,
        total_budget: usize,
    ) -> Self {
        Self {
            provider,
            overrides: None,
            messages,
            total_budget,
            force: false,
            meta: CompressionMeta::default(),
        }
    }

    fn overrides(mut self, overrides: CompactOverrides) -> Self {
        self.overrides = Some(overrides);
        self
    }

    fn forced(mut self) -> Self {
        self.force = true;
        self
    }

    fn meta(mut self, meta: CompressionMeta) -> Self {
        self.meta = meta;
        self
    }

    async fn compress(
        self,
    ) -> Result<agent_types::compression::CompressedView, agent_contracts::CompressionError> {
        let pipeline = build_context_manager(
            self.overrides.as_ref(),
            Arc::new(LlmProviderWrapper::new(self.provider, None, None)),
        )
        .unwrap();
        pipeline
            .compress(
                &self.messages,
                &policy_for(self.total_budget),
                &self.meta,
                self.force,
                None,
            )
            .await
    }
}

fn valid_summary() -> String {
    r#"{"previous_context":[],"new_context":["Keep concrete decisions."]}"#.to_string()
}

async fn compact_with_capability(
    json: bool,
    response: &str,
) -> Result<agent_types::compression::CompressedView, agent_contracts::CompressionError> {
    Run::new(
        SummaryProvider::scripted(
            json,
            vec![(agent_types::StopReason::EndTurn, response.into())],
        ),
        history(10, 7000),
        20_000,
    )
    .compress()
    .await
}

#[tokio::test]
async fn incomplete_summaries_retry_once_with_a_smaller_target_and_the_same_ceiling() {
    use agent_types::StopReason::{EndTurn, MaxTokens};
    let valid = r#"{"previous_context":[],"new_context":["resume the task"]}"#;
    let partial = r#"{"previous_context":[],"new_context":["private"#;
    for first in [
        (MaxTokens, partial.into()),
        (MaxTokens, valid.to_string()),
        (EndTurn, partial.into()),
    ] {
        let provider = SummaryProvider::scripted(true, vec![first, (EndTurn, valid.into())]);
        let overrides = CompactOverrides {
            summary_max_tokens: Some(768),
            ..Default::default()
        };
        let result = Run::new(provider.clone(), history(10, 7000), 20_000)
            .overrides(overrides)
            .compress()
            .await
            .unwrap();
        assert!(result.summary.unwrap().contains("resume the task"));
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for (request, target) in requests.iter().zip([768, 384]) {
            assert_eq!(request.max_tokens, Some(DEFAULT_SUMMARY_LLM_MAX_TOKENS));
            let ContentBlock::Text { text } = &request.messages[1].blocks[0] else {
                panic!()
            };
            assert!(text.contains(&target.to_string()));
            assert!(!text.contains("private"));
        }
    }
}

#[tokio::test]
async fn the_summary_request_is_measured_as_sent_and_shrunk_to_fit() {
    for (window, unshrunk) in [(20_000, true), (8_000, false)] {
        let provider = SummaryProvider::with_window(
            true,
            window,
            vec![(agent_types::StopReason::EndTurn, valid_summary())],
        );
        let view = Run::new(provider.clone(), history(10, 7000), window)
            .compress()
            .await
            .unwrap();
        assert!(view.summary.unwrap().contains("Keep concrete decisions."));

        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "the request must be sent");
        let sent = UnifiedTokenEstimator::new()
            .estimate_request(&requests[0])
            .total_tokens();
        let ceiling = input_ceiling(window, DEFAULT_SUMMARY_LLM_MAX_TOKENS);
        assert!(
            sent <= ceiling,
            "{sent} must fit the {ceiling} ceiling of a {window} window"
        );
        assert_eq!(sent > 5_000, unshrunk, "unexpected source size {sent}");
    }
}

#[tokio::test]
async fn a_source_that_cannot_fit_is_refused_instead_of_sent() {
    let window = 8_000;
    let provider = SummaryProvider::with_window(true, window, Vec::new());
    let view = Run::new(provider.clone(), history(40, 2000), window)
        .forced()
        .compress()
        .await
        .expect("a forced pass must degrade instead of failing");
    assert!(
        provider.requests.lock().unwrap().is_empty(),
        "an unsendable summary request must never reach the provider"
    );
    let summary = view
        .summary
        .expect("a degraded pass still reports a summary");
    assert!(
        summary.contains("summary input exceeds the model window"),
        "{summary}"
    );
}

/// Keeps the previous summary and never leaks provider diagnostics.
#[tokio::test]
async fn a_failed_summary_degrades_a_forced_pass_without_leaking_details() {
    let meta = CompressionMeta {
        last_compact_turn: Some(3),
        compact_summary: Some(
            "Conversation summary:\n- Scope: 1 compacted message(s).\n- Newly compacted context:\n  - keep the pending migration"
                .to_string(),
        ),
    };
    for error in [
        (|message: &str| LlmError::ApiError(message.to_string())) as fn(&str) -> LlmError,
        |message: &str| LlmError::ContextLengthExceeded {
            message: message.to_string(),
        },
    ] {
        let provider = FailingProvider::new(128_000, error, "private");
        let view = Run::new(provider, history(10, 7000), 128_000)
            .forced()
            .meta(meta.clone())
            .compress()
            .await
            .expect("a forced pass must degrade instead of failing");
        assert!(view.removed_count > 0);
        let summary = view.summary.expect("a degraded pass reports a summary");
        assert!(
            summary.contains("No model summary was generated"),
            "{summary}"
        );
        assert!(summary.contains("keep the pending migration"), "{summary}");
        assert!(!summary.contains("private"), "{summary}");
        assert!(view.messages.iter().any(|message| message.blocks.iter().any(
            |block| matches!(block, ContentBlock::Text { text } if text.starts_with("auto_compact:\n"))
        )));
        // The original task message is never a candidate.
        assert_eq!(
            view.messages[0].blocks,
            ChatMessage::user("original task").blocks
        );
        assert_eq!(view.updated_meta.last_compact_turn, Some(4));
    }
}

#[tokio::test]
async fn sendable_summary_input_too_large_is_not_silently_degraded() {
    // 40 x ~1600-char assistant messages are inside the auto-compact window and
    // still sendable (estimated < input_budget), but the summary request with
    // the default 4096-token reserve exceeds the summary input ceiling.
    let provider = SummaryProvider::scripted(
        true,
        vec![(agent_types::StopReason::EndTurn, valid_summary())],
    );
    let error = Run::new(provider.clone(), history(40, 1600), 20_000)
        .compress()
        .await
        .expect_err("a sendable request must keep the summary input error, not degrade");
    assert!(
        error.to_string().contains("summary input too large"),
        "{error}"
    );
    assert!(
        provider.requests.lock().unwrap().is_empty(),
        "an oversized summary request must never reach the provider"
    );
}

#[tokio::test]
async fn an_empty_candidate_window_still_reports_forced_insufficiency() {
    let provider = SummaryProvider::scripted(true, Vec::new());
    let error = Run::new(provider.clone(), vec![ChatMessage::user("only")], 128_000)
        .forced()
        .compress()
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("no compactable history"),
        "{error}"
    );
    assert!(provider.requests.lock().unwrap().is_empty());
}

/// Degrading would drop history for nothing, so the error surfaces.
#[tokio::test]
async fn invalid_summary_is_reported_in_both_modes_when_the_request_still_fits() {
    // 16k history tokens inside a 19.5k input budget: AutoCompact, sendable.
    for json in [false, true] {
        let provider = SummaryProvider::scripted(
            json,
            vec![(agent_types::StopReason::EndTurn, "not JSON".into())],
        );
        let overrides = CompactOverrides {
            summary_llm_max_tokens: Some(512),
            ..Default::default()
        };
        let error = Run::new(provider.clone(), history(40, 1600), 20_000)
            .overrides(overrides)
            .compress()
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("summary parse failed"),
            "{error}"
        );
        assert_eq!(provider.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn compression_errors_exclude_provider_details() {
    let error = agent_contracts::CompressionError::from(crate::CompactError::Llm(
        LlmError::ApiError("private".into()),
    ));
    assert!(!error.to_string().contains("private"));
}

#[tokio::test]
async fn summary_format_is_kept_with_and_without_json_mode() {
    let plain = valid_summary();
    let fenced = format!("```json\n{plain}\n```");
    for (json, text) in [
        (false, plain.as_str()),
        (false, fenced.as_str()),
        (true, plain.as_str()),
    ] {
        let view = compact_with_capability(json, text).await.unwrap();
        assert!(view.removed_count > 0);
        let summary = view.summary.unwrap();
        assert!(summary.starts_with("Conversation summary:\n"), "{summary}");
        assert!(summary.contains("Keep concrete decisions."), "{summary}");
        assert_eq!(
            view.messages[0].blocks,
            ChatMessage::user("original task").blocks
        );
        assert!(view.messages.iter().any(|message| message.blocks.iter().any(
            |block| matches!(block, ContentBlock::Text { text } if text.starts_with("auto_compact:\n"))
        )));
    }
}

/// Budget statements never survive into history, unless they are all we have.
#[tokio::test]
async fn context_budget_statements_never_freeze_into_history() {
    for (response, all_budget_lines) in [
        (
            r#"{"previous_context":[],"new_context":["the context window is 86% used, so the token budget is nearly gone","Keep concrete decisions."]}"#,
            false,
        ),
        (
            r#"{"previous_context":[],"new_context":["the context window is 86% used","only 2 remaining turns"]}"#,
            true,
        ),
    ] {
        let provider = SummaryProvider::scripted(
            true,
            vec![(agent_types::StopReason::EndTurn, response.into())],
        );
        let view = Run::new(provider.clone(), history(10, 7000), 20_000)
            .compress()
            .await
            .unwrap();
        let summary = view.summary.expect("a summary");
        assert_eq!(summary.contains("86% used"), all_budget_lines, "{summary}");
        assert_eq!(
            summary.contains("Keep concrete decisions."),
            !all_budget_lines,
            "{summary}"
        );
        assert!(summary.contains("- Framework note:"), "{summary}");

        let requests = provider.requests.lock().unwrap();
        let ContentBlock::Text { text } = &requests[0].messages[0].blocks[0] else {
            panic!("the summary request must open with a system message")
        };
        assert!(
            text.contains("Never state, infer or preserve context usage"),
            "{text}"
        );
    }
}

#[tokio::test]
async fn the_framework_note_is_not_fed_back_as_previous_context() {
    let meta = CompressionMeta {
        last_compact_turn: Some(1),
        compact_summary: Some(
            "Conversation summary:\n- Framework note: synthetic note.\n- Scope: 1 compacted message(s).\n- Newly compacted context:\n  - keep the pending migration"
                .to_string(),
        ),
    };
    let provider = SummaryProvider::scripted(
        true,
        vec![(agent_types::StopReason::EndTurn, valid_summary())],
    );
    let view = Run::new(provider.clone(), history(10, 7000), 20_000)
        .meta(meta)
        .compress()
        .await
        .unwrap();
    let summary = view.summary.expect("a summary");
    assert_eq!(summary.matches("- Framework note:").count(), 1, "{summary}");

    let requests = provider.requests.lock().unwrap();
    let ContentBlock::Text { text } = &requests[0].messages[1].blocks[0] else {
        panic!("the summary request must carry a user message")
    };
    assert!(!text.contains("Framework note"), "{text}");
}

#[tokio::test]
async fn invalid_history_budget_surfaces_through_the_compression_pipeline() {
    let pipeline = build_context_manager(None, wrapper()).unwrap();
    // Only an invalid budget *shape* errors; no history headroom is a runtime matter.
    let policy = CompactionPolicy {
        total_budget: 0,
        reserved_for_output: 0,
        reserved_for_system: 512,
        hard_limit_ratio: 0.9,
    };
    let messages = vec![ChatMessage::user("a native prompt")];
    let analysis = pipeline.analyze(&messages, &policy);
    assert_eq!(analysis.severity, ContextSeverity::Blocking);
    assert!(analysis.should_compact);
    assert_eq!(analysis.available_tokens, 0);

    let error = pipeline
        .compress(&messages, &policy, &Default::default(), false, None)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("total_budget must be greater than zero"),
        "{error}"
    );
}

/// The attempt timeout defaults to 600s, and legacy budgets backfill the default.
#[test]
fn attempt_timeout_defaults_to_600_secs() {
    assert_eq!(default_summary_llm_attempt_timeout_secs(), 600);
    let legacy = serde_json::json!({
        "max_summary_tokens": 1024,
        "preserve_tail_messages": 4,
    });
    let budget: crate::SummaryCompressionBudget =
        serde_json::from_value(legacy).expect("legacy budget must deserialize");
    assert_eq!(budget.llm_attempt_timeout_secs, 600);
}

/// Zero timeout is rejected before any LLM call.
#[test]
fn zero_attempt_timeout_is_rejected() {
    let overrides = CompactOverrides {
        summary_llm_attempt_timeout_secs: Some(0),
        ..Default::default()
    };
    let error = build_context_manager(Some(&overrides), wrapper())
        .err()
        .expect("zero attempt timeout must be rejected");
    assert!(
        error.to_string().contains("llm_attempt_timeout_secs"),
        "{error}"
    );
}

struct StalledProvider;

#[async_trait]
impl LlmProvider for StalledProvider {
    async fn complete(&self, _: &LlmRequest) -> Result<LlmResponse, LlmError> {
        unreachable!("summary must use streaming completion")
    }

    async fn complete_stream(
        &self,
        _: &LlmRequest,
        _: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        std::future::pending().await
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        static CAPS: std::sync::OnceLock<ProviderCapabilities> = std::sync::OnceLock::new();
        CAPS.get_or_init(|| ProviderCapabilities {
            supports_streaming: true,
            supports_tool_calls: false,
            supports_json_mode: false,
            max_context_window: 128_000,
            model_name: "stalled".into(),
        })
    }
}

/// The timeout hint without degrading, the categorical reason with it.
#[tokio::test(start_paused = true)]
async fn stalled_summary_provider_surfaces_timeout_hint() {
    let overrides = CompactOverrides {
        summary_llm_attempt_timeout_secs: Some(1),
        summary_llm_max_tokens: Some(512),
        ..Default::default()
    };
    let error = Run::new(Arc::new(StalledProvider), history(40, 1600), 20_000)
        .overrides(overrides.clone())
        .compress()
        .await
        .unwrap_err();
    let text = error.to_string();
    assert!(
        text.contains("llm error: LLM request failed after 2 attempts: timeout"),
        "{text}"
    );
    assert!(text.contains("summary LLM attempt timeout is 1s"), "{text}");
    assert!(
        text.contains("[compact] summary_llm_attempt_timeout_secs"),
        "{text}"
    );

    let view = Run::new(Arc::new(StalledProvider), history(10, 7000), 128_000)
        .overrides(overrides)
        .forced()
        .compress()
        .await
        .expect("a forced pass must degrade instead of failing");
    assert!(view.summary.unwrap().contains("summary request timed out"));
}
