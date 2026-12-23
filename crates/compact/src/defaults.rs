//! Shared default-construction entry point for the compression pipeline.
//!
//! Both the daemon (`apps/serverside`) and the local CLI/TUI (`apps/endside`)
//! route through [`build_context_manager`] so that:
//!
//! 1. `[compact]` missing from the config file still builds a real
//!    `ContextManager` using the defaults below — never a silent fallback to
//!    `PassthroughCompressionPipeline` (a no-op that leaves the agent loop
//!    emitting `Pre-check failed` / `context compression triggered` with
//!    `removed=0` forever).
//! 2. Both modes share a single source of truth for default thresholds /
//!    estimator tuning, so they cannot drift apart.

use std::sync::Arc;

use agent_contracts::CompressionPipeline;
use agent_types::CompletionConfig;
use llm_client::{BackgroundStreamBudget, LlmProviderWrapper};

use crate::{
    CompactResult, ContextManager, ContextManagerConfig, ContextThresholds, RoughTokenEstimator,
    RoughTokenEstimatorConfig, SummaryCompressionBudget,
};

/// Optional overrides for every field the user may set under `[compact]`.
///
/// Every field is `Option`; `Default::default()` yields all-`None`, which
/// [`build_context_manager`] interprets as "use the built-in defaults".
#[derive(Debug, Clone, Default)]
pub struct CompactOverrides {
    pub auto_compact_ratio: Option<f64>,
    pub blocking_ratio: Option<f64>,
    pub summary_max_tokens: Option<usize>,
    pub summary_preserve_tail: Option<usize>,
    pub summary_llm_max_tokens: Option<usize>,
    pub summary_llm_attempt_timeout_secs: Option<u64>,
}

// --- Default constants (single source of truth) -----------------------------

pub const DEFAULT_AUTO_COMPACT_RATIO: f64 = 0.75;
pub const DEFAULT_BLOCKING_RATIO: f64 = 0.9;

pub const DEFAULT_SUMMARY_MAX_TOKENS: usize = 1024;
pub const DEFAULT_SUMMARY_PRESERVE_TAIL: usize = 4;
pub const DEFAULT_SUMMARY_LLM_MAX_TOKENS: usize = 4096;
pub const DEFAULT_SUMMARY_TEMPERATURE: f64 = 0.2;

/// Default per-attempt timeout for the streamed summary LLM call.
pub fn default_summary_llm_attempt_timeout_secs() -> u64 {
    BackgroundStreamBudget::default_attempt_timeout().as_secs()
}

/// Sanity ceiling for `llm_attempt_timeout_secs`, owned by `llm-client`.
pub const MAX_SUMMARY_LLM_ATTEMPT_TIMEOUT_SECS: u64 =
    BackgroundStreamBudget::max_attempt_timeout().as_secs();

// --- Estimator tuning (mirrors the original local-CLI values) --------------

const ESTIMATOR_CHARS_PER_TOKEN: usize = 4;
const ESTIMATOR_MESSAGE_OVERHEAD: usize = 4;
const ESTIMATOR_TOOL_USE_OVERHEAD: usize = 8;
const ESTIMATOR_TOOL_RESULT_OVERHEAD: usize = 8;
const ESTIMATOR_IMAGE_BLOCK_OVERHEAD: usize = 256;
const ESTIMATOR_DOCUMENT_BLOCK_OVERHEAD: usize = 256;

/// Build a [`RoughTokenEstimator`] with the same tuning the default
/// compression pipeline uses.
///
/// Off-path callers that only need a token *estimate* (for example the TUI's
/// `/btw` budget pre-check) must not duplicate the constants above — that is
/// exactly how the estimator tuning would silently drift apart between the
/// compression pipeline and the caller.
pub fn default_token_estimator() -> CompactResult<RoughTokenEstimator> {
    RoughTokenEstimator::try_new(RoughTokenEstimatorConfig {
        chars_per_token: ESTIMATOR_CHARS_PER_TOKEN,
        message_overhead_tokens: ESTIMATOR_MESSAGE_OVERHEAD,
        tool_use_overhead_tokens: ESTIMATOR_TOOL_USE_OVERHEAD,
        tool_result_overhead_tokens: ESTIMATOR_TOOL_RESULT_OVERHEAD,
        image_block_overhead_tokens: ESTIMATOR_IMAGE_BLOCK_OVERHEAD,
        document_block_overhead_tokens: ESTIMATOR_DOCUMENT_BLOCK_OVERHEAD,
    })
}

/// Build a real [`ContextManager`] compression pipeline from `overrides`
/// (user-supplied) layered on top of the defaults above.
///
/// Pass `overrides = None` to use every default — guaranteeing the
/// module-level contract that a missing `[compact]` section still yields a
/// real compression pipeline instead of a silent no-op.
pub fn build_context_manager(
    overrides: Option<&CompactOverrides>,
    llm_provider: Arc<LlmProviderWrapper>,
) -> CompactResult<Arc<dyn CompressionPipeline>> {
    let ov = overrides.cloned().unwrap_or_default();

    let estimator = Arc::new(default_token_estimator()?);

    let (config, completion) = resolve_settings(&ov);
    let cm = ContextManager::new(estimator, config, llm_provider, completion)?;
    Ok(Arc::new(cm))
}

impl CompactOverrides {
    /// Validate the same effective settings before a turn-bound provider exists.
    pub fn validate(&self) -> CompactResult<()> {
        use agent_llm::CompletionConfigExt;
        let (config, completion) = resolve_settings(self);
        config.validate()?;
        completion
            .validate()
            .map_err(|reason| crate::CompactError::InvalidConfiguration {
                message: format!("summary_llm_max_tokens: {reason}"),
            })
    }
}

fn resolve_settings(ov: &CompactOverrides) -> (ContextManagerConfig, CompletionConfig) {
    let config = ContextManagerConfig {
        thresholds: ContextThresholds {
            auto_compact_ratio: ov.auto_compact_ratio.unwrap_or(DEFAULT_AUTO_COMPACT_RATIO),
            blocking_ratio: ov.blocking_ratio.unwrap_or(DEFAULT_BLOCKING_RATIO),
        },
        summary_budget: SummaryCompressionBudget {
            max_summary_tokens: ov.summary_max_tokens.unwrap_or(DEFAULT_SUMMARY_MAX_TOKENS),
            preserve_tail_messages: ov
                .summary_preserve_tail
                .unwrap_or(DEFAULT_SUMMARY_PRESERVE_TAIL),
            llm_attempt_timeout_secs: ov
                .summary_llm_attempt_timeout_secs
                .unwrap_or_else(default_summary_llm_attempt_timeout_secs),
        },
    };

    let completion = CompletionConfig {
        max_tokens: ov
            .summary_llm_max_tokens
            .unwrap_or(DEFAULT_SUMMARY_LLM_MAX_TOKENS),
        temperature: DEFAULT_SUMMARY_TEMPERATURE,
    };

    (config, completion)
}

#[cfg(test)]
#[path = "../../../tests/unit/compact/defaults_test.rs"]
mod tests;
