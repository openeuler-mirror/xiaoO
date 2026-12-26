use agent_contracts::{
    CompressionError, CompressionPipeline, RequestEstimate, RequestTokenCaliber, TokenBudgetPolicy,
    TokenEstimator, UnifiedTokenEstimator,
};
use agent_types::compression::{CompressedView, CompressionMeta, ContextAnalysis, ContextSeverity};
use agent_types::ChatMessage;
use async_trait::async_trait;

use crate::policy::analysis;

/// Never compacts: it only makes a missing `[compact]` configuration visible.
#[derive(Debug, Default, Clone, Copy)]
pub struct PassthroughCompressionPipeline;

impl PassthroughCompressionPipeline {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl CompressionPipeline for PassthroughCompressionPipeline {
    fn analyze(&self, messages: &[ChatMessage], budget: &dyn TokenBudgetPolicy) -> ContextAnalysis {
        self.analyze_request(
            &RequestEstimate {
                history_tokens: UnifiedTokenEstimator::new().estimate_messages_tokens(messages),
                ..RequestEstimate::default()
            },
            budget,
        )
    }

    fn analyze_request(
        &self,
        estimate: &RequestEstimate,
        budget: &dyn TokenBudgetPolicy,
    ) -> ContextAnalysis {
        analysis(
            ContextSeverity::Normal,
            estimate.history_tokens,
            estimate.fixed_tokens(),
            budget
                .total_budget()
                .saturating_sub(budget.reserved_for_output()),
        )
    }

    async fn compress(
        &self,
        messages: &[ChatMessage],
        _budget: &dyn TokenBudgetPolicy,
        meta: &CompressionMeta,
        force: bool,
        _request: Option<&RequestTokenCaliber>,
    ) -> Result<CompressedView, CompressionError> {
        if force {
            return Err(CompressionError::ForcedCompactionInsufficient(
                "passthrough pipeline cannot compact".to_string(),
            ));
        }
        Ok(CompressedView {
            messages: messages.to_vec(),
            removed_count: 0,
            summary: None,
            updated_meta: meta.clone(),
            estimated_tokens: UnifiedTokenEstimator::new().estimate_messages_tokens(messages),
        })
    }
}
