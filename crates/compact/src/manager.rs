use std::{io::Write, sync::Arc};

use agent_contracts::{
    CompressionError, CompressionPipeline, RequestEstimate, RequestTokenCaliber, TokenBudgetPolicy,
    TokenEstimator,
};
use agent_llm::{ChatMessageExt, CompletionConfigExt};
use agent_types::compression::{
    CompressedView, CompressionMeta, ContextAnalysis, ContextSeverity, EstimateSource,
};
use agent_types::context::budget::scale_tokens;
use agent_types::{ChatMessage, CompletionConfig, ContentBlock, MessageRole, TokenBudgetConfig};
use async_trait::async_trait;
use llm_client::LlmProviderWrapper;

use crate::{
    compaction::{
        apply_candidate_replacement, candidate_indexes, discover_boundary, CompactionBoundary,
        CompactionResult,
    },
    envelope::ContextEnvelope,
    policy::{analysis, CompactionPolicy, CompactionPolicyService, ContextThresholds},
    summary::{summarize_messages_with_previous, SummaryCompressionBudget},
    CompactError, CompactResult,
};

#[derive(Clone, Debug)]
pub struct ContextManagerConfig {
    pub thresholds: ContextThresholds,
    pub summary_budget: SummaryCompressionBudget,
}

impl ContextManagerConfig {
    pub fn validate(&self) -> CompactResult<()> {
        self.thresholds.validate()?;
        self.summary_budget.validate()?;

        Ok(())
    }
}

pub struct ContextManager {
    estimator: Arc<dyn TokenEstimator>,
    service: CompactionPolicyService,
    config: ContextManagerConfig,
    summary_provider: Arc<LlmProviderWrapper>,
    summary_request: CompletionConfig,
}

impl ContextManager {
    pub fn new(
        estimator: Arc<dyn TokenEstimator>,
        config: ContextManagerConfig,
        summary_provider: Arc<LlmProviderWrapper>,
        summary_request: CompletionConfig,
    ) -> CompactResult<Self> {
        config.validate()?;
        summary_request
            .validate()
            .map_err(|error| CompactError::InvalidConfiguration {
                message: error.to_string(),
            })?;
        let service = CompactionPolicyService::new(config.thresholds.clone())?;

        Ok(Self {
            estimator,
            service,
            config,
            summary_provider,
            summary_request,
        })
    }

    /// History-only view; request-level callers use [`Self::checked_analyze_request`].
    pub fn checked_analyze(
        &self,
        messages: &[ChatMessage],
        budget: &TokenBudgetConfig,
    ) -> CompactResult<ContextAnalysis> {
        let history_tokens = self.estimator.estimate_messages_tokens(messages);
        let policy = CompactionPolicy::from_budget(budget);
        self.service.analyze(history_tokens, 0, &policy)
    }

    /// Request-level view: the numerator and thresholds the pre-check uses.
    pub fn checked_analyze_request(
        &self,
        estimate: &RequestEstimate,
        budget: &TokenBudgetConfig,
    ) -> CompactResult<ContextAnalysis> {
        let policy = CompactionPolicy::from_budget(budget);
        self.service
            .analyze(estimate.history_tokens, estimate.fixed_tokens(), &policy)
    }

    pub fn build_envelope(
        &self,
        messages: &[ChatMessage],
        budget: &TokenBudgetConfig,
        summary: Option<&str>,
    ) -> CompactResult<ContextEnvelope> {
        let analysis = self.checked_analyze(messages, budget)?;
        Ok(ContextEnvelope::build(
            messages,
            summary,
            self.estimator.as_ref(),
            analysis,
            self.config.summary_budget.preserve_tail_messages,
        ))
    }

    fn resolve_candidates(
        &self,
        messages: &[ChatMessage],
        preserve_tail_messages: usize,
        boundary: Option<CompactionBoundary>,
    ) -> CompactResult<(Option<CompactionBoundary>, Vec<usize>)> {
        let effective_boundary =
            boundary.or_else(|| discover_boundary(messages, preserve_tail_messages));
        let candidates = candidate_indexes(
            messages,
            preserve_tail_messages,
            effective_boundary.as_ref(),
        )?;
        Ok((effective_boundary, candidates))
    }

    async fn auto_compact(
        &self,
        messages: &[ChatMessage],
        meta: &CompressionMeta,
        boundary: Option<CompactionBoundary>,
        preserve_tail_messages: usize,
    ) -> CompactResult<CompactionResult> {
        let (boundary, candidates) =
            self.resolve_candidates(messages, preserve_tail_messages, boundary)?;

        if candidates.is_empty() {
            // All messages are protected (first user + tail) — nothing to compact.
            return Ok(CompactionResult {
                messages: messages.to_vec(),
                summary: meta.compact_summary.clone(),
                boundary,
                updated_meta: meta.clone(),
                estimated_tokens: self.estimator.estimate_messages_tokens(messages),
            });
        }

        let candidate_messages = || candidates.iter().map(|&index| &messages[index]);
        let candidates_include_summary = candidate_messages().any(is_compression_summary);
        let previous_summary = if candidates_include_summary {
            None
        } else {
            meta.compact_summary.as_deref()
        };

        let summary = summarize_messages_with_previous(
            candidate_messages(),
            previous_summary,
            self.estimator.as_ref(),
            &self.config.summary_budget,
            self.summary_provider.as_ref(),
            &self.summary_request,
        )
        .await?;
        let inherited_message_id =
            candidate_messages().find_map(|message| message.message_id.clone());
        let summary_message = ChatMessage::new(
            MessageRole::Assistant,
            vec![ContentBlock::Text {
                text: format!("auto_compact:\n{}", summary.summary),
            }],
            inherited_message_id,
            candidate_messages()
                .next_back()
                .map(|message| message.timestamp_ms)
                .unwrap_or_default(),
            None,
        );
        let compacted_messages =
            apply_candidate_replacement(messages, &candidates, Some(summary_message));
        let mut updated_meta = meta.clone();
        updated_meta.compact_summary = Some(summary.summary.clone());
        updated_meta.last_compact_turn = Some(meta.last_compact_turn.unwrap_or_default() + 1);

        Ok(CompactionResult {
            estimated_tokens: self.estimator.estimate_messages_tokens(&compacted_messages),
            messages: compacted_messages,
            summary: Some(summary.summary),
            boundary,
            updated_meta,
        })
    }
}

