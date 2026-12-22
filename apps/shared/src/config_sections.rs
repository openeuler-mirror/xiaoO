//! 各入口共享的 `config.toml` 配置节 schema。
//!
//! CLI / TUI / Daemon / ACP 读取同一份 `config.toml`。凡是多个入口都会解析的
//! 配置节（agent 角色、agents 实例、LSP、compact、cron），其字段、键名、别名与
//! 缺省回落都在本模块单一声明，禁止在各端复制一份结构体后再各自漂移。
//!
//! 序列化字段保留 `skip_serializing_if`，供 TUI 的整文件回写保持“未设置”的
//! 原样拼写（尤其是 `agents.default_agent_id` 缺省时不物化为 `"main"`）。

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use xiaoo_api::llm::CompactOverrides;

use crate::builtin_agent_roles::{PLAN_AGENT_DESCRIPTION, PLAN_AGENT_ID, PLAN_AGENT_PROMPT};
use crate::config_defaults::{
    default_cron_jobs_dir, DEFAULT_AGENT_ID, DEFAULT_CRON_MAX_CONCURRENT_JOBS,
    DEFAULT_CRON_TIMEOUT_SECS,
};

// ── compact ─────────────────────────────────────────────────────

/// `[compact]` 配置节，CLI / TUI / Daemon 共用。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct CompactSection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocking_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_max_tokens: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_preserve_tail: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_llm_max_tokens: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_llm_attempt_timeout_secs: Option<u64>,
}

impl CompactSection {
    /// True when no key is set.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Maps `[compact]` onto the shared override struct.
impl From<&CompactSection> for CompactOverrides {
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

// ── agent roles ────────────────────────────────────────────────

/// `[agent.<role_id>]` role preset.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AgentRoleConfig {
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
    #[serde(default)]
    pub tools: BTreeMap<String, bool>,
}

/// `[subagent.<role_id>]` role preset.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SubagentRoleConfig {
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
    #[serde(default)]
    pub tools: BTreeMap<String, bool>,
}

/// Install the builtin `plan` role; rejects attempts to override it.
pub fn install_builtin_agent_roles(
    agent_roles: &mut BTreeMap<String, AgentRoleConfig>,
) -> Result<()> {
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

// ── agents (daemon instances) ──────────────────────────────────

/// `[agents]` section.
///
/// `default_agent_id` 保持 `Option<String>`：缺省（`None`）表示走回退链，
/// 回写配置时不能把它物化成 `"main"`。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AgentsConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub list: Vec<AgentConfig>,
}

/// One `[[agents.list]]` entry. TUI parses and round-trips every daemon-owned
/// field even when it does not consume it, so the shared file stays intact.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AgentConfig {
    pub id: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub default: bool,
    /// Explicit workspace pin; the daemon's configured workspace wins over a
    /// client-cwd hint when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<std::path::PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl AgentsConfig {
    /// Configured agent ids, preserving their configured spelling.
    pub fn ids(&self) -> Vec<&str> {
        self.list.iter().map(|agent| agent.id.as_str()).collect()
    }

    /// Shared default-agent resolution chain:
    /// non-blank `default_agent_id` → `default = true` entry → first entry →
    /// [`DEFAULT_AGENT_ID`]. An explicit id is trimmed; blank is treated as unset.
    pub fn resolve_default_agent_id(&self) -> String {
        if let Some(id) = self
            .default_agent_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            return id.to_string();
        }
        self.list
            .iter()
            .find(|agent| agent.default)
            .or_else(|| self.list.first())
            .map(|agent| agent.id.clone())
            .unwrap_or_else(|| DEFAULT_AGENT_ID.to_string())
    }

    /// Structural validation shared by every entry point:
    /// - ids are non-empty ASCII identifiers (`[A-Za-z0-9_-]`) and unique;
    /// - an explicit `default_agent_id` must name a listed agent;
    /// - at most one entry may set `default = true`.
    ///
    /// Profile-reference validation stays with the daemon, which owns the LLM
    /// profile table.
    pub fn validate(&self) -> Result<()> {
        let mut seen = std::collections::BTreeSet::new();
        for agent in &self.list {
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
            if !seen.insert(agent.id.as_str()) {
                bail!("duplicate agent id '{}'", agent.id);
            }
        }

        if let Some(default_id) = self
            .default_agent_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            if !self.list.iter().any(|agent| agent.id == default_id) {
                bail!("agents.default_agent_id '{}' does not exist", default_id);
            }
        }

        if self.list.iter().filter(|agent| agent.default).count() > 1 {
            bail!("only one agents.list item may set default=true");
        }

        Ok(())
    }
}

// ── lsp ────────────────────────────────────────────────────────

/// Top-level `[lsp]` section.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LspConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub disabled_servers: Vec<String>,
    #[serde(default)]
    pub extra_servers: Vec<ExtraServerConfig>,
}

/// A user-defined language server entry under `[[lsp.extra_servers]]`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExtraServerConfig {
    pub id: String,
    pub extensions: Vec<String>,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub root_markers: Vec<String>,
    pub language_id: String,
}

impl crate::lsp_support::ExtraServerConfigView for ExtraServerConfig {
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

// ── cron config ────────────────────────────────────────────────

/// `[cron]` section of `config.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronSection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs_dir: Option<String>,
    #[serde(default = "default_cron_max_concurrent_jobs")]
    pub max_concurrent_jobs: usize,
    #[serde(default = "default_cron_timeout_secs")]
    pub default_timeout_secs: u64,
}

impl Default for CronSection {
    fn default() -> Self {
        Self {
            jobs_dir: None,
            max_concurrent_jobs: DEFAULT_CRON_MAX_CONCURRENT_JOBS,
            default_timeout_secs: DEFAULT_CRON_TIMEOUT_SECS,
        }
    }
}

impl CronSection {
    /// Resolve `[cron].jobs_dir`: explicit value or the platform default.
    pub fn resolve_jobs_dir(&self) -> Result<String> {
        match self.jobs_dir.as_deref() {
            Some(dir) => Ok(dir.to_string()),
            None => default_cron_jobs_dir(),
        }
    }
}

fn default_cron_max_concurrent_jobs() -> usize {
    DEFAULT_CRON_MAX_CONCURRENT_JOBS
}

fn default_cron_timeout_secs() -> u64 {
    DEFAULT_CRON_TIMEOUT_SECS
}

#[cfg(test)]
#[path = "../../../tests/unit/shared/config_sections_test.rs"]
mod tests;
