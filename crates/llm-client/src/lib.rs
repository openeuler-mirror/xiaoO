pub mod auth;
pub mod error;
pub mod factory;
pub mod http;
pub mod models;
pub mod provider_registry;
pub mod rate_limit;
pub mod resolver;

pub(crate) mod convert;
mod providers;
mod request_policy;
pub(crate) mod url_fallback;
pub(crate) mod wire_types;

pub use agent_contracts::{LlmProvider, ProviderCapabilities};
pub use agent_types::{
    AssistantMessage, LlmResponse, StopReason, StreamChunk, ToolUseBlock, Usage,
};
pub use agent_types::{ChatMessage, ContentBlock, MessageRole};
pub use agent_types::{
    CompletionConfig, LlmRequest, ReasoningEffort, ResponseFormat, Tool, ToolChoice,
};
pub use error::{LlmError, ModelFailure};

pub use auth::{AuthCredential, AuthPool, AuthState, InMemoryAuthPool};
pub use auth::{AuthStore, AuthStoreError, InMemoryAuthStore};
pub use factory::{
    create_llm_provider, create_llm_provider_from_resolved, BackgroundStreamBudget,
    FlatLlmConnection, FlatLlmConnectionTarget, LlmModelEntry, LlmProviderConfig,
    LlmProviderWrapper, RequestHeadersConfig, RequestPolicy,
};
pub use models::{
    create_model_catalog, resolve_model_context_length, ModelCatalog, ModelContextResolution,
    ModelSummary,
};
pub use provider_registry::{
    normalize_api_base, provider_catalog, resolve_protocol_family, resolve_provider_profile,
    supported_providers, ProtocolFamily, ProviderMetadata, ProviderProfile,
};
pub use providers::responses::{ResponsesContinuation, ResponsesState};
pub use providers::supports_reasoning_option;
pub use providers::{OpenAiCompatibleProvider, OpenAiCompatibleProviderConfig, ReasoningDialect};
pub use rate_limit::{apply_global_settings, global_settings, RateLimitSection, RateLimitSettings};
pub use resolver::{resolve_config, ResolveError, ResolveInput, ResolvedConfig};
pub use url_fallback::{
    build_base_url_candidates, build_final_candidates, is_configuration_error,
    is_endpoint_path_error, is_retryable_network_error, should_try_next_candidate,
    UrlAttemptRecord,
};
