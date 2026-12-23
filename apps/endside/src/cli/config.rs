use crate::backend::GatewayBackendConfig;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use xiaoo_api::chat::HookerRegistryConfig;
use xiaoo_api::llm::RequestHeadersConfig;
use xiaoo_shared::gateway::llm_assembly::config::{require_model, trimmed, UserLlmConfig};
use xiaoo_shared::gateway::llm_assembly::required_api_key;
use xiaoo_shared::gateway::MemoryAutomationConfig;
use xiaoo_shared::mcp_support::{self, McpSection};
pub use xiaoo_shared::skills_support::SkillsSection;

const CONFIG_ENV_VAR: &str = "XIAOO_CONFIG";

/// ~/.config/xiaoo/config.toml
#[derive(Debug, Deserialize, Default)]
pub struct FileConfig {
    pub llm: Option<UserLlmConfig>,
    pub compact: Option<CompactSection>,
    pub skills: Option<SkillsSection>,
    #[serde(default)]
    pub trace: Option<Value>,
    pub hooker: Option<HookerRegistryConfig>,
    #[serde(default)]
    pub operation_backend: Option<GatewayBackendConfig>,
    #[serde(default)]
    pub subagent: BTreeMap<String, SubagentRoleConfig>,
    #[serde(default)]
    pub mcp: McpSection,
    #[serde(default)]
    pub memory_automation: MemoryAutomationConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct CompactSection {
    pub auto_compact_ratio: Option<f64>,
    pub blocking_ratio: Option<f64>,
    pub summary_max_tokens: Option<usize>,
    pub summary_preserve_tail: Option<usize>,
    pub summary_llm_max_tokens: Option<usize>,
    pub summary_llm_attempt_timeout_secs: Option<u64>,
}

impl CompactSection {
    /// True when no key is set.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Maps `[compact]` onto the shared override struct.
impl From<&CompactSection> for xiaoo_api::llm::CompactOverrides {
    fn from(section: &CompactSection) -> Self {
        Self {
            auto_compact_ratio: section.auto_compact_ratio,
            blocking_ratio: section.blocking_ratio,
            summary_max_tokens: section.summary_max_tokens,
            summary_preserve_tail: section.summary_preserve_tail,
            summary_llm_max_tokens: section.summary_llm_max_tokens,
            summary_llm_attempt_timeout_secs: section.summary_llm_attempt_timeout_secs,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SubagentRoleConfig {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub max_turns: Option<u32>,
    #[serde(default)]
    pub tools: BTreeMap<String, bool>,
}

impl FileConfig {
    pub fn resolve_path(path: Option<&str>) -> Option<PathBuf> {
        if let Some(path) = path.filter(|value| !value.trim().is_empty()) {
            return Some(PathBuf::from(path));
        }

        if let Some(path) = std::env::var_os(CONFIG_ENV_VAR)
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
        {
            return Some(path);
        }

        dirs::home_dir().map(|home| home.join(".config").join("xiaoo").join("config.toml"))
    }

    /// Load from the given path, or `~/.config/xiaoo/config.toml` by default.
    pub fn load(path: Option<&str>, debug: bool) -> Self {
        let Some(path) = Self::resolve_path(path) else {
            return Self::default();
        };
        Self::load_from_path(&path, debug)
    }

    pub fn load_from_path(path: &Path, debug: bool) -> Self {
        Self::read(path, debug, false).unwrap_or_else(|error| {
            eprintln!("[config] {error}");
            Self::default()
        })
    }

    pub fn try_load_from_path(path: &Path, debug: bool) -> Result<Self, String> {
        Self::read(path, debug, true)
    }

    fn read(path: &Path, debug: bool, require_valid_llm: bool) -> Result<Self, String> {
        let content = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
        };
        let root = toml::from_str::<toml::Value>(&content)
            .map_err(|_| format!("invalid TOML in {}", path.display()))?;
        let llm = match root
            .get("llm")
            .map(|section| parse_llm(section, path))
            .transpose()
        {
            Ok(llm) => llm,
            Err(error) if require_valid_llm => return Err(error),
            Err(error) => {
                // Skill commands can still use their own sections.
                eprintln!("[config] {error}");
                None
            }
        };
        if debug {
            eprintln!("[config] loaded {}", path.display());
        }
        Ok(Self {
            llm,
            compact: if require_valid_llm {
                root.get("compact")
                    .cloned()
                    .map(toml::Value::try_into)
                    .transpose()
                    .map_err(|_| format!("invalid [compact] in {}", path.display()))?
            } else {
                parse_optional_section(&root, "compact", path)
            },
            trace: parse_optional_section(&root, "trace", path),
            skills: parse_optional_section(&root, "skills", path),
            hooker: parse_optional_section(&root, "hooker", path),
            operation_backend: parse_optional_section(&root, "operation_backend", path),
            subagent: parse_optional_section(&root, "subagent", path).unwrap_or_default(),
            mcp: parse_optional_section(&root, "mcp", path).unwrap_or_default(),
            memory_automation: parse_optional_section(&root, "memory_automation", path)
                .unwrap_or_default(),
        })
    }

    pub fn resolve_mcp_servers(
        &self,
        explicit_path: Option<&Path>,
        workspace: &Path,
        home: Option<&Path>,
        toml_source: &Path,
    ) -> Result<Vec<mcp_support::McpServerConfig>, mcp_support::McpConfigError> {
        crate::support::config::load_merged_mcp_servers(
            &self.mcp.servers,
            explicit_path,
            workspace,
            home,
            toml_source,
        )
    }
}

fn parse_llm(section: &toml::Value, path: &Path) -> Result<UserLlmConfig, String> {
    let mut llm: UserLlmConfig = section.clone().try_into().map_err(|_| {
        // Never include TOML values in diagnostics.
        let field = if section.get("models").is_some() {
            "[llm] or [[llm.models]]"
        } else if section.get("request_header").is_some()
            || section.get("request_header_env").is_some()
        {
            "[llm], [llm.request_header] or [llm.request_header_env]"
        } else {
            "[llm]"
        };
        format!("invalid {field} in {}", path.display())
    })?;
    if section.get("models").is_some()
        && llm.models.is_empty()
        && llm.provider.is_none()
        && llm.model.is_none()
        && llm.profiles.is_empty()
        && llm.active_profile.is_none()
    {
        return Err(format!("empty [[llm.models]] in {}", path.display()));
    }
    llm.activate_first_model()
        .map_err(|e| format!("invalid llm config in {}: {e}", path.display()))?;
    Ok(llm)
}

/// A changed endpoint must not receive credentials or headers from the file.
pub(super) fn resolve_model(
    mut llm: UserLlmConfig,
    provider: Option<String>,
    model: Option<String>,
    api_base: Option<String>,
    api_key: Option<String>,
) -> Result<(UserLlmConfig, Option<String>), String> {
    let provider = trimmed(provider.or_else(|| llm.provider.clone()));
    let model = trimmed(model.or(llm.model));
    require_model(
        provider.as_deref().unwrap_or_default(),
        model.as_deref().unwrap_or_default(),
    )
    .map_err(|e| e.to_string())?;
    let switched_provider = llm
        .provider
        .as_deref()
        .zip(provider.as_deref())
        .is_none_or(|(old, new)| !old.eq_ignore_ascii_case(new));
    if switched_provider {
        llm.api_base = None;
        llm.context_window = None;
        llm.max_tokens = None;
        llm.reasoning_effort = None;
    }
    let api_base = trimmed(api_base).or_else(|| llm.api_base.clone());
    if switched_provider || api_base != llm.api_base {
        if llm.api_key_env.is_some() && api_key.is_none() {
            return Err("cannot use [llm].api_key_env with a different provider or API base; supply --api-key or use a matching config".into());
        }
        llm.request_headers = RequestHeadersConfig::default();
    }
    llm.api_base = api_base;
    llm.provider = provider;
    llm.model = model;
    let key = match api_key {
        Some(key) if key.trim().is_empty() => return Err("empty --api-key".into()),
        Some(key) => {
            llm.api_key_env = None;
            Some(key)
        }
        None => llm
            .api_key_env
            .as_deref()
            .map(required_api_key)
            .transpose()
            .map_err(|e| e.to_string())?,
    };
    Ok((llm, key))
}

fn parse_optional_section<T>(root: &toml::Value, key: &str, path: &std::path::Path) -> Option<T>
where
    T: DeserializeOwned,
{
    let section = root.get(key)?.clone();

    match section.try_into() {
        Ok(value) => Some(value),
        Err(_) => {
            // The raw error may quote values that carry secrets.
            eprintln!("[config] parse error in {} [{}]", path.display(), key);
            None
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/endside/cli/config_test.rs"]
mod tests;
