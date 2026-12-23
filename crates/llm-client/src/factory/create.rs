use std::env;
use std::sync::Arc;

use agent_contracts::runtime::RuntimeView;
use agent_contracts::LlmProvider;
use reqwest::header::HeaderMap;

use crate::error::LlmError;
use crate::provider_registry::{
    normalize_api_base, resolve_provider_profile, ProtocolFamily, ProviderProfile,
};
use crate::providers::{
    AnthropicProvider, GeminiProvider, OllamaProvider, OpenAiFamilyAuthStyle, OpenAiFamilyProvider,
    ZhipuProvider,
};
use crate::resolver::ResolvedConfig;

use super::config::LlmProviderConfig;
use super::wrapper::LlmProviderWrapper;

pub fn create_llm_provider(
    config: &LlmProviderConfig,
    agent_id: Option<String>,
    runtime_view: Option<Arc<dyn RuntimeView>>,
) -> Result<LlmProviderWrapper, LlmError> {
    let profile = resolve_provider_profile(&config.provider).ok_or_else(|| {
        LlmError::ProviderNotFound(format!(
            "Unknown provider: {}. Supported: {}",
            config.provider,
            crate::provider_registry::supported_providers().join(", ")
        ))
    })?;

    let headers = config
        .request_headers
        .resolve(Some(profile.protocol_family))?;
    let api_base = resolve_api_base(config, &profile)?;
    let api_key = resolve_api_key(config, &profile)?;

    create_provider_by_protocol(
        ProviderConnection {
            protocol: profile.protocol_family,
            api_key,
            api_base,
            model: config.model.clone(),
            profile: &profile,
            request_headers: headers,
        },
        agent_id,
        runtime_view,
        false,
    )
}

pub fn create_llm_provider_from_resolved(
    config: &ResolvedConfig,
    model: String,
    agent_id: Option<String>,
    runtime_view: Option<Arc<dyn RuntimeView>>,
) -> Result<LlmProviderWrapper, LlmError> {
    create_resolved_provider(config, model, agent_id, runtime_view, false)
}

pub fn create_controlled_provider(
    config: &ResolvedConfig,
    model: String,
    agent_id: Option<String>,
) -> Result<LlmProviderWrapper, LlmError> {
    create_resolved_provider(config, model, agent_id, None, true)
}

fn create_resolved_provider(
    config: &ResolvedConfig,
    model: String,
    agent_id: Option<String>,
    runtime_view: Option<Arc<dyn RuntimeView>>,
    explicit_output_limit: bool,
) -> Result<LlmProviderWrapper, LlmError> {
    let headers = config.request_headers.resolve(Some(config.protocol))?;
    create_provider_with_headers(
        config,
        headers,
        model,
        agent_id,
        runtime_view,
        explicit_output_limit,
    )
}

/// A resolved connection whose validated headers can be reused across independent providers.
pub struct PreparedProvider {
    config: ResolvedConfig,
    headers: HeaderMap,
}

impl PreparedProvider {
    pub fn new(config: ResolvedConfig) -> Result<Self, LlmError> {
        let headers = config.request_headers.resolve(Some(config.protocol))?;
        Ok(Self { config, headers })
    }

    pub fn credentials(&self) -> impl Iterator<Item = &str> {
        self.api_key().into_iter().chain(self.protected_headers())
    }

    pub fn api_key(&self) -> Option<&str> {
        self.config.api_key.as_deref()
    }

    pub fn protected_headers(&self) -> impl Iterator<Item = &str> {
        let protected_headers = self
            .headers
            .iter()
            .filter(|(name, _)| name.as_str() != "x-engine-task-type")
            .filter_map(|(_, value)| std::str::from_utf8(value.as_bytes()).ok());
        protected_headers.flat_map(|value| {
            let trimmed = value.trim_matches([' ', '\t']);
            [Some(value), Some(trimmed), trimmed.strip_prefix("Bearer ")]
                .into_iter()
                .flatten()
                .filter(|value| !value.is_empty())
        })
    }

    pub fn create(&self, model: String) -> Result<LlmProviderWrapper, LlmError> {
        create_provider_with_headers(&self.config, self.headers.clone(), model, None, None, false)
    }
}

fn create_provider_with_headers(
    config: &ResolvedConfig,
    headers: HeaderMap,
    model: String,
    agent_id: Option<String>,
    runtime_view: Option<Arc<dyn RuntimeView>>,
    explicit_output_limit: bool,
) -> Result<LlmProviderWrapper, LlmError> {
    let profile = config
        .provider
        .as_deref()
        .and_then(resolve_provider_profile);

    create_provider_by_protocol(
        ProviderConnection {
            protocol: config.protocol,
            api_key: config.api_key.clone(),
            api_base: config.base_url.clone(),
            model,
            profile: &profile.unwrap_or_else(|| default_profile(config.protocol)),
            request_headers: headers,
        },
        agent_id,
        runtime_view,
        explicit_output_limit,
    )
}

/// `create_provider_by_protocol` 的连接参数集合：收敛参数个数
/// （clippy::too_many_arguments），身份类参数（`agent_id` /
/// `runtime_view`）单独传递。
struct ProviderConnection<'a> {
    protocol: ProtocolFamily,
    api_key: Option<String>,
    api_base: String,
    model: String,
    profile: &'a ProviderProfile,
    request_headers: reqwest::header::HeaderMap,
}