#[async_trait]
impl CompressionPipeline for ContextManager {
    fn analyze(&self, messages: &[ChatMessage], budget: &dyn TokenBudgetPolicy) -> ContextAnalysis {
        self.checked_analyze(messages, &budget_to_config(budget))
            .unwrap_or_else(|_| {
                analysis(
                    ContextSeverity::Blocking,
                    self.estimator.estimate_messages_tokens(messages),
                    0,
                    0,
                )
            })
    }

    fn analyze_request(
        &self,
        estimate: &RequestEstimate,
        budget: &dyn TokenBudgetPolicy,
    ) -> ContextAnalysis {
        self.checked_analyze_request(estimate, &budget_to_config(budget))
            .unwrap_or_else(|_| {
                analysis(
                    ContextSeverity::Blocking,
                    estimate.history_tokens,
                    estimate.fixed_tokens(),
                    0,
                )
            })
    }

    async fn compress(
        &self,
        messages: &[ChatMessage],
        budget: &dyn TokenBudgetPolicy,
        meta: &CompressionMeta,
        force: bool,
        request: Option<&RequestTokenCaliber>,
    ) -> Result<CompressedView, CompressionError> {
        let budget = budget_to_config(budget);
        let analysis = match request {
            Some(request) => self.checked_analyze_request(&request.estimate, &budget),
            None => self.checked_analyze(messages, &budget),
        }
        .map_err(CompressionError::from)?;

        // Below the threshold the pipeline stays a no-op instead of trimming
        // context silently — unless forced.
        if !force && !analysis.should_compact {
            return Ok(CompressedView {
                messages: messages.to_vec(),
                removed_count: 0,
                summary: meta.compact_summary.clone(),
                updated_meta: meta.clone(),
                estimated_tokens: analysis.history_tokens,
            });
        }

        // The first user message (original task instructions) is never a
        // compaction candidate — see `candidate_indexes`.
        let result = self
            .auto_compact(
                messages,
                meta,
                None,
                self.config.summary_budget.preserve_tail_messages,
            )
            .await
            .map_err(CompressionError::from)?;

        // `last_compact_turn` advances only on a real summary.
        let compacted = result.updated_meta.last_compact_turn != meta.last_compact_turn;
        if force && !compacted {
            return Err(CompressionError::ForcedCompactionInsufficient(format!(
                "no compactable history: {} messages, {} estimated input tokens",
                messages.len(),
                analysis.estimated_tokens
            )));
        }

        // The pipeline measures history unanchored; apply the caller's calibration.
        let calibration_factor = request.map_or(1.0, |request| request.calibration_factor);
        let history_after = scale_tokens(result.estimated_tokens, calibration_factor);

        // Controlled sessions use stdout for protocol traffic: numeric measurements only.
        if self.summary_provider.request_policy().is_some() && compacted {
            let input_budget = CompactionPolicy::from_budget(&budget)
                .input_budget()
                .unwrap_or(0);
            let event = serde_json::json!({
                "event": "context_compacted",
                "messages_before": messages.len(),
                "messages_after": result.messages.len(),
                "estimated_tokens_before": analysis.estimated_tokens,
                "estimated_tokens_after": analysis.fixed_tokens.saturating_add(history_after),
                "history_tokens_before": analysis.history_tokens,
                "history_tokens_after": history_after,
                "fixed_tokens": analysis.fixed_tokens,
                "input_budget": input_budget,
                "auto_compact_threshold": self.service.auto_compact_threshold(input_budget),
                "calibration_factor": calibration_factor,
                "estimate_source": request
                    .map_or(EstimateSource::Estimate, |request| request.estimate_source),
            });
            let _ = writeln!(std::io::stderr().lock(), "{event}");
        }

        let working_messages = result.messages;
        let removed_count = messages.len().saturating_sub(working_messages.len());

        Ok(CompressedView {
            estimated_tokens: history_after,
            messages: working_messages,
            removed_count,
            summary: result.summary,
            updated_meta: result.updated_meta,
        })
    }
}

/// A compression summary message is one produced by auto_compact.
fn is_compression_summary(message: &ChatMessage) -> bool {
    if !matches!(message.role, MessageRole::Assistant) {
        return false;
    }
    message.blocks.iter().any(|block| match block {
        ContentBlock::Text { text } => text.starts_with("auto_compact:\n"),
        _ => false,
    })
}

fn budget_to_config(budget: &dyn TokenBudgetPolicy) -> TokenBudgetConfig {
    TokenBudgetConfig {
        total_budget: budget.total_budget(),
        reserved_for_output: budget.reserved_for_output(),
        reserved_for_system: budget.reserved_for_system(),
        hard_limit_ratio: budget.hard_limit_ratio(),
    }
}
