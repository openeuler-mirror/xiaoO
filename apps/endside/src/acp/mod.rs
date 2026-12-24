mod delegation;
mod elicitation;
mod server;
mod state;

use std::{collections::BTreeMap, ffi::OsString, path::PathBuf};

use anyhow::{bail, ensure, Result};
use serde::Deserialize;
use xiaoo_shared::gateway::controlled_limits::{
    ControlledLimits, ControlledModelProfile, ControlledRole, DelegationConfig,
};
use xiaoo_shared::gateway::controlled_mcp::ControlledMcpProfile;
use xiaoo_shared::gateway::controlled_session::{
    ControlledModel, SessionCredentials, UserModelSettings,
};
use xiaoo_shared::gateway::llm_assembly::{ModelBudget, UserModelInput};

use crate::build_identity;
use crate::gateway_api::runtime_request::resolve_model_token_budget;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    default_model: String,
    limits: ControlledLimits,
    delegation: DelegationConfig,
    models: BTreeMap<String, ControlledModelProfile>,
    #[serde(skip)]
    user_model: Option<(UserModelInput, UserModelSettings)>,
    #[serde(skip)]
    model_error: Option<String>,
    roles: BTreeMap<String, ControlledRole>,
    default_role: Option<String>,
    mcp_servers: BTreeMap<String, ControlledMcpProfile>,
}

impl Config {
    fn load(path: PathBuf) -> Result<Self> {
        let contents = std::fs::read_to_string(path)
            .map_err(|_| anyhow::anyhow!("cannot read ACP configuration"))?;
        // TOML diagnostics include input contents; do not print them.
        let invalid = |_| anyhow::anyhow!("invalid ACP configuration");
        let table: toml::Table = toml::from_str(&contents).map_err(invalid)?;
        let has_models = table.contains_key("default_model") || table.contains_key("models");
        let config: Self = toml::Value::Table(table).try_into().map_err(invalid)?;
        ensure!(
            !has_models || config.models.contains_key(&config.default_model),
            "default_model must name a configured profile"
        );
        for (id, profile) in &config.models {
            ensure!(
                !id.is_empty()
                    && id
                        .bytes()
                        .all(|ch| ch.is_ascii_alphanumeric() || b"-_.".contains(&ch)),
                "invalid model profile identifier"
            );
            profile.validate()?;
        }
        ensure!(
            match &config.default_role {
                Some(id) => config.roles.contains_key(id),
                None => config.roles.is_empty(),
            },
            "default_role must name a configured role"
        );
        for (id, role) in &config.roles {
            ensure!(!id.is_empty(), "role profile identifier must be nonempty");
            role.validate()?;
        }
        ensure!(
            config.mcp_servers.is_empty()
                || (config.delegation.enabled() && config.mcp_servers.len() <= 8),
            "HTTP MCP requires delegated tools and at most eight approved servers"
        );
        for (id, profile) in &config.mcp_servers {
            profile.validate(id)?;
        }
        config.limits.validate(&config.delegation)?;
        Ok(config)
    }

    fn model<'a>(
        &'a self,
        profile: &'a ControlledModelProfile,
        credentials: &SessionCredentials,
    ) -> ControlledModel<'a> {
        ControlledModel(
            profile,
            self.user_model
                .as_ref()
                .map(|(input, settings)| (input, settings)),
            credentials.clone(),
        )
    }
}

async fn user_model() -> Result<(ControlledModelProfile, UserModelInput, UserModelSettings), String>
{
    let path = crate::parse_config_path_from(std::iter::empty::<OsString>())
        .map_err(|_| "user model config not found")?
        .path;
    user_model_from_path(&path).await
}

pub(crate) async fn user_model_from_path(
    path: &std::path::Path,
) -> Result<(ControlledModelProfile, UserModelInput, UserModelSettings), String> {
    let (config, _) = crate::config::Config::load_from_with_content(path).map_err(|error| {
        let io_error = error.downcast_ref::<std::io::Error>();
        if io_error.is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) {
            "user model config not found"
        } else {
            "cannot load user model config"
        }
    })?;
    let llm = &config.llm;
    xiaoo_shared::gateway::llm_assembly::config::require_model(&llm.provider, &llm.model)
        .map_err(|_| "user model is not configured")?;
    let compact = xiaoo_api::llm::CompactOverrides::from(&config.compact);
    compact
        .validate()
        .map_err(|error| format!("invalid [compact] section: {error}"))?;
    let profile = ControlledModelProfile {
        provider: llm.provider.clone(),
        model: llm.model.clone(),
        api_base: (!llm.api_base.trim().is_empty()).then(|| llm.api_base.clone()),
        api_key_env: llm.api_key_env.clone(),
        api_key_file: None,
        context_window: None,
        max_tokens: llm.max_tokens,
        reserved_for_output: None,
        default_reasoning: llm.reasoning_effort,
        reasoning_efforts: Some(vec![llm.reasoning_effort]),
    };
    crate::config::init_llm_secrets(path).map_err(|_| "cannot load user model credentials")?;
    let input = profile.user_input(llm.request_headers.clone())?;
    let ModelBudget {
        max_tokens,
        token_budget: budget,
    } = resolve_model_token_budget(&config, path).await?;
    let profile = ControlledModelProfile {
        max_tokens: Some(max_tokens),
        context_window: u32::try_from(budget.total_budget).ok(),
        reserved_for_output: u32::try_from(budget.reserved_for_output).ok(),
        ..profile
    };
    llm.apply_rate_limit();
    let settings = UserModelSettings {
        token_budget: budget,
        compact,
        kvcache_enabled: llm.kvcache_enabled.unwrap_or_default(),
        kvcache_debug_enabled: llm.kvcache_debug_enabled.unwrap_or_default(),
    };
    Ok((profile, input, settings))
}

pub(crate) async fn run(mut args: impl Iterator<Item = OsString>) -> Result<()> {
    const USAGE: &str = "xiaoo acp [--config FILE] | --version [--verbose]";
    let flag = args.next();
    match (
        flag.as_deref().and_then(|arg| arg.to_str()),
        args.next(),
        args.next(),
    ) {
        (Some("--version"), None, None) => build_identity::print_version(false),
        (Some("--version"), Some(verbose), None) if verbose == "--verbose" => {
            build_identity::print_version(true);
        }
        (Some("--help"), None, None) => println!("Usage: {USAGE}"),
        (Some("--config"), Some(path), None) => start(Config::load(PathBuf::from(path))?).await?,
        (None, None, None) if flag.is_none() => start(Config::default()).await?,
        _ => bail!("usage: {USAGE}"),
    }
    Ok(())
}

async fn start(mut config: Config) -> Result<()> {
    if config.models.is_empty() {
        match user_model().await {
            Ok((model, input, settings)) => {
                config.default_model = "default".into();
                config.models.insert(config.default_model.clone(), model);
                config.user_model = Some((input, settings));
            }
            Err(reason) => config.model_error = Some(reason),
        }
    }
    server::serve(config).await
}

#[cfg(test)]
#[path = "../../../../tests/unit/endside/acp_test.rs"]
mod tests;
