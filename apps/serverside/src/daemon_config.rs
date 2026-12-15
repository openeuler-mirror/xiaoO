use crate::channels::{
    build_feishu_runtime, build_telegram_runtime, ChannelRuntime, FeishuConfig,
    FeishuEventTransport, TelegramConfig, TelegramEventTransport,
};
use crate::httpserver::rate_limit::RateLimitConfig;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use xiaoo_api::chat::{HookerRegistryConfig, ReasoningEffort};
use xiaoo_api::llm::{
    apply_global_settings, CompactOverrides, FlatLlmConnection, FlatLlmConnectionTarget,
    LlmModelEntry, RateLimitSection, RequestHeadersConfig,
};
use xiaoo_shared::backend::GatewayBackendConfig;
use xiaoo_shared::builtin_agent_roles::{PLAN_AGENT_DESCRIPTION, PLAN_AGENT_ID, PLAN_AGENT_PROMPT};
use xiaoo_shared::cron::{CronExpression, CronJobConfig};
use xiaoo_shared::gateway::MemoryAutomationConfig;
use xiaoo_shared::lsp_support::LspServiceRegistry;
use xiaoo_shared::mcp_support::{
    load_json_servers, merge_server_configs, resolve_json_config_path, McpSection,
};
use xiaoo_shared::skills_support::SkillsConfig;
pub use xiaoo_shared::skills_support::SkillsSection;
use xiaoo_shared::toml_errors::locate_toml_error;

const DEFAULT_OUTPUT_TOKENS: usize = 16384;
const DEFAULT_SYSTEM_PROMPT: &str = include_str!("prompts/default_system_prompt.txt");

#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    pub llm: LlmConfig,
    #[serde(default)]
    pub vault: VaultConfig,
    #[serde(default)]
    pub channels: ChannelsConfig,
    #[serde(default)]
    pub http: HttpConfig,
    #[serde(default)]
    pub agent: BTreeMap<String, AgentRoleConfig>,
    #[serde(default)]
    pub subagent: BTreeMap<String, SubagentRoleConfig>,
    #[serde(default)]
    pub skills: Option<SkillsSection>,
    #[serde(default)]
    pub agents: AgentsConfig,
    #[serde(default)]
    pub paths: PathsConfig,
    #[serde(default)]
    pub trace: Option<TraceConfig>,
    #[serde(default)]
    pub compact: Option<CompactConfig>,
    #[serde(default)]
    pub hooker: HookerRegistryConfig,
    #[serde(default)]
    pub lsp: Option<LspConfig>,
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub cron: Option<CronSectionRaw>,
    #[serde(default)]
    pub mcp: McpSection,
    #[serde(default)]
    pub memory_automation: MemoryAutomationConfig,
    #[serde(default)]
    pub mcp_server: McpServerConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct VaultConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub use_sdf: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LlmConfig {
    #[serde(default)]
    pub active_profile: Option<String>,
    #[serde(default)]
    pub profiles: BTreeMap<String, LlmProfileConfig>,
    /// Ordered `[[llm.models]]` entries; entry 0 is active.
    #[serde(default)]
    pub models: Vec<LlmModelEntry>,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub api_base: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(flatten)]
    pub request_headers: xiaoo_api::llm::RequestHeadersConfig,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub context_window: Option<usize>,
    #[serde(default)]
    pub max_tokens: Option<usize>,
    #[serde(default)]
    pub kvcache_enabled: Option<bool>,
    #[serde(default)]
    pub kvcache_debug_enabled: Option<bool>,
    /// Optional in-process request admission gate (concurrency + rate).
    /// `None` means the section is absent: the built-in defaults still apply
    /// to remote endpoints while local endpoints (Ollama) stay exempt. Full
    /// semantics, including how presence lifts that exemption, live on
    /// [`RateLimitSection`].
    #[serde(default)]
    pub rate_limit: Option<RateLimitSection>,
    #[serde(skip)]
    models_normalized: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LlmProfileConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub provider: String,
    #[serde(default)]
    pub api_base: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(flatten)]
    pub request_headers: xiaoo_api::llm::RequestHeadersConfig,
    pub model: String,
    #[serde(default)]
    pub context_window: Option<usize>,
    #[serde(default)]
    pub max_tokens: Option<usize>,
    #[serde(default)]
    pub reasoning_effort: ReasoningEffort,
    #[serde(default)]
    pub kvcache_enabled: Option<bool>,
    #[serde(default)]
    pub kvcache_debug_enabled: Option<bool>,
}

