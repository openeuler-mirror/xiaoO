// P0-3 回归：压缩改写模型可见内容后，`last_token_usage` 描述已不存在的历史，
// 同一 turn 不得再注入压缩前的真实用量与收敛指令。

/// 截断历史的压缩桩，触发 `content_changed`。
struct HistoryRewritingPipeline;

#[async_trait]
impl CompressionPipeline for HistoryRewritingPipeline {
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
    ) -> Result<agent_types::compression::CompressedView, agent_contracts::CompressionError> {
        let mut messages = messages.to_vec();
        messages.truncate(1);
        Ok(agent_types::compression::CompressedView {
            messages,
            removed_count: 1,
            summary: None,
            updated_meta: meta.clone(),
            estimated_tokens: 0,
        })
    }
}

fn real_usage(prompt_tokens: usize, total_tokens: usize) -> agent_types::outcome::TokenUsage {
    agent_types::outcome::TokenUsage {
        prompt_tokens,
        completion_tokens: total_tokens.saturating_sub(prompt_tokens),
        total_tokens,
        ..Default::default()
    }
}

fn budget_snippet(
    snippets: &[agent_types::context::prompt::MemorySnippet],
) -> Option<&agent_types::context::prompt::MemorySnippet> {
    snippets.iter().find(|snippet| snippet.source == "budget")
}

fn compacted_snippets(
    snippets: &[agent_types::context::prompt::MemorySnippet],
) -> Vec<&agent_types::context::prompt::MemorySnippet> {
    snippets
        .iter()
        .filter(|snippet| snippet.source == "compacted")
        .collect()
}

fn horizon_snippet(ctx: &LoopContext<'_>) -> String {
    live_context_snippets(ctx)
        .into_iter()
        .find(|snippet| snippet.source == "horizon")
        .map(|snippet| snippet.content)
        .expect("horizon must render near the turn cap")
}

#[tokio::test]
async fn compaction_suppresses_pre_compaction_budget_view() {
    let provider = wrapped(Arc::new(StreamingTestProvider::new()));
    let mut snapshot = test_runtime(provider).snapshot();
    snapshot.compression_pipeline = Arc::new(HistoryRewritingPipeline);
    let estimator = UnifiedTokenEstimator::new();
    let mut state = LoopState::new("budget-view".into());
    *state.messages.write() = vec![
        ChatMessage::user("task"),
        ChatMessage::text(MessageRole::Assistant, "earlier work", 0),
    ];
    state.last_token_usage = real_usage(4_000, 4_100);
    let mut ctx = loop_context(
        snapshot,
        &mut state,
        AgentLoopInput::new("task"),
        &estimator,
    );

    compress(&mut ctx, CompressionTrigger::PreCheckExceeded)
        .await
        .expect("forced compression should succeed");

    assert!(
        ctx.state.last_token_usage_stale,
        "a rewritten history invalidates the provider's real usage"
    );
    assert!(ctx.turn.compacted_this_turn);

    let after = live_context_snippets(&ctx);
    assert!(
        budget_snippet(&after).is_none(),
        "a stale usage must not be injected as the current window occupancy"
    );
    let resets = compacted_snippets(&after);
    assert_eq!(
        resets.len(),
        1,
        "the compaction turn carries exactly one reset reminder"
    );
    assert!(resets[0].content.contains("context was compacted"));
    assert!(resets[0].content.contains("no longer exists"));
}

#[tokio::test]
async fn bookkeeping_only_compression_keeps_budget_view() {
    let provider = wrapped(Arc::new(StreamingTestProvider::new()));
    let mut snapshot = test_runtime(provider).snapshot();
    snapshot.compression_pipeline = Arc::new(BookkeepingOnlyPipeline);
    let window = snapshot.token_budget_config.total_budget;
    let estimator = UnifiedTokenEstimator::new();
    let mut state = LoopState::new("budget-view-bookkeeping".into());
    *state.messages.write() = long_tool_history(&estimator);
    state.last_token_usage = real_usage(4_000, 4_100);
    let mut ctx = loop_context(
        snapshot,
        &mut state,
        AgentLoopInput::new("task"),
        &estimator,
    );

    compress(&mut ctx, CompressionTrigger::PreCheckExceeded)
        .await
        .expect("forced compression should succeed");

    assert!(!ctx.state.last_token_usage_stale);
    assert!(!ctx.turn.compacted_this_turn);
    let snippets = live_context_snippets(&ctx);
    let budget = budget_snippet(&snippets).expect("unchanged model input keeps the real usage");
    assert!(budget.content.contains(&format!("4000/{window}")));
    assert!(compacted_snippets(&snippets).is_empty());
}

