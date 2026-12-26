use crate::context::budget::{RequestEstimate, TokenBudgetPolicy};
use agent_types::compression::{CompressedView, CompressionMeta, ContextAnalysis, EstimateSource};
use agent_types::ChatMessage;
use async_trait::async_trait;

#[derive(Debug, thiserror::Error)]
pub enum CompressionError {
    #[error("compression failed: {0}")]
    Failed(String),
    #[error("forced compression could not free enough context: {0}")]
    ForcedCompactionInsufficient(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// The request-level token view a caller decided on, calibration applied.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RequestTokenCaliber {
    pub estimate: RequestEstimate,
    pub calibration_factor: f64,
    pub estimate_source: EstimateSource,
}

#[async_trait]
pub trait CompressionPipeline: Send + Sync {
    /// History-only view: the fixed part contributes zero.
    fn analyze(&self, messages: &[ChatMessage], budget: &dyn TokenBudgetPolicy) -> ContextAnalysis;

    /// Request-level view (system + tools + history) against the same thresholds.
    fn analyze_request(
        &self,
        estimate: &RequestEstimate,
        budget: &dyn TokenBudgetPolicy,
    ) -> ContextAnalysis;

    /// `force` compacts even below the threshold, or reports
    /// `ForcedCompactionInsufficient`; `request` is `None` for history-only callers.
    async fn compress(
        &self,
        messages: &[ChatMessage],
        budget: &dyn TokenBudgetPolicy,
        meta: &CompressionMeta,
        force: bool,
        request: Option<&RequestTokenCaliber>,
    ) -> Result<CompressedView, CompressionError>;
}
