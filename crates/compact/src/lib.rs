pub mod compaction;
pub mod defaults;
pub mod envelope;
pub mod manager;
pub mod passthrough;
pub mod policy;
pub mod summary;

pub use compaction::{CompactionBoundary, CompactionResult, PartialDirection};
pub use defaults::{
    build_context_manager, default_summary_llm_attempt_timeout_secs, CompactOverrides,
    DEFAULT_AUTO_COMPACT_RATIO, DEFAULT_BLOCKING_RATIO, DEFAULT_SUMMARY_LLM_MAX_TOKENS,
    DEFAULT_SUMMARY_MAX_TOKENS, DEFAULT_SUMMARY_PRESERVE_TAIL, DEFAULT_SUMMARY_TEMPERATURE,
    MAX_SUMMARY_LLM_ATTEMPT_TIMEOUT_SECS,
};
pub use envelope::{ContextBreakdown, ContextEnvelope, ContextSection};
pub use manager::{ContextManager, ContextManagerConfig};
pub use passthrough::PassthroughCompressionPipeline;
pub use policy::{CompactionPolicy, CompactionPolicyService, ContextThresholds};
pub use summary::{SummaryCompressionBudget, SummaryCompressionResult};

use agent_contracts::CompressionError;
use agent_types::{BudgetError, LlmError};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CompactError {
    #[error("invalid configuration: {message}")]
    InvalidConfiguration { message: String },
    #[error("summary budget exhausted: {message}")]
    SummaryBudgetExhausted { message: String },
    #[error("summary parse failed: {message}")]
    SummaryParse { message: String },
    #[error("summary truncated after compact retry")]
    SummaryTruncated,
    #[error(
        "summary input too large: {estimated} estimated tokens exceeds the {ceiling} token ceiling"
    )]
    SummaryInputTooLarge { estimated: usize, ceiling: usize },
    #[error("compaction boundary not found: {pivot_message_id}")]
    BoundaryNotFound { pivot_message_id: String },
    #[error(transparent)]
    InvalidBudget(#[from] BudgetError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("llm error: {0}")]
    Llm(#[from] LlmError),
    /// Keep the timeout guidance without echoing the provider's error body.
    #[error("llm error: LLM request failed after {attempts} attempts: timeout. summary LLM attempt timeout is {timeout_secs}s ({attempts} attempts); increase [compact] summary_llm_attempt_timeout_secs (e.g. {suggestion_secs}) in the config file for slow models/gateways")]
    SummaryLlmTimeout {
        source: LlmError,
        timeout_secs: u64,
        attempts: u32,
        suggestion_secs: u64,
    },
}

pub type CompactResult<T> = Result<T, CompactError>;

impl From<CompactError> for CompressionError {
    fn from(error: CompactError) -> Self {
        match error {
            // Provider diagnostics and message identifiers can contain private data.
            CompactError::Llm(LlmError::Cancelled) => {
                CompressionError::Failed("summary cancelled".into())
            }
            CompactError::Llm(error) if error.is_timeout() => CompressionError::Failed(
                "llm error: summary model request timeout inside an attempt: a streaming read deadline may have fired; raise XIAOO_LLM_STREAM_FIRST_CHUNK_TIMEOUT_SECS / XIAOO_LLM_STREAM_IDLE_TIMEOUT_SECS, or [compact] summary_llm_attempt_timeout_secs if the whole attempt ran out".into(),
            ),
            CompactError::Llm(LlmError::ConfigError(_)) => {
                CompressionError::Failed("summary provider configuration error".into())
            }
            CompactError::Llm(LlmError::AuthError { .. }) => {
                CompressionError::Failed("summary provider authentication failed".into())
            }
            CompactError::Llm(LlmError::ModelNotFound { .. } | LlmError::ProviderNotFound(_)) => {
                CompressionError::Failed("summary provider or model not found".into())
            }
            CompactError::Llm(_) => CompressionError::Failed("summary model request failed".into()),
            CompactError::BoundaryNotFound { .. } => {
                CompressionError::Failed("compaction boundary not found".into())
            }
            CompactError::Io(error) => CompressionError::Io(error.kind().into()),
            other => CompressionError::Failed(other.to_string()),
        }
    }
}