#[test]
fn budget_view_reports_real_usage_and_demands_breakpoints_when_full() {
    // 3000/4096 ≈ 73%，低于 75% 的 "running full" 阈值；4000/4096 ≈ 97% 高于阈值。
    for (prompt_tokens, full) in [(3_000, false), (4_000, true)] {
        let provider = wrapped(Arc::new(StreamingTestProvider::new()));
        let mut snapshot = test_runtime(provider).snapshot();
        // 关掉 horizon，只观察 budget 片段。
        snapshot.max_turns = 0;
        let window = snapshot.token_budget_config.total_budget;
        let estimator = UnifiedTokenEstimator::new();
        let mut state = LoopState::new("budget-view".into());
        state.messages.write().push(ChatMessage::user("task"));
        state.last_token_usage = real_usage(prompt_tokens, prompt_tokens + 100);
        let ctx = loop_context(
            snapshot,
            &mut state,
            AgentLoopInput::new("task"),
            &estimator,
        );

        let snippets = live_context_snippets(&ctx);
        let budget = budget_snippet(&snippets).expect("real usage must render");
        assert!(budget.content.contains(&format!("{prompt_tokens}/{window}")));
        assert_eq!(budget.content.contains("running full"), full);
        if full {
            assert!(budget.content.contains("before you finish"));
            assert!(budget.content.contains("pending work and breakpoints"));
            assert!(
                !budget.content.contains("converge and finish"),
                "a full window must not order an unconditional finish"
            );
        } else {
            assert!(budget.content.contains("~73% used"));
        }
        assert!(compacted_snippets(&snippets).is_empty());
    }
}

#[test]
fn horizon_reports_cumulative_tokens_and_drops_them_when_stale() {
    let provider = wrapped(Arc::new(StreamingTestProvider::new()));
    let mut snapshot = test_runtime(provider).snapshot();
    snapshot.max_turns = 6;
    let estimator = UnifiedTokenEstimator::new();
    let mut state = LoopState::new("horizon-view".into());
    state.messages.write().push(ChatMessage::user("task"));
    state.last_token_usage = real_usage(4_000, 4_100);
    state.token_usage = real_usage(9_000, 12_345);
    let ctx = loop_context(
        snapshot,
        &mut state,
        AgentLoopInput::new("task"),
        &estimator,
    );

    let fresh = horizon_snippet(&ctx);
    assert!(fresh.contains("- turn: 1/6 (5 remaining)"));
    assert!(
        fresh.contains("tokens used so far: ~12345"),
        "the horizon must report the cumulative task usage, not the last request"
    );
    assert!(!fresh.contains("4100"));

    ctx.state.last_token_usage_stale = true;
    let stale = horizon_snippet(&ctx);
    assert!(stale.contains("- turn: 1/6 (5 remaining)"));
    assert!(
        !stale.contains("tokens used so far"),
        "a stale usage must not be rendered as current"
    );
}

#[test]
fn restored_state_marks_usage_stale_and_omits_budget_view() {
    let mut state = LoopState::new("budget-view-restore".into());
    state.messages.write().push(ChatMessage::user("task"));
    state.last_token_usage = real_usage(4_000, 4_100);
    assert!(!state.last_token_usage_stale);

    let mut restored = LoopState::from_snapshot(
        state.to_snapshot(),
        tokio_util::sync::CancellationToken::new(),
    );
    assert!(
        restored.last_token_usage_stale,
        "a restored history must not carry the pre-restore real usage as current"
    );

    let provider = wrapped(Arc::new(StreamingTestProvider::new()));
    let estimator = UnifiedTokenEstimator::new();
    let ctx = loop_context(
        test_runtime(provider).snapshot(),
        &mut restored,
        AgentLoopInput::new("task"),
        &estimator,
    );
    let snippets = live_context_snippets(&ctx);
    assert!(budget_snippet(&snippets).is_none());
}
