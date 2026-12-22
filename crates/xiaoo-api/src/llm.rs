//! LLM provider construction, context-window resolution, and the
//! compression pipeline.
//!
//! - [`create_llm_provider`] + [`LlmProviderWrapper`]: build a provider instance
//! - [`resolve_config`] + [`ResolveInput`]: resolve provider / model / api_base / api_key
//! - [`apply_global_settings`] / [`global_settings`] / [`RateLimitSettings`] /
//!   [`RateLimitSection`]: process-wide request admission gate (concurrency +
//!   rate) shared per (api_base, api_key) endpoint; `RateLimitSection` is the
//!   `[llm.rate_limit]` TOML layer both the daemon and CLI configs
//!   deserialize into
//! - [`resolve_model_context_length`] / [`resolve_protocol_family`] /
//!   [`ProtocolFamily`]: context-window probing chain
//! - [`build_context_manager`] + [`CompactOverrides`]: build the compression pipeline
//!
//! The resulting provider and compression pipeline can be injected directly
//! through [`crate::runtime::RuntimeBuilder`].

// ---- Provider construction ----
#[doc(inline)]
pub use llm_client::{
    create_llm_provider, BackgroundStreamBudget, FlatLlmConnection, FlatLlmConnectionTarget,
    LlmModelEntry, LlmProviderConfig, LlmProviderWrapper, RequestHeadersConfig,
};

// ---- Request admission gate ----
#[doc(inline)]
pub use llm_client::{apply_global_settings, global_settings, RateLimitSection, RateLimitSettings};

// ---- Provider / model resolution ----
#[doc(inline)]
pub use llm_client::{resolve_config, ResolveInput};

// ---- Provider registry ----
#[doc(inline)]
pub use llm_client::{
    provider_catalog, resolve_provider_profile, ProviderMetadata, ProviderProfile, ReasoningDialect,
};

// ---- Context-window probing chain ----
#[doc(inline)]
pub use llm_client::{
    resolve_model_context_length, resolve_protocol_family, ModelContextResolution, ProtocolFamily,
};

// ---- Compression pipeline ----
#[doc(inline)]
pub use agent_contracts::{CompressionPipeline, LlmProvider, ProviderCapabilities};

#[doc(inline)]
pub use compact::{
    build_context_manager, default_summary_llm_attempt_timeout_secs, CompactOverrides,
    ContextThresholds, DEFAULT_AUTO_COMPACT_RATIO, DEFAULT_BLOCKING_RATIO,
    DEFAULT_SUMMARY_LLM_MAX_TOKENS, DEFAULT_SUMMARY_MAX_TOKENS, DEFAULT_SUMMARY_PRESERVE_TAIL,
    MAX_SUMMARY_LLM_ATTEMPT_TIMEOUT_SECS,
};

// ---- Token budget and compaction policy ----
#[doc(inline)]
pub use agent_contracts::TokenBudgetPolicy;

#[doc(inline)]
pub use compact::CompactionPolicy;
