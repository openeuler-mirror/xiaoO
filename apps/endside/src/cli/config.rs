use crate::backend::GatewayBackendConfig;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use xiaoo_api::chat::HookerRegistryConfig;
use xiaoo_api::llm::RequestHeadersConfig;
use xiaoo_shared::config::{read_config_file, ResolvedConfigPath};
pub use xiaoo_shared::config_sections::{CompactSection, SubagentRoleConfig};
use xiaoo_shared::gateway::llm_assembly::config::{require_model, trimmed, UserLlmConfig};
use xiaoo_shared::gateway::llm_assembly::required_api_key;
use xiaoo_shared::gateway::MemoryAutomationConfig;
use xiaoo_shared::mcp_support::{self, McpSection};
pub use xiaoo_shared::skills_support::SkillsSection;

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

impl FileConfig {
    /// `--config` > `XIAOO_CONFIG` > 平台默认路径（与 TUI / Daemon 同一入口）。
    pub fn resolve_path(path: Option<&str>) -> Result<ResolvedConfigPath, String> {
        xiaoo_shared::config::resolve_config_path(path.map(Path::new)).map_err(|e| e.to_string())
    }

    /// Load a resolved path with unified missing-file semantics: a path the
    /// user supplied via `--config` / `XIAOO_CONFIG` must exist, while an
    /// absent platform-default file just means “no file-backed settings”.
    pub fn try_load_resolved(resolved: &ResolvedConfigPath, debug: bool) -> Result<Self, String> {
        Self::read(&resolved.path, debug, true, resolved.is_explicit())
    }

    /// Tolerant load for commands that only consume non-LLM sections (`skill`).
    /// Invalid LLM settings are reported but do not block those commands.
    pub fn try_load_resolved_lenient(
        resolved: &ResolvedConfigPath,
        debug: bool,
    ) -> Result<Self, String> {
        Self::read(&resolved.path, debug, false, resolved.is_explicit())
    }

    /// Validate a user-supplied path before commands that do not read the file
    /// themselves (`skill` / `serve` / `attach` / `export`).
    pub fn ensure_resolved_present(resolved: &ResolvedConfigPath) -> Result<(), String> {
        if !resolved.is_explicit() {
            return Ok(());
        }
        match read_config_file(&resolved.path).map_err(|error| format!("{error:#}"))? {
            Some(_) => Ok(()),
            None => Err(format!(
                "config file not found: {}",
                resolved.path.display()
            )),
        }
    }

    fn read(
        path: &Path,
        debug: bool,
        require_valid_llm: bool,
        missing_is_error: bool,
    ) -> Result<Self, String> {
        let content = match read_config_file(path).map_err(|error| format!("{error:#}"))? {
            Some(content) => content,
            None if missing_is_error => {
                return Err(format!("config file not found: {}", path.display()))
            }
            None => return Ok(Self::default()),
        };
        let root = toml::from_str::<toml::Value>(&content).map_err(|error| {
            format!(
                "invalid TOML in {}{}",
                path.display(),
                xiaoo_shared::toml_errors::locate_toml_error(&content, &error)
            )
        })?;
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
        mcp_support::load_merged_mcp_servers(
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
