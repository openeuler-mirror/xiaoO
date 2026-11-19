pub(crate) mod anthropic;
mod gemini;
mod ollama;
mod openai_family;
pub(crate) mod responses;
mod stream_utf8;
mod zhipu;

pub(crate) use anthropic::AnthropicProvider;
pub(crate) use gemini::{GeminiProvider, GEMINI_API_KEY_HEADER};
pub(crate) use ollama::OllamaProvider;
pub use openai_family::{
    OpenAiCompatibleProvider, OpenAiCompatibleProviderConfig, ReasoningDialect,
};
pub(crate) use openai_family::{OpenAiFamilyAuthStyle, OpenAiFamilyProvider};
pub(crate) use zhipu::ZhipuProvider;

/// Whether the adapter can explicitly express an option. The profile
/// allowlist also constrains which values its configured model accepts.
pub fn supports_reasoning_option(
    provider: &str,
    model: &str,
    effort: agent_types::ReasoningEffort,
) -> bool {
    use crate::provider_registry::{resolve_provider_profile, ProtocolFamily};
    use agent_types::ReasoningEffort::{Default, High, Max};
    if effort == Default {
        return true;
    }
    let Some(profile) = resolve_provider_profile(provider) else {
        return false;
    };
    match profile.protocol_family {
        ProtocolFamily::OpenAiCompatible => {
            openai_family::supports_reasoning_option(profile.reasoning_dialect, model, effort)
        }
        ProtocolFamily::OpenAiResponses => true,
        ProtocolFamily::Anthropic => anthropic::anthropic_reasoning_config(model, effort, 4096)
            .1
            .is_some(),
        ProtocolFamily::Gemini => gemini::convert::gemini_thinking_budget(model, effort).is_some(),
        ProtocolFamily::Zhipu => matches!(effort, High | Max),
        ProtocolFamily::Ollama => false,
    }
}