fn create_provider_by_protocol(
    connection: ProviderConnection<'_>,
    agent_id: Option<String>,
    runtime_view: Option<Arc<dyn RuntimeView>>,
    explicit_output_limit: bool,
) -> Result<LlmProviderWrapper, LlmError> {
    let ProviderConnection {
        protocol,
        api_key,
        api_base,
        model,
        profile,
        request_headers,
    } = connection;
    // 注册表键先行克隆：各协议分支会消费原始 api_key，限流器则按
    // (api_base, api_key) 归一后共享（见下方 gate_provider 调用）。
    let registry_api_key = api_key.clone();
    let trace_redactor = if request_headers.is_empty() {
        None
    } else {
        let mut redactor = crate::error::ErrorRedactor::default();
        redactor.headers(&request_headers);
        Some(Arc::new(redactor))
    };
    let mut responses = None;
    let raw: Arc<dyn LlmProvider> = match protocol {
        ProtocolFamily::OpenAiResponses => {
            let key = api_key
                .ok_or_else(|| LlmError::ConfigError("Responses API key required".into()))?;
            let provider = crate::providers::responses::ResponsesProvider::new(
                &api_base,
                model,
                key,
                request_headers,
            )?;
            responses = Some(provider.state());
            Arc::new(provider)
        }
        ProtocolFamily::OpenAiCompatible => {
            let api_key = if profile.api_key_required {
                api_key.ok_or_else(|| {
                    LlmError::ConfigError(format!("{} API key required", profile.display_name))
                })?
            } else {
                api_key.unwrap_or_default()
            };
            // reasoning_effort 方言来自 provider 注册表声明（zai-coding-plan
            // 等端点为 Zhipu API 的 OpenAI 兼容 provider 在此声明 Zhipu 方言），
            // 新增 provider 无需改工厂代码。
            Arc::new(
                OpenAiFamilyProvider::new(
                    api_key,
                    api_base.clone(),
                    model,
                    OpenAiFamilyAuthStyle::Bearer,
                    request_headers,
                )
                .with_reasoning_dialect(profile.reasoning_dialect),
            )
        }
        ProtocolFamily::Anthropic => {
            let api_key = api_key.ok_or_else(|| {
                LlmError::ConfigError(format!("{} API key required", profile.display_name))
            })?;
            Arc::new(AnthropicProvider::new(api_key, api_base.clone(), model))
        }
        ProtocolFamily::Gemini => {
            let api_key = api_key.ok_or_else(|| {
                LlmError::ConfigError(format!("{} API key required", profile.display_name))
            })?;
            Arc::new(GeminiProvider::new(api_key, api_base.clone(), model))
        }
        ProtocolFamily::Ollama => Arc::new(
            OllamaProvider::new(api_base.clone(), model)
                .with_explicit_output_limit(explicit_output_limit),
        ),
        ProtocolFamily::Zhipu => {
            let api_key = api_key.ok_or_else(|| {
                LlmError::ConfigError(format!("{} API key required", profile.display_name))
            })?;
            Arc::new(ZhipuProvider::new(api_key, api_base.clone(), model))
        }
    };
    // 准入闸门套在裸 provider 上、wrapper 之内：位于重试循环之下，每次
    // 重试尝试都经过闸门计数（重试同样消耗网关配额）。Ollama 为本地
    // 运行时，无外部配额，仅在显式配置后受闸门约束。
    let gated = crate::rate_limit::gate_provider(
        raw,
        &api_base,
        registry_api_key,
        protocol == ProtocolFamily::Ollama,
    );
    Ok(LlmProviderWrapper::new(gated, agent_id, runtime_view)
        .with_protocol(protocol)
        .with_responses_state(responses)
        .with_trace_redactor(trace_redactor))
}

fn resolve_api_base(
    config: &LlmProviderConfig,
    profile: &ProviderProfile,
) -> Result<String, LlmError> {
    let api_base = match &config.api_base {
        Some(api_base) => api_base.clone(),
        None => profile
            .default_base_url
            .ok_or_else(|| {
                LlmError::ConfigError(format!("{} API base required", profile.display_name))
            })?
            .to_string(),
    };
    let api_base = api_base.trim();
    if api_base.is_empty() {
        return Err(LlmError::ConfigError(format!(
            "{} API base required",
            profile.display_name
        )));
    }
    Ok(normalize_api_base(api_base))
}

fn resolve_api_key(
    config: &LlmProviderConfig,
    profile: &ProviderProfile,
) -> Result<Option<String>, LlmError> {
    if let Some(ref api_key) = config.api_key {
        return Ok(Some(api_key.clone()));
    }
    if let Some(env_name) = profile.default_api_key_env {
        match env::var(env_name) {
            Ok(value) if !value.trim().is_empty() => return Ok(Some(value)),
            Ok(_) | Err(env::VarError::NotPresent) => {}
            Err(env::VarError::NotUnicode(_)) => {
                return Err(LlmError::ConfigError(format!(
                    "environment variable is not valid unicode: {env_name}"
                )));
            }
        }
    }
    match profile.api_key_required {
        true => Err(LlmError::ConfigError(format!(
            "{} API key required",
            profile.display_name
        ))),
        false => Ok(None),
    }
}

fn default_profile(protocol: ProtocolFamily) -> ProviderProfile {
    ProviderProfile {
        provider_name: "custom",
        display_name: "Custom",
        protocol_family: protocol,
        default_base_url: None,
        default_api_key_env: None,
        api_key_required: true,
        supports_model_catalog: false,
        // 无需按协议特判方言：Zhipu 协议族由 ZhipuProvider 原生内置 Zhipu
        // 方言（不读此字段），其余协议均为默认 OpenAi 方言，由
        // `..default()` 补齐。
        ..ProviderProfile::default()
    }
}
