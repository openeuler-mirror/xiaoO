//! Launcher-configured limits for ACP sessions.

use std::{collections::HashSet, path::PathBuf, time::Duration};

use agent_types::{ReasoningEffort, TokenBudgetConfig};
use anyhow::{ensure, Result};
use compact::CompactionPolicy;
use llm_client::{LlmProviderWrapper, RequestPolicy};
use serde::Deserialize;

const DEFAULT_OUTPUT_RESERVE: usize = 2048;
const DEFAULT_CONTEXT_WINDOW: u32 = 32_768;
const MIN_CONTEXT_WINDOW: u32 = 4096;
const UNLIMITED_TURNS: u32 = 0;
const DEFAULT_RETRY_COUNT: u32 = 3;
const CONTROLLED_SYSTEM_RESERVE: usize = 512;
const CONTROLLED_HARD_LIMIT_RATIO: f64 = 0.9;

#[derive(Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ControlledLimits {
    pub retry_count: u32,
    pub llm_attempt_timeout_ms: Option<u64>,
    pub llm_total_timeout_ms: Option<u64>,
    /// Override the summary request's own limit only when set by the launcher.
    pub summary_llm_max_tokens: Option<u32>,
    pub history_max_events: Option<usize>,
    pub history_max_bytes: Option<usize>,
}

impl Default for ControlledLimits {
    fn default() -> Self {
        Self {
            retry_count: DEFAULT_RETRY_COUNT,
            llm_attempt_timeout_ms: None,
            llm_total_timeout_ms: None,
            summary_llm_max_tokens: None,
            history_max_events: None,
            history_max_bytes: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlledModelProfile {
    pub provider: String,
    pub model: String,
    pub api_base: Option<String>,
    pub api_key_env: Option<String>,
    pub api_key_file: Option<PathBuf>,
    pub context_window: Option<u32>,
    pub max_tokens: Option<u32>,
    pub reserved_for_output: Option<u32>,
    #[serde(default)]
    pub default_reasoning: ReasoningEffort,
    pub reasoning_efforts: Option<Vec<ReasoningEffort>>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlledRole {
    pub system_prompt: Option<String>,
    pub max_turns: Option<u32>,
    pub tools: Option<HashSet<String>>,
}

#[derive(Clone, Copy, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    #[default]
    Deny,
    Ask,
    Preauthorized,
}

#[derive(Clone, Copy, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct DelegationConfig {
    #[serde(default)]
    pub permission: Permission,
    #[serde(default)]
    pub exclusive_writer: bool,
    #[serde(default)]
    pub allow_interaction: bool,
    pub question_timeout_ms: Option<u64>,
    pub permission_timeout_ms: Option<u64>,
    pub operation_timeout_ms: Option<u64>,
    pub bash_timeout_ms: Option<u64>,
    pub grep_timeout_ms: Option<u64>,
}

impl DelegationConfig {
    pub fn question_timeout(self) -> Option<Duration> {
        self.question_timeout_ms.map(Duration::from_millis)
    }

    pub fn permission_timeout(self) -> Option<Duration> {
        self.permission_timeout_ms.map(Duration::from_millis)
    }

    pub fn operation_timeout(self) -> Option<Duration> {
        self.operation_timeout_ms.map(Duration::from_millis)
    }

    pub fn enabled(&self) -> bool {
        !matches!(self.permission, Permission::Deny)
    }
}

impl ControlledLimits {
    pub fn validate(&self, delegation: &DelegationConfig) -> Result<()> {
        for (field, value) in [
            ("llm_attempt_timeout_ms", self.llm_attempt_timeout_ms),
            ("llm_total_timeout_ms", self.llm_total_timeout_ms),
            ("question_timeout_ms", delegation.question_timeout_ms),
            ("permission_timeout_ms", delegation.permission_timeout_ms),
            ("operation_timeout_ms", delegation.operation_timeout_ms),
            ("bash_timeout_ms", delegation.bash_timeout_ms),
            ("grep_timeout_ms", delegation.grep_timeout_ms),
        ] {
            ensure!(value != Some(0), "{field} must be positive");
        }
        ensure!(
            self.summary_llm_max_tokens != Some(0),
            "summary_llm_max_tokens must be positive"
        );
        for (field, value) in [
            ("history_max_events", self.history_max_events),
            ("history_max_bytes", self.history_max_bytes),
        ] {
            ensure!(value != Some(0), "{field} must be positive");
        }
        Ok(())
    }

    pub(crate) fn request_policy(self, profile: &ControlledModelProfile) -> RequestPolicy {
        RequestPolicy {
            max_tokens: profile.max_tokens.map(|tokens| tokens as usize),
            background_max_tokens: self.summary_llm_max_tokens.map(|tokens| tokens as usize),
            attempt_timeout: self.llm_attempt_timeout_ms.map(Duration::from_millis),
            overall_timeout: self.llm_total_timeout_ms.map(Duration::from_millis),
            retry_count: self.retry_count,
        }
    }
}

impl ControlledModelProfile {
    pub(crate) fn validate_limits(&self) -> Result<()> {
        ensure!(
            self.context_window() >= MIN_CONTEXT_WINDOW,
            "profile context window must be at least {MIN_CONTEXT_WINDOW}"
        );
        ensure!(
            self.max_tokens != Some(0),
            "profile max_tokens must be positive"
        );
        Ok(())
    }

    pub(crate) fn validate_provider_limits(&self, provider: &LlmProviderWrapper) -> Result<()> {
        if let Some(tokens) = self.max_tokens {
            if llm_client::resolve_protocol_family(&self.provider)
                == Some(llm_client::ProtocolFamily::Anthropic)
            {
                for effort in self.reasoning_options() {
                    provider.validate_output_limit(tokens as usize, *effort)?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn context_window(&self) -> u32 {
        self.context_window.unwrap_or(DEFAULT_CONTEXT_WINDOW)
    }

    pub(crate) fn token_budget(&self) -> TokenBudgetConfig {
        TokenBudgetConfig {
            total_budget: self.context_window() as usize,
            reserved_for_output: self
                .reserved_for_output
                .map_or(DEFAULT_OUTPUT_RESERVE, |tokens| tokens as usize),
            reserved_for_system: CONTROLLED_SYSTEM_RESERVE,
            hard_limit_ratio: CONTROLLED_HARD_LIMIT_RATIO,
        }
    }

    pub fn validate_token_budget(&self) -> Result<()> {
        let budget = self.token_budget();
        ensure!(
            CompactionPolicy::from_budget(&budget).history_limit()? > 0,
            "context_window {} leaves no input history budget with reserved_for_output {} and system reserve {}",
            budget.total_budget,
            budget.reserved_for_output,
            budget.reserved_for_system,
        );
        Ok(())
    }
}

impl ControlledRole {
    pub(crate) fn validate_limits(&self) -> Result<()> {
        anyhow::ensure!(self.max_turns != Some(0), "role max_turns must be positive");
        Ok(())
    }

    pub(crate) fn turn_limit(&self) -> u32 {
        self.max_turns.unwrap_or(UNLIMITED_TURNS)
    }
}
