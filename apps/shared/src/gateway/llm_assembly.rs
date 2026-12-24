//! LLM provider assembly facade.
//!
//! Hosted and controlled sessions share provider resolution, credential
//! selection and context-window detection. Controlled sessions additionally
//! opt into provider support for an explicit output limit.
//!
//! Two hard constraints:
//! - No fine-grained llm-client types in the API surface:
//!   `ResolveInput` / `ResolvedConfig` / `create_llm_provider_from_resolved`
//!   / `resolve_provider_profile` / `resolve_model_context_length` /
//!   `ModelContextResolution` stay internal to this module.
//! - Every pub item must have an app consumer (currently the serverside
//!   `daemon_runtime` startup assembly and the resolver cache-miss path);
//!   `llm-client` never leaks out of this module.
//!
//! The return type is the existing `xiaoo_api::llm` export
//! (`LlmProviderWrapper`).

use std::env;
use std::sync::Arc;
use std::time::Duration;

use llm_client::factory::PreparedProvider;
use llm_client::{
    create_llm_provider_from_resolved, create_model_catalog, resolve_provider_profile, ChatMessage,
    ContentBlock, LlmProviderWrapper, LlmRequest, MessageRole, ReasoningEffort, ToolChoice,
};
use llm_client::{LlmError, ResolveError, ResolvedConfig};
use serde::Serialize;
use xiaoo_api::chat::{
    system_reserve, validate_max_tokens_against_window, AgentId, TokenBudgetConfig,
    MAX_REASONABLE_OUTPUT_RATIO,
};
use xiaoo_api::llm::{
    resolve_config, resolve_model_context_length, ModelContextResolution, ResolveInput,
};

/// LLM provider assembly input. Fields are plain types plus already-exported
/// shared handles.
#[derive(Clone, Debug)]
pub struct LlmAssemblyInput {
    pub provider: String,
    pub model: String,
    pub api_base: Option<String>,
    pub api_key: Option<String>,
    pub api_key_env: Option<String>,
    pub request_headers: llm_client::RequestHeadersConfig,
    /// Explicit context-window override; `None` or `0` falls back to dynamic
    /// probing + static capabilities.
    pub context_window_override: Option<u32>,
    pub agent_id: Option<AgentId>,
}

/// History planning reserves the full generation limit sent on an agent turn.
#[derive(Debug)]
pub struct ModelBudget {
    pub max_tokens: u32,
    pub token_budget: TokenBudgetConfig,
}

/// Resolve a user model after window detection and entry-specific overrides.
/// Fully specified file budgets do not require a network lookup.
pub async fn resolve_model_budget(
    input: &LlmAssemblyInput,
    window: usize,
    configured: Option<u32>,
    path: &std::path::Path,
) -> Result<ModelBudget, String> {
    let maximum = if input.context_window_override.is_some() && configured.is_some() {
        None
    } else {
        let key = resolve_api_key(input).map_err(|error| error.to_string())?;
        let resolved = resolve_provider_config(input, key).map_err(|error| error.to_string())?;
        llm_client::models::model_output_limit(&resolved, &input.model).await
    };
    model_budget(window, configured, maximum, &input.model, path)
}

fn model_budget(
    window: usize,
    configured: Option<u32>,
    maximum: Option<u64>,
    model: &str,
    path: &std::path::Path,
) -> Result<ModelBudget, String> {
    const FALLBACK_OUTPUT_DIVISOR: usize = 10;
    let window = window.min(u32::MAX as usize);
    let reserved_for_system = system_reserve(window);
    let available = window.saturating_sub(reserved_for_system).saturating_sub(1);
    let maximum = maximum.filter(|limit| *limit > 0);
    if let (Some(limit), Some(maximum)) = (configured, maximum) {
        if u64::from(limit) > maximum {
            return Err(format!(
                "max_tokens {limit} exceeds the model output limit of {maximum}"
            ));
        }
    }
    let fallback = (window / FALLBACK_OUTPUT_DIVISOR).max(1);
    let inferred = maximum
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n <= available)
        .unwrap_or(fallback)
        .min(available)
        .max(1);
    let max_tokens = configured.unwrap_or(inferred as u32);
    validate_max_tokens_against_window(
        max_tokens as usize,
        window,
        reserved_for_system,
        model,
        path,
        "[llm]",
    )?;
    if f64::from(max_tokens) > window as f64 * MAX_REASONABLE_OUTPUT_RATIO {
        tracing::warn!(%model, max_tokens, window, "reply limit may restrict input space");
    }
    Ok(ModelBudget {
        max_tokens,
        token_budget: TokenBudgetConfig {
            total_budget: window,
            reserved_for_output: max_tokens as usize,
            reserved_for_system,
            hard_limit_ratio: 1.0,
        },
    })
}