impl LlmProfileConfig {
    pub(crate) fn from_model_entry(entry: &LlmModelEntry) -> Self {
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

impl LlmConfig {
    pub fn profile(&self, profile_id: &str) -> Result<&LlmProfileConfig> {
        let profile_id = profile_id.trim();
        if profile_id.is_empty() {
            bail!("llm profile id must not be empty");
        }
        let profile = self
            .profiles
            .get(profile_id)
            .ok_or_else(|| anyhow::anyhow!("llm profile `{profile_id}` does not exist"))?;
        if !profile.enabled {
            bail!("llm profile `{profile_id}` is disabled");
        }
        Ok(profile)
    }

    pub fn activate_profile(&mut self, requested: Option<&str>) -> Result<Option<String>> {
        if !self.models.is_empty() {
            // The array form has no named profiles to select.
            if let Some(requested) = requested.map(str::trim).filter(|value| !value.is_empty()) {
                bail!(
                    "profile selection ('{requested}') is not supported in the [[llm.models]] form; reorder the entries or use [llm.profiles] instead"
                );
            }
            return self.activate_first_model_entry();
        }

        if self.profiles.is_empty() {
            if self.provider.trim().is_empty() {
                bail!("llm.provider is required when llm.profiles is empty");
            }
            if self.model.trim().is_empty() {
                bail!("llm.model is required when llm.profiles is empty");
            }
            return Ok(None);
        }

        let profile_id = requested
            .or(self.active_profile.as_deref())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("llm.active_profile is required when profiles exist"))?
            .to_string();
        let profile = self.profile(&profile_id)?.clone();
        if profile.provider.trim().is_empty() {
            bail!("llm profile `{profile_id}` provider is required");
        }
        if profile.model.trim().is_empty() {
            bail!("llm profile `{profile_id}` model is required");
        }

        self.provider = profile.provider.clone();
        self.api_base = profile.api_base.clone();
        self.api_key_env = profile.api_key_env.clone();
        self.model = profile.model.clone();
        self.context_window = profile.context_window;
        self.max_tokens = profile.max_tokens;
        self.kvcache_enabled = profile.kvcache_enabled;
        self.kvcache_debug_enabled = profile.kvcache_debug_enabled;
        self.active_profile = Some(profile_id.clone());
        Ok(Some(profile_id))
    }

    fn activate_first_model_entry(&mut self) -> Result<Option<String>> {
        if self.models_normalized {
            return Ok(None);
        }
        let flat = FlatLlmConnection::from_parts(
            Some(self.provider.clone()),
            Some(self.model.clone()),
            self.api_key_env.clone(),
            self.api_base.clone(),
            self.request_headers.clone(),
            self.profiles.len(),
            self.active_profile.as_deref(),
        );
        let entry = LlmModelEntry::activate_entry(&self.models, &flat)?;
        entry.copy_into_flat(self);
        self.models_normalized = true;
        Ok(None)
    }
}

impl FlatLlmConnectionTarget for LlmConfig {
    fn set_provider(&mut self, provider: String) {
        self.provider = provider;
    }
    fn set_model(&mut self, model: String) {
        self.model = model;
    }
    fn set_api_base(&mut self, api_base: Option<String>) {
        self.api_base = api_base;
    }
    fn set_api_key_env(&mut self, api_key_env: Option<String>) {
        self.api_key_env = api_key_env;
    }
    fn set_request_headers(&mut self, request_headers: RequestHeadersConfig) {
        self.request_headers = request_headers;
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChannelsConfig {
    #[serde(default)]
    pub feishu: Option<FeishuChannelConfig>,
    #[serde(default)]
    pub telegram: Option<TelegramChannelConfig>,
    #[serde(default)]
    pub interaction_timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FeishuChannelConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, rename = "transport")]
    pub event_transport: FeishuEventTransport,
    #[serde(default)]
    pub channel_instance_id: Option<String>,
    #[serde(default)]
    pub app_id: Option<String>,
    #[serde(default)]
    pub app_secret_env: Option<String>,
    #[serde(default)]
    pub verification_token: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TelegramChannelConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub channel_instance_id: Option<String>,
    #[serde(default, rename = "transport")]
    pub event_transport: TelegramEventTransport,
    #[serde(default)]
    pub bot_token_env: Option<String>,
    #[serde(default)]
    pub webhook_secret_token: Option<String>,
    #[serde(default)]
    pub bot_username: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub polling_timeout_secs: Option<u64>,
    #[serde(default)]
    pub polling_limit: Option<u16>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct HttpConfig {
    #[serde(default)]
    pub bearer_token: Option<String>,
    #[serde(default)]
    pub bearer_token_env: Option<String>,
    /// Extra origins, beyond loopback ones, that may call the daemon API
    /// from a browser (for deployments fronted by a remote web UI). Loopback
    /// origins are always allowed; empty by default.
    #[serde(default)]
    pub allowed_origins: Vec<String>,
    #[serde(default)]
    pub rate_limit: Option<RateLimitConfig>,
    #[serde(default)]
    pub dashboard: Option<DashboardConfig>,
}

/// Optional `[http.dashboard]` section controlling the read-only session and
/// sandbox dashboard served on a separate HTTP port so it never clashes with
/// the bearer-protected runtime API on the main port.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct DashboardConfig {
    /// Whether the dashboard server should start. Defaults to `true` when the
    /// section is absent or the field is omitted.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Bind address. CLI `--dashboard-host` takes precedence over this value.
    #[serde(default)]
    pub host: Option<String>,
    /// Listen port. CLI `--dashboard-port` takes precedence over this value.
    #[serde(default)]
    pub port: Option<u16>,
}

impl DashboardConfig {
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AgentsConfig {
    #[serde(default)]
    pub default_agent_id: Option<String>,
    #[serde(default)]
    pub list: Vec<AgentConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AgentConfig {
    pub id: String,
    #[serde(default)]
    pub default: bool,
    #[serde(default)]
    pub workspace: Option<PathBuf>,
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub system_prompt: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AgentRoleConfig {
    #[serde(default)]
    #[allow(dead_code)]
    pub description: String,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub max_turns: Option<u32>,
    #[serde(default)]
    pub tools: BTreeMap<String, bool>,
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

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PathsConfig {
    #[serde(default)]
    pub data_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ServerConfig {
    #[serde(default)]
    pub operation_backend: Option<GatewayBackendConfig>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct McpServerConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub idle_timeout_secs: Option<u64>,
    #[serde(default)]
    pub session_keepalive_secs: Option<u64>,
    #[serde(default)]
    pub reaper_interval_secs: Option<u64>,
    #[serde(default)]
    pub allowed_origins: Vec<String>,
    #[serde(default)]
    pub chatbot: McpChatbotConfig,
    #[serde(default)]
    pub agent: McpAgentConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct McpChatbotConfig {
    #[serde(default)]
    pub bearer_token_env: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct McpAgentConfig {
    #[serde(default)]
    pub bearer_token_env: Option<String>,
    /// Optional fixed agent role preset for `/mcp/agent` sessions.
    ///
    /// This references an `[agent.<role_id>]` entry. MCP clients cannot
    /// override it per request.
    #[serde(default)]
    pub agent_role: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ResolvedMcpServerConfig {
    pub idle_timeout_secs: u64,
    pub session_keepalive_secs: u64,
    pub reaper_interval_secs: u64,
    pub allowed_origins: Vec<String>,
    pub chatbot_token: String,
    pub chatbot_workspace: PathBuf,
    pub agent_token: String,
    pub agent_role: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TraceConfig {
    /// Storage backend identifier: "moirai-sqlite" (default), "stdout", or "noop".
    #[serde(default)]
    pub storage_backend: Option<String>,
    /// Database path for moirai-sqlite backend. Defaults to trace crate's built-in default.
    #[serde(default)]
    pub db_path: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CompactConfig {
    #[serde(default)]
    pub auto_compact_ratio: Option<f64>,
    #[serde(default)]
    pub blocking_ratio: Option<f64>,
    #[serde(default)]
    pub summary_max_tokens: Option<usize>,
    #[serde(default)]
    pub summary_preserve_tail: Option<usize>,
    #[serde(default)]
    pub summary_llm_max_tokens: Option<usize>,
    #[serde(default)]
    pub summary_llm_attempt_timeout_secs: Option<u64>,
}

/// Maps `[compact]` onto the shared override struct.
impl From<&CompactConfig> for CompactOverrides {
    fn from(config: &CompactConfig) -> Self {
        Self {
            auto_compact_ratio: config.auto_compact_ratio,
            blocking_ratio: config.blocking_ratio,
            summary_max_tokens: config.summary_max_tokens,
            summary_preserve_tail: config.summary_preserve_tail,
            summary_llm_max_tokens: config.summary_llm_max_tokens,
            summary_llm_attempt_timeout_secs: config.summary_llm_attempt_timeout_secs,
        }
    }
}

/// Top-level `[lsp]` section.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct LspConfig {
    /// Set to true to enable the LSP service and the `lsp` tool.
    #[serde(default)]
    pub enabled: bool,

    /// Server IDs to disable (e.g. ["pyright"] to turn off the built-in pyright).
    #[serde(default)]
    pub disabled_servers: Vec<String>,

    /// Extra language servers not covered by the built-in list.
    #[serde(default)]
    pub extra_servers: Vec<ExtraServerConfig>,
}

/// A user-defined language server entry under `[[lsp.extra_servers]]`.
#[derive(Debug, Clone, Deserialize)]
pub struct ExtraServerConfig {
    pub id: String,
    pub extensions: Vec<String>,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub root_markers: Vec<String>,
    pub language_id: String,
}

impl xiaoo_shared::lsp_support::ExtraServerConfigView for ExtraServerConfig {
    fn id(&self) -> &str {
        &self.id
    }

    fn extensions(&self) -> &[String] {
        &self.extensions
    }

    fn command(&self) -> &str {
        &self.command
    }

    fn args(&self) -> &[String] {
        &self.args
    }

    fn root_markers(&self) -> &[String] {
        &self.root_markers
    }

    fn language_id(&self) -> &str {
        &self.language_id
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedAgentConfig {
    pub id: String,
    pub profile_id: Option<String>,
    pub model: String,
    pub system_prompt: String,
    pub workspace_root: PathBuf,
}

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub app: AppConfig,
    pub config_path: PathBuf,
}

impl DaemonConfig {
    pub fn load_from(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self::load_from_with_content(path)?.0)
    }

    /// Read and parse the config, returning the content from the same
    /// read — `run_daemon` hashes it into the identity reported via
    /// `/api/v1/health` (see `ConfigFileIdentity::from_loaded_content`).
    fn load_from_with_content(path: impl AsRef<Path>) -> Result<(Self, String)> {
        let config_path = path.as_ref().to_path_buf();
        let content = fs::read_to_string(&config_path)
            .with_context(|| format!("failed to read config {}", config_path.display()))?;
        let mut app: AppConfig = toml::from_str(&content).map_err(|error| {
            anyhow::anyhow!(
                "invalid TOML or config fields in {}{}",
                config_path.display(),
                locate_toml_error(&content, &error)
            )
        })?;
        app.llm
            .activate_profile(None)
            .with_context(|| format!("invalid llm config {}", config_path.display()))?;
        // Gate settings are process-global state, so they must be fixed before
        // the first provider is created. Every config load path funnels through
        // this function, and loading always precedes any provider assembly in
        // the daemon lifecycle — that ordering is the load-bearing constraint.
        if let Some(rate_limit) = app.llm.rate_limit {
            apply_global_settings(rate_limit.into());
        }
        validate_agents(&app)
            .with_context(|| format!("invalid agents config {}", config_path.display()))?;
        install_builtin_agent_roles(&mut app.agent)
            .with_context(|| format!("invalid config {}", config_path.display()))?;
        Ok((Self { app, config_path }, content))
    }

    pub fn load_with_mcp_config(
        path: impl AsRef<Path>,
        explicit_path: Option<&Path>,
        workspace: &Path,
        home: Option<&Path>,
    ) -> Result<Self> {
        Ok(Self::load_with_mcp_config_with_content(path, explicit_path, workspace, home)?.0)
    }

    /// [`Self::load_with_mcp_config`], also returning the config content
    /// for the startup identity (`run_daemon`).
    pub fn load_with_mcp_config_with_content(
        path: impl AsRef<Path>,
        explicit_path: Option<&Path>,
        workspace: &Path,
        home: Option<&Path>,
    ) -> Result<(Self, String)> {
        let (mut config, content) = Self::load_from_with_content(path)?;
        let json_source = resolve_json_config_path(explicit_path, workspace, home);
        let json_servers = load_json_servers(explicit_path, workspace, home)
            .context("failed to load MCP JSON config")?;
        let fallback_json_source = workspace.join(".mcp.json");
        config.app.mcp.servers = merge_server_configs(
            std::mem::take(&mut config.app.mcp.servers),
            json_servers,
            &config.config_path,
            json_source.as_deref().unwrap_or(&fallback_json_source),
        )
        .context("failed to merge MCP server configs")?;
        Ok((config, content))
    }

    pub fn resolve_agent(&self) -> Result<ResolvedAgentConfig> {
        let default_agent_id = self
            .app
            .agents
            .default_agent_id
            .clone()
            .or_else(|| {
                self.app
                    .agents
                    .list
                    .iter()
                    .find(|agent| agent.default)
                    .map(|agent| agent.id.clone())
            })
            .or_else(|| self.app.agents.list.first().map(|agent| agent.id.clone()))
            .unwrap_or_else(|| "main".to_string());

        self.resolve_agent_by_id(&default_agent_id)
    }

    pub fn resolve_agent_by_id(&self, agent_id: &str) -> Result<ResolvedAgentConfig> {
        let agent_id = agent_id.trim();
        if agent_id.is_empty() {
            bail!("agent id must not be empty");
        }
        let explicit = self
            .app
            .agents
            .list
            .iter()
            .find(|agent| agent.id == agent_id)
            .cloned();
        if explicit.is_none() && !self.app.agents.list.is_empty() {
            bail!("agent '{}' does not exist", agent_id);
        }

        let profile_id = explicit
            .as_ref()
            .and_then(|agent| agent.profile_id.clone())
            .or_else(|| self.app.llm.active_profile.clone());
        let model = profile_id
            .as_deref()
            .map(|id| {
                self.app
                    .llm
                    .profile(id)
                    .map(|profile| profile.model.clone())
            })
            .transpose()?
            .unwrap_or_else(|| self.app.llm.model.clone());
        let system_prompt = explicit
            .as_ref()
            .and_then(|agent| agent.system_prompt.clone())
            .unwrap_or_else(|| {
                DEFAULT_SYSTEM_PROMPT
                    .trim_end_matches(['\r', '\n'])
                    .to_string()
            });
        let workspace_root = explicit
            .as_ref()
            .and_then(|agent| agent.workspace.clone())
            .or_else(|| {
                self.app
                    .paths
                    .data_dir
                    .as_ref()
                    .map(|data_dir| data_dir.join("workspace").join(agent_id))
            })
            .unwrap_or_else(|| default_user_workspace_dir(agent_id));

        Ok(ResolvedAgentConfig {
            id: agent_id.to_string(),
            profile_id,
            model,
            system_prompt,
            workspace_root,
        })
    }

    pub fn interaction_timeout_secs(&self) -> u64 {
        self.app.channels.interaction_timeout_secs.unwrap_or(600)
    }

    pub fn server_operation_backend(&self) -> Option<GatewayBackendConfig> {
        self.app.server.operation_backend.clone()
    }

    pub fn resolve_mcp_server_config(&self) -> Result<Option<ResolvedMcpServerConfig>> {
        let config = &self.app.mcp_server;
        if !config.enabled {
            return Ok(None);
        }

        if let Some(backend) = self.server_operation_backend() {
            if backend.kind != "local" {
                bail!(
                    "mcp_server.agent requires server.operation_backend.kind = \"local\"; found `{}`",
                    backend.kind
                );
            }
        }

        let chatbot_token_env = normalize_optional_string(config.chatbot.bearer_token_env.clone())
            .unwrap_or_else(|| "XIAOO_MCP_CHATBOT_TOKEN".to_string());
        let agent_token_env = normalize_optional_string(config.agent.bearer_token_env.clone())
            .unwrap_or_else(|| "XIAOO_MCP_AGENT_TOKEN".to_string());
        let agent_role = normalize_optional_string(config.agent.agent_role.clone());
        if let Some(role_id) = agent_role.as_deref() {
            if !self.app.agent.contains_key(role_id) {
                bail!("mcp_server.agent.agent_role references unknown agent role `{role_id}`");
            }
        }
        let chatbot_token =
            required_env_secret("mcp_server.chatbot.bearer_token_env", &chatbot_token_env)?;
        let agent_token =
            required_env_secret("mcp_server.agent.bearer_token_env", &agent_token_env)?;
        if chatbot_token == agent_token {
            bail!("MCP chatbot and agent bearer tokens must be different");
        }

        let workspace = config
            .chatbot
            .workspace
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("~/.xiaoo/mcp-chatbot-empty");
        let workspace = PathBuf::from(shellexpand::tilde(workspace).into_owned());
        fs::create_dir_all(&workspace).with_context(|| {
            format!(
                "failed to create mcp_server.chatbot.workspace {}",
                workspace.display()
            )
        })?;
        if !workspace.is_dir() {
            bail!(
                "mcp_server.chatbot.workspace must be a directory: {}",
                workspace.display()
            );
        }
        let mut entries = fs::read_dir(&workspace).with_context(|| {
            format!(
                "mcp_server.chatbot.workspace is not readable: {}",
                workspace.display()
            )
        })?;
        if entries.next().transpose()?.is_some() {
            bail!(
                "mcp_server.chatbot.workspace must be empty; refusing to clean {}",
                workspace.display()
            );
        }
        let chatbot_workspace = workspace.canonicalize().with_context(|| {
            format!(
                "failed to canonicalize mcp_server.chatbot.workspace {}",
                workspace.display()
            )
        })?;

        let allowed_origins = config
            .allowed_origins
            .iter()
            .map(|origin| origin.trim())
            .filter(|origin| !origin.is_empty())
            .map(ToString::to_string)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        let idle_timeout_secs = mcp_timeout_secs(config.idle_timeout_secs, "idle_timeout_secs")?;
        if idle_timeout_secs == 0 {
            tracing::warn!(
                "mcp_server.idle_timeout_secs = 0 disables idle runtime reaping; idle \
                 sessions hold local backends indefinitely (unbounded growth); records \
                 are still lost on daemon restart"
            );
        }
        let (session_keepalive_secs, keepalive_nominal) =
            resolve_mcp_session_keepalive(config.session_keepalive_secs, idle_timeout_secs)?;
        if config.session_keepalive_secs == Some(0) {
            tracing::warn!(
                "mcp_server.session_keepalive_secs = 0 disables protocol session expiry; \
                 sessions orphaned by silently dropped connections are never reclaimed \
                 (rmcp upstream discourages this behind proxies)"
            );
        } else if idle_timeout_secs == 0 {
            tracing::warn!(
                nominal = keepalive_nominal,
                "mcp_server.session_keepalive_secs raised to no-expiry because \
                 idle_timeout_secs = 0; protocol sessions now never expire"
            );
        } else if idle_timeout_secs > keepalive_nominal {
            tracing::info!(
                from = keepalive_nominal,
                to = idle_timeout_secs,
                "mcp_server.session_keepalive_secs raised to cover idle_timeout_secs"
            );
        }
        let reaper_interval_secs = config
            .reaper_interval_secs
            .unwrap_or(MCP_REAPER_INTERVAL_DEFAULT_SECS);
        if reaper_interval_secs == 0 {
            bail!("mcp_server.reaper_interval_secs must be greater than zero");
        }

        Ok(Some(ResolvedMcpServerConfig {
            idle_timeout_secs,
            session_keepalive_secs,
            reaper_interval_secs,
            allowed_origins,
            chatbot_token,
            chatbot_workspace,
            agent_token,
            agent_role,
        }))
    }

    pub fn http_bearer_token(&self) -> Result<Option<String>> {
        let direct = self
            .app
            .http
            .bearer_token
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let env_name = self
            .app
            .http
            .bearer_token_env
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());

        if direct.is_some() && env_name.is_some() {
            bail!("http.bearer_token and http.bearer_token_env are mutually exclusive");
        }

        if let Some(token) = direct {
            return Ok(Some(token.to_string()));
        }

        let Some(env_name) = env_name else {
            return Ok(None);
        };

        let token = env::var(env_name)
            .with_context(|| format!("failed to read HTTP bearer token from env `{env_name}`"))?;
        let trimmed = token.trim();
        if trimmed.is_empty() {
            bail!("environment variable `{env_name}` for http.bearer_token_env is empty");
        }

        Ok(Some(trimmed.to_string()))
    }

    /// Resolves the dashboard listen host. CLI `--dashboard-host` (passed in
    /// as `cli_host`) takes precedence over `[http.dashboard].host`; both
    /// default to `127.0.0.1` so the dashboard is only reachable locally
    /// unless explicitly exposed.
    pub fn dashboard_host(&self, cli_host: Option<String>) -> String {
        cli_host
            .or_else(|| {
                self.app
                    .http
                    .dashboard
                    .as_ref()
                    .and_then(|d| d.host.clone())
            })
            .unwrap_or_else(|| "127.0.0.1".to_string())
    }

    /// Resolves the requested dashboard port. CLI `--dashboard-port` (passed
    /// in as `cli_port`) takes precedence over `[http.dashboard].port`; both
    /// default to `28081`. Returns `None` when the dashboard is disabled via
    /// `[http.dashboard].enabled = false`.
    pub fn dashboard_port(&self, cli_port: Option<u16>) -> Option<u16> {
        let dashboard = self.app.http.dashboard.as_ref();
        if let Some(d) = dashboard {
            if !d.is_enabled() {
                return None;
            }
        }
        Some(
            cli_port
                .or_else(|| dashboard.and_then(|d| d.port))
                .unwrap_or(28_081),
        )
    }

    pub fn feishu_config(&self) -> Result<Option<FeishuConfig>> {
        let Some(feishu) = self.app.channels.feishu.as_ref() else {
            return Ok(None);
        };
        if !feishu.enabled {
            return Ok(None);
        }

        let app_id = required_field("channels.feishu.app_id", feishu.app_id.as_deref())?;
        let app_secret_env = required_field(
            "channels.feishu.app_secret_env",
            feishu.app_secret_env.as_deref(),
        )?;
        let verification_token = match feishu.event_transport {
            FeishuEventTransport::Webhook => Some(required_field(
                "channels.feishu.verification_token",
                feishu.verification_token.as_deref(),
            )?),
            FeishuEventTransport::Websocket => feishu
                .verification_token
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string),
        };
        let base_url = feishu
            .base_url
            .clone()
            .unwrap_or_else(|| "https://open.feishu.cn".to_string());

        Ok(Some(FeishuConfig {
            channel_instance_id: normalize_optional_string(feishu.channel_instance_id.clone()),
            app_id,
            app_secret_env,
            event_transport: feishu.event_transport,
            verification_token,
            base_url,
            parse_file_messages: false,
            max_file_download_bytes: 0,
            max_file_text_chars: 0,
        }))
    }

    pub fn telegram_config(&self) -> Result<Option<TelegramConfig>> {
        let Some(telegram) = self.app.channels.telegram.as_ref() else {
            return Ok(None);
        };
        if !telegram.enabled {
            return Ok(None);
        }

        let bot_token_env = required_field(
            "channels.telegram.bot_token_env",
            telegram.bot_token_env.as_deref(),
        )?;

        Ok(Some(TelegramConfig {
            channel_instance_id: normalize_optional_string(telegram.channel_instance_id.clone()),
            event_transport: telegram.event_transport,
            bot_token_env,
            webhook_secret_token: normalize_optional_string(telegram.webhook_secret_token.clone()),
            bot_username: normalize_optional_string(telegram.bot_username.clone()),
            base_url: telegram
                .base_url
                .clone()
                .unwrap_or_else(|| "https://api.telegram.org".to_string()),
            polling_timeout_secs: telegram.polling_timeout_secs.unwrap_or(50),
            polling_limit: telegram.polling_limit.unwrap_or(100),
        }))
    }

    pub fn channel_runtimes(&self) -> Result<Vec<ChannelRuntime>> {
        let mut runtimes = Vec::new();
        if let Some(feishu) = self.feishu_config()? {
            if feishu.event_transport == FeishuEventTransport::Webhook {
                runtimes.push(build_feishu_runtime(feishu).map_err(anyhow::Error::new)?);
            }
        }
        if let Some(telegram) = self.telegram_config()? {
            if telegram.event_transport == TelegramEventTransport::Webhook {
                runtimes.push(build_telegram_runtime(telegram).map_err(anyhow::Error::new)?);
            }
        }
        Ok(runtimes)
    }

    pub fn resolve_skills_config(&self) -> SkillsConfig {
        let mut skills_dirs = Vec::new();

        // Priority 1: Project level (highest)
        skills_dirs.push(PathBuf::from(".xiaoo/skills"));

        // Priority 2: Config file user dirs (medium)
        if let Some(skills) = self.app.skills.as_ref() {
            if let Some(extra_dirs) = skills.dirs.as_ref() {
                for dir in extra_dirs {
                    skills_dirs.push(PathBuf::from(dir));
                }
            }
        }

        // Priority 3: User level
        if let Some(home) = dirs::home_dir() {
            skills_dirs.push(home.join(".xiaoo").join("skills"));
        }

        // Priority 4: System level (lowest) - for built-in skills like xiaoo-guardian
        skills_dirs.push(PathBuf::from("/usr/lib/.xiaoo/skills"));

        SkillsConfig {
            skills_dirs,
            allow_scripts: self
                .app
                .skills
                .as_ref()
                .and_then(|skills| skills.allow_scripts)
                .unwrap_or(false),
            disabled: self
                .app
                .skills
                .as_ref()
                .map(|skills| skills.disabled.iter().cloned().collect())
                .unwrap_or_default(),
            max_listing_description_chars: SkillsSection::resolve_listing_limit(
                self.app.skills.as_ref(),
            ),
            ..SkillsConfig::default()
        }
    }

    pub fn max_output_tokens(&self) -> usize {
        self.app.llm.max_tokens.unwrap_or(DEFAULT_OUTPUT_TOKENS)
    }

    pub fn resolve_trace_config(&self) -> serde_json::Value {
        let Some(trace) = self.app.trace.as_ref() else {
            return serde_json::Value::Object(serde_json::Map::new());
        };
        let mut map = serde_json::Map::new();
        if let Some(backend) = &trace.storage_backend {
            map.insert(
                "storage_backend".to_string(),
                serde_json::Value::String(backend.clone()),
            );
        }
        if let Some(db_path) = &trace.db_path {
            map.insert(
                "db_path".to_string(),
                serde_json::Value::String(db_path.clone()),
            );
        }
        serde_json::Value::Object(map)
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn resolve_compact_config(&self) -> Option<&CompactConfig> {
        self.app.compact.as_ref()
    }

    /// Build a [`LspServiceRegistry`] if `[lsp] enabled = true`, otherwise return `None`.
    ///
    /// The registry constructs one [`LspService`] per operation backend on demand,
    /// so each session uses the LSP servers bound to its own backend.
    pub fn build_lsp_registry(&self) -> Option<Arc<LspServiceRegistry>> {
        let lsp = self.app.lsp.as_ref()?;
        if !lsp.enabled {
            return None;
        }

        let extra = xiaoo_shared::lsp_support::build_extra_server_configs(&lsp.extra_servers);
        Some(Arc::new(LspServiceRegistry::new_with_disabled(
            extra,
            lsp.disabled_servers.clone(),
        )))
    }

    /// Returns a reference to the `[cron]` section of config.toml, if present.
    pub fn cron_section(&self) -> Option<&CronSectionRaw> {
        self.app.cron.as_ref()
    }

    /// Load `jobs.toml`, parse cron expressions, merge global defaults,
    /// and return a list of validated [`CronJobConfig`]s.
    ///
    /// Returns an empty `Vec` when:
    /// - config.toml has no `[cron]` section, or
    /// - `jobs.toml` does not exist / contains no jobs.
    pub fn resolve_cron_jobs(&self) -> Result<Vec<CronJobConfig>> {
        let global = match self.cron_section() {
            Some(cfg) => cfg,
            None => return Ok(Vec::new()),
        };

        let jobs_dir = shellexpand::tilde(&global.jobs_dir).into_owned();
        let jobs_file = Path::new(&jobs_dir).join("jobs.toml");

        if !jobs_file.exists() {
            tracing::info!(path = %jobs_file.display(), "cron jobs.toml not found, no jobs loaded");
            return Ok(Vec::new());
        }

        let content = std::fs::read_to_string(&jobs_file)
            .with_context(|| format!("failed to read {}", jobs_file.display()))?;
        let raw: CronJobsFileRaw = toml::from_str(&content)
            .with_context(|| format!("failed to parse {}", jobs_file.display()))?;

        let mut jobs = Vec::with_capacity(raw.job.len());
        let mut seen_names = HashSet::new();
        for raw_job in raw.job {
            if !seen_names.insert(raw_job.name.clone()) {
                bail!("duplicate cron job name: '{}'", raw_job.name);
            }

            let cron = CronExpression::parse(&raw_job.cron)
                .map_err(|e| anyhow::anyhow!("job '{}' has invalid cron: {}", raw_job.name, e))?;
            let timeout_secs = raw_job.timeout_secs.unwrap_or(global.default_timeout_secs);
            jobs.push(CronJobConfig {
                name: raw_job.name,
                description: raw_job.description,
                cron,
                prompt: raw_job.prompt,
                agent_role: raw_job.agent_role,
                timeout_secs,
                enabled: raw_job.enabled,
                max_retries: raw_job.max_retries,
                retry_delay_secs: raw_job.retry_delay_secs,
            });
        }

        Ok(jobs)
    }
}

pub(crate) const MCP_TIMEOUT_DEFAULT_SECS: u64 = 600;
pub(crate) const MCP_TIMEOUT_FLOOR_SECS: u64 = 300;
pub(crate) const MCP_REAPER_INTERVAL_DEFAULT_SECS: u64 = 30;

pub(crate) fn mcp_timeout_secs(raw: Option<u64>, field: &str) -> Result<u64> {
    match raw {
        None => Ok(MCP_TIMEOUT_DEFAULT_SECS),
        Some(0) => Ok(0),
        Some(secs) if (1..MCP_TIMEOUT_FLOOR_SECS).contains(&secs) => {
            bail!("mcp_server.{field} must be 0 or at least {MCP_TIMEOUT_FLOOR_SECS}")
        }
        Some(secs) => Ok(secs),
    }
}

/// 返回 `(生效值, 原始值)`：任一为 0 表示永不过期，否则生效值为
/// `max(原始值, idle_timeout_secs)`，保证协议 session 不先于 runtime 过期。
pub(crate) fn resolve_mcp_session_keepalive(
    raw_keepalive: Option<u64>,
    idle_timeout_secs: u64,
) -> Result<(u64, u64)> {
    let nominal = mcp_timeout_secs(raw_keepalive, "session_keepalive_secs")?;
    if nominal == 0 || idle_timeout_secs == 0 {
        return Ok((0, nominal));
    }
    Ok((nominal.max(idle_timeout_secs), nominal))
}

fn validate_agents(app: &AppConfig) -> Result<()> {
    let mut ids = std::collections::HashSet::new();
    for agent in &app.agents.list {
        if agent.id.is_empty()
            || !agent
                .id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        {
            bail!(
                "agent id '{}' must use letters, numbers, '_' or '-'",
                agent.id
            );
        }
        if !ids.insert(agent.id.as_str()) {
            bail!("duplicate agent id '{}'", agent.id);
        }
        if let Some(profile_id) = agent.profile_id.as_deref() {
            app.llm.profile(profile_id)?;
        }
    }
    if let Some(default_id) = app.agents.default_agent_id.as_deref() {
        if !app.agents.list.iter().any(|agent| agent.id == default_id) {
            bail!("agents.default_agent_id '{}' does not exist", default_id);
        }
    }
    if app.agents.list.iter().filter(|agent| agent.default).count() > 1 {
        bail!("only one agents.list item may set default=true");
    }
    Ok(())
}

fn install_builtin_agent_roles(agent_roles: &mut BTreeMap<String, AgentRoleConfig>) -> Result<()> {
    if agent_roles.contains_key(PLAN_AGENT_ID) {
        bail!("agent role `{PLAN_AGENT_ID}` is builtin and cannot be overridden in config");
    }

    agent_roles.insert(
        PLAN_AGENT_ID.to_string(),
        AgentRoleConfig {
            description: PLAN_AGENT_DESCRIPTION.to_string(),
            prompt: Some(PLAN_AGENT_PROMPT.to_string()),
            max_turns: None,
            tools: BTreeMap::from([
                ("bash".to_string(), false),
                ("file_edit".to_string(), false),
                ("file_write".to_string(), false),
                ("send_file".to_string(), false),
                ("spawn_subagent".to_string(), false),
            ]),
        },
    );

    Ok(())
}

pub fn resolve_config_path(explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path);
    }

    if let Ok(path) = env::var("XIAOO_CONFIG") {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }

    if let Some(home) = home_dir() {
        let xdg = home.join(".config/xiaoo/config.toml");
        if xdg.exists() {
            return Ok(xdg);
        }
    }

    Ok(PathBuf::from("config.toml"))
}

fn required_field(field_name: &str, value: Option<&str>) -> Result<String> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        bail!("{field_name} is required when the channel is enabled");
    };
    Ok(value.to_string())
}

fn required_env_secret(field_name: &str, env_name: &str) -> Result<String> {
    let token = env::var(env_name)
        .with_context(|| format!("failed to read {field_name} from env `{env_name}`"))?;
    let token = token.trim();
    if token.is_empty() {
        bail!("environment variable `{env_name}` for {field_name} is empty");
    }
    Ok(token.to_string())
}

fn normalize_optional_string(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME").map(PathBuf::from)
}

fn default_user_workspace_dir(agent_id: &str) -> PathBuf {
    home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".xiaoo")
        .join("workspace")
        .join(agent_id)
}

// ── Cron types ──────────────────────────────────────────────────

/// Mirror of `config.toml`'s `[cron]` section.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CronSectionRaw {
    #[serde(default = "default_cron_jobs_dir")]
    pub jobs_dir: String,

    #[serde(default = "default_max_concurrent")]
    pub max_concurrent_jobs: usize,

    #[serde(default = "default_cron_timeout")]
    pub default_timeout_secs: u64,
}

/// Top-level structure of `jobs.toml`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CronJobsFileRaw {
    #[serde(default)]
    pub job: Vec<CronJobRaw>,
}

/// Single `[[job]]` entry in `jobs.toml`.
#[derive(Debug, Clone, Deserialize)]
pub struct CronJobRaw {
    pub name: String,

    #[serde(default)]
    pub description: Option<String>,

    pub cron: String,

    pub prompt: String,

    #[serde(default)]
    pub agent_role: Option<String>,

    #[serde(default)]
    pub timeout_secs: Option<u64>,

    #[serde(default = "default_true")]
    pub enabled: bool,

    #[serde(default)]
    pub max_retries: u32,

    #[serde(default = "default_retry_delay")]
    pub retry_delay_secs: u64,
}

// ── Default helpers ─────────────────────────────────────────────

fn default_cron_jobs_dir() -> String {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    home.join(".config/xiaoo/cron")
        .to_string_lossy()
        .into_owned()
}

fn default_max_concurrent() -> usize {
    3
}

fn default_cron_timeout() -> u64 {
    3600
}

fn default_true() -> bool {
    true
}

fn default_retry_delay() -> u64 {
    60
}

#[cfg(test)]
#[path = "../../../tests/unit/serverside/daemon_config_test.rs"]
mod tests;