/// Errors from the LLM provider assembly chain.
#[derive(Debug, thiserror::Error)]
pub enum LlmAssemblyError {
    #[error("failed to resolve llm provider config: {0}")]
    Resolve(String),
    #[error("failed to create llm provider: {0}")]
    Create(String),
    #[error("missing required API key environment variable: {0}")]
    MissingApiKeyEnv(String),
    #[error("API key environment variable is not valid unicode: {0}")]
    InvalidApiKeyEnv(String),
    #[error("provider connection test timed out")]
    ProbeTimeout,
    #[error("provider connection test failed: {0}")]
    Probe(String),
    #[error("provider `{0}` does not expose a model catalog")]
    ModelCatalogUnsupported(String),
    #[error("failed to list provider models: {0}")]
    ModelCatalog(String),
}

/// Secret-free model metadata returned to application management surfaces.
#[derive(Clone, Debug, Serialize)]
pub struct LlmModelSummary {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
}

/// Resolve the api-key: explicit > environment variable > provider profile
/// default env.
///
/// - `api_key` set → use it.
/// - `api_key_env` set → look it up in the process environment; a missing
///   variable is an error (app assembly treats api_key_env as a hard
///   requirement).
/// - Neither set → fall back to the provider profile's
///   `default_api_key_env` (if any); a missing variable is tolerated there
///   (the profile may allow anonymous access).
fn resolve_api_key(input: &LlmAssemblyInput) -> Result<Option<String>, LlmAssemblyError> {
    if let Some(api_key) = input.api_key.as_ref() {
        return Ok(Some(api_key.clone()));
    }

    if let Some(env_name) = input.api_key_env.as_deref() {
        return required_api_key(env_name).map(Some);
    }

    if let Some(env_name) = resolve_provider_profile(&input.provider)
        .and_then(|profile| profile.default_api_key_env.map(str::to_string))
    {
        return resolve_api_key_env(&env_name);
    }

    Ok(None)
}

/// Explicit credential references must never fall back to the provider default.
pub fn required_api_key(env_name: &str) -> Result<String, LlmAssemblyError> {
    resolve_api_key_env(env_name)?
        .ok_or_else(|| LlmAssemblyError::MissingApiKeyEnv(env_name.into()))
}

fn resolve_api_key_env(env_name: &str) -> Result<Option<String>, LlmAssemblyError> {
    match env::var(env_name) {
        Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
        Ok(_) | Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => {
            Err(LlmAssemblyError::InvalidApiKeyEnv(env_name.to_string()))
        }
    }
}

/// Resolve config → build provider → pin the context window, in one step.
///
/// Returns `(provider, effective_context_window)`: window precedence is
/// explicit override > dynamic probing > provider capabilities static
/// fallback (≥ 1), matching [`resolve_model_context_length`].
pub async fn build_llm_provider(
    input: LlmAssemblyInput,
) -> Result<(Arc<LlmProviderWrapper>, u32), LlmAssemblyError> {
    assemble_provider(input, false).await
}

pub(crate) async fn build_controlled_llm_provider(
    input: LlmAssemblyInput,
) -> Result<(Arc<LlmProviderWrapper>, u32), LlmAssemblyError> {
    assemble_provider(input, true).await
}

pub struct UserModelInput(pub(super) PreparedProvider);

impl UserModelInput {
    pub(super) fn prepare(input: LlmAssemblyInput) -> Result<Self, String> {
        let api_key = resolve_api_key(&input).map_err(|_| "model API credential unavailable")?;
        let resolved = resolve_provider_config(&input, api_key).map_err(|error| match error {
            ResolveError::MissingApiKey => "model API credential unavailable",
            _ => "invalid user model config",
        })?;
        let prepared = PreparedProvider::new(resolved).map_err(|error| match error {
            LlmError::ConfigError(reason) => reason,
            _ => "invalid user model request headers".into(),
        })?;
        Ok(Self(prepared))
    }

    pub(super) fn create(&self, model: String) -> Result<LlmProviderWrapper, LlmError> {
        self.0.create(model)
    }
}

fn resolve_provider_config(
    input: &LlmAssemblyInput,
    api_key: Option<String>,
) -> Result<ResolvedConfig, ResolveError> {
    let mut resolved = resolve_config(ResolveInput {
        provider: Some(input.provider.clone()),
        protocol: None,
        api_key,
        api_key_env: None,
        base_url: input.api_base.clone(),
    })?;
    resolved.request_headers = input.request_headers.clone();
    Ok(resolved)
}

async fn assemble_provider(
    input: LlmAssemblyInput,
    controlled: bool,
) -> Result<(Arc<LlmProviderWrapper>, u32), LlmAssemblyError> {
    let api_key = resolve_api_key(&input)?;
    let resolved = resolve_provider_config(&input, api_key)
        .map_err(|error| LlmAssemblyError::Resolve(error.to_string()))?;

    let agent_id = input.agent_id.as_ref().map(|id| id.0.clone());
    let created = if controlled {
        llm_client::factory::create_controlled_provider(&resolved, input.model.clone(), agent_id)
    } else {
        create_llm_provider_from_resolved(&resolved, input.model.clone(), agent_id, None)
    }
    .map_err(|e| LlmAssemblyError::Create(e.to_string()))?;

    let provider = Arc::new(created);
    let static_fallback = provider.capabilities().max_context_window;

    let effective_context_window = resolve_effective_context_window(
        &resolved,
        &input.model,
        input.context_window_override,
        static_fallback,
    )
    .await;

    // Saturate rather than truncate on the usize → u32 conversion: real
    // model windows sit far below u32::MAX, and a truncated value would
    // silently mislead callers.
    let context_window = u32::try_from(effective_context_window).unwrap_or(u32::MAX);

    Ok((provider, context_window))
}

/// Test the configured provider, credentials and model with a minimal request.
///
/// This intentionally uses the same resolver and secret lookup path as runtime
/// assembly. The response body is discarded and credentials never leave this
/// facade.
pub async fn probe_llm_provider(input: LlmAssemblyInput) -> Result<(), LlmAssemblyError> {
    let api_key = resolve_api_key(&input)?;
    let mut resolved = resolve_config(ResolveInput {
        provider: Some(input.provider),
        protocol: None,
        api_key,
        api_key_env: None,
        base_url: input.api_base,
    })
    .map_err(|error| LlmAssemblyError::Resolve(error.to_string()))?;
    resolved.request_headers = input.request_headers;
    let provider = create_llm_provider_from_resolved(&resolved, input.model, None, None)
        .map_err(|error| LlmAssemblyError::Create(error.to_string()))?;
    let request = LlmRequest {
        messages: vec![ChatMessage {
            role: MessageRole::User,
            blocks: vec![ContentBlock::Text {
                text: "Reply with OK.".to_string(),
            }],
            message_id: None,
            timestamp_ms: 0,
            api_usage_tokens: None,
            reasoning_content: None,
            estimated_tokens: None,
        }],
        tools: vec![],
        tool_choice: ToolChoice::None,
        max_tokens: Some(8),
        temperature: Some(0.0),
        response_format: Default::default(),
        reasoning_effort: ReasoningEffort::Off,
    };
    tokio::time::timeout(Duration::from_secs(20), provider.complete(&request))
        .await
        .map_err(|_| LlmAssemblyError::ProbeTimeout)?
        .map_err(|error| LlmAssemblyError::Probe(error.to_string()))?;
    Ok(())
}

/// List models using the provider's native catalog endpoint.
///
/// Raw provider responses are deliberately omitted from the public result so
/// management clients receive a stable, bounded contract.
pub async fn list_llm_models(
    input: LlmAssemblyInput,
) -> Result<Vec<LlmModelSummary>, LlmAssemblyError> {
    let api_key = resolve_api_key(&input)?;
    let requested_provider = input.provider.clone();
    let resolved = resolve_config(ResolveInput {
        provider: Some(input.provider),
        protocol: None,
        api_key,
        api_key_env: None,
        base_url: input.api_base,
    })
    .map_err(|error| LlmAssemblyError::Resolve(error.to_string()))?;
    if !resolved.supports_model_catalog {
        return Err(LlmAssemblyError::ModelCatalogUnsupported(
            resolved.provider.unwrap_or(requested_provider),
        ));
    }
    let catalog = create_model_catalog(&resolved)
        .map_err(|error| LlmAssemblyError::ModelCatalog(error.to_string()))?;
    let models = tokio::time::timeout(Duration::from_secs(20), catalog.list_models())
        .await
        .map_err(|_| LlmAssemblyError::ProbeTimeout)?
        .map_err(|error| LlmAssemblyError::ModelCatalog(error.to_string()))?;
    Ok(models
        .into_iter()
        .map(|model| LlmModelSummary {
            id: model.id,
            display_name: model.display_name,
            provider: model.provider,
            context_length: model.context_length,
            max_output_tokens: model.max_output_tokens,
        })
        .collect())
}

/// Context-window resolution used by [`build_llm_provider`]: explicit
/// override > dynamic probing > capabilities fallback.
async fn resolve_effective_context_window(
    resolved: &llm_client::ResolvedConfig,
    model: &str,
    configured: Option<u32>,
    static_fallback: usize,
) -> usize {
    if let Some(context_window) = configured.filter(|value| *value > 0) {
        return context_window as usize;
    }

    match resolve_model_context_length(resolved, model).await {
        ModelContextResolution::Found(context_window) => match usize::try_from(context_window) {
            Ok(value) if value > 0 => return value,
            _ => {}
        },
        // A clean miss and a degraded chain are equivalent here: both fall
        // back to the static capabilities. Only the endside probe cache
        // distinguishes them (definitive negatives persist cross-process).
        ModelContextResolution::NotFound | ModelContextResolution::Degraded => {}
    }

    tracing::warn!(model = %model, context_window = static_fallback.max(1),
        "context window unresolved; using static provider default");
    static_fallback.max(1)
}

pub mod config {
    //! User model settings shared by local clients and the daemon.

    use anyhow::{ensure, Result};
    use serde::{Deserialize, Serialize};
    use std::collections::BTreeMap;
    use xiaoo_api::chat::ReasoningEffort;
    use xiaoo_api::llm::{
        FlatLlmConnection, LlmModelEntry, RateLimitSection, RequestHeadersConfig,
    };

    /// Keep omitted values distinct until a caller has applied its overrides.
    #[derive(Clone, Debug, Default, Deserialize)]
    pub struct UserLlmConfig {
        #[serde(default, deserialize_with = "optional_string")]
        pub provider: Option<String>,
        #[serde(default, deserialize_with = "optional_string")]
        pub model: Option<String>,
        #[serde(default, deserialize_with = "optional_string")]
        pub api_base: Option<String>,
        #[serde(default, deserialize_with = "credential_name")]
        pub api_key_env: Option<String>,
        #[serde(default, deserialize_with = "positive_limit")]
        pub max_tokens: Option<u32>,
        #[serde(default, deserialize_with = "positive_limit")]
        pub context_window: Option<u32>,
        pub reasoning_effort: Option<ReasoningEffort>,
        pub kvcache_enabled: Option<bool>,
        pub kvcache_debug_enabled: Option<bool>,
        #[serde(flatten)]
        pub request_headers: RequestHeadersConfig,
        #[serde(default, deserialize_with = "model_entries")]
        pub models: Vec<LlmModelEntry>,
        pub active_profile: Option<String>,
        #[serde(default)]
        pub profiles: BTreeMap<String, LlmProfileConfig>,
        pub rate_limit: Option<UserRateLimit>,
    }

    /// Preserve the original keys on config saves, including omitted defaults.
    #[derive(Clone, Debug, Deserialize)]
    #[serde(try_from = "toml::Value")]
    pub struct UserRateLimit {
        pub settings: RateLimitSection,
        pub table: toml::Value,
    }

    impl Serialize for UserRateLimit {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            self.table.serialize(serializer)
        }
    }

    impl TryFrom<toml::Value> for UserRateLimit {
        type Error = toml::de::Error;
        fn try_from(table: toml::Value) -> Result<Self, Self::Error> {
            Ok(Self {
                settings: table.clone().try_into()?,
                table,
            })
        }
    }

    impl UserLlmConfig {
        pub fn activate_first_model(&mut self) -> Result<()> {
            if self.models.is_empty() {
                return Ok(());
            }
            let flat = FlatLlmConnection::from_parts(
                self.provider.clone(),
                self.model.clone(),
                self.api_key_env.clone(),
                self.api_base.clone(),
                self.request_headers.clone(),
                self.profiles.len(),
                self.active_profile.as_deref(),
            );
            let entry = LlmModelEntry::activate_entry(&self.models, &flat)?.trimmed();
            self.provider = Some(entry.provider);
            self.model = Some(entry.model);
            self.api_base = entry.api_base;
            self.api_key_env = entry.api_key_env;
            self.request_headers = entry.request_headers;
            Ok(())
        }
    }

    fn optional_string<'de, D: serde::Deserializer<'de>>(
        de: D,
    ) -> Result<Option<String>, D::Error> {
        Ok(trimmed(Option::deserialize(de)?))
    }

    fn positive_limit<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<u32>, D::Error> {
        use std::num::NonZeroU32;
        Ok(Some(NonZeroU32::deserialize(de)?.get()))
    }

    pub fn trimmed(value: Option<String>) -> Option<String> {
        value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
    }

    fn model_entries<'de, D: serde::Deserializer<'de>>(
        de: D,
    ) -> Result<Vec<LlmModelEntry>, D::Error> {
        let entries = Vec::<LlmModelEntry>::deserialize(de)?;
        for entry in &entries {
            if let Some(name) = &entry.api_key_env {
                validate_credential_name(name).map_err(serde::de::Error::custom)?;
            }
        }
        Ok(entries)
    }

    fn validate_credential_name(name: &str) -> Result<&str> {
        let name = name.trim();
        ensure!(
            !name.is_empty() && !name.contains(['=', '\0']),
            "invalid [llm].api_key_env"
        );
        Ok(name)
    }

    fn credential_name<'de, D: serde::Deserializer<'de>>(
        de: D,
    ) -> Result<Option<String>, D::Error> {
        let name = String::deserialize(de)?;
        let name = validate_credential_name(&name).map_err(serde::de::Error::custom)?;
        Ok(Some(name.to_owned()))
    }

    pub fn require_model(provider: &str, model: &str) -> Result<()> {
        ensure!(!provider.trim().is_empty(), "missing [llm].provider");
        ensure!(!model.trim().is_empty(), "missing [llm].model");
        Ok(())
    }

    fn default_true() -> bool {
        true
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct LlmProfileConfig {
        #[serde(default = "default_true")]
        pub enabled: bool,
        pub provider: String,
        #[serde(default, deserialize_with = "optional_string")]
        pub api_base: Option<String>,
        #[serde(default, deserialize_with = "credential_name")]
        pub api_key_env: Option<String>,
        #[serde(flatten)]
        pub request_headers: xiaoo_api::llm::RequestHeadersConfig,
        pub model: String,
        #[serde(default, deserialize_with = "profile_limit")]
        pub context_window: Option<usize>,
        #[serde(default, deserialize_with = "profile_limit")]
        pub max_tokens: Option<usize>,
        #[serde(default)]
        pub reasoning_effort: ReasoningEffort,
        #[serde(default)]
        pub kvcache_enabled: Option<bool>,
        #[serde(default)]
        pub kvcache_debug_enabled: Option<bool>,
    }

    fn profile_limit<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<usize>, D::Error> {
        Ok(positive_limit(de)?.map(|limit| limit as usize))
    }

    impl LlmProfileConfig {
        pub fn from_model_entry(entry: &LlmModelEntry) -> Self {
            Self {
                enabled: true,
                provider: entry.provider.clone(),
                api_base: entry.api_base.clone(),
                api_key_env: entry.api_key_env.clone(),
                request_headers: entry.request_headers.clone(),
                model: entry.model.clone(),
                context_window: None,
                max_tokens: None,
                reasoning_effort: Default::default(),
                kvcache_enabled: None,
                kvcache_debug_enabled: None,
            }
        }
    }
}
