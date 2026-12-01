mod delegation;
mod elicitation;
mod server;
mod state;

use std::{collections::BTreeMap, ffi::OsString, path::PathBuf};

use anyhow::{bail, ensure, Result};
use serde::Deserialize;
use xiaoo_shared::gateway::controlled_mcp::ControlledMcpProfile;
use xiaoo_shared::gateway::controlled_session::{ControlledModelProfile, ControlledRole};

use crate::build_identity;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    default_model: String,
    #[serde(default)]
    delegation: delegation::DelegationConfig,
    models: BTreeMap<String, ControlledModelProfile>,
    #[serde(default)]
    roles: BTreeMap<String, ControlledRole>,
    default_role: Option<String>,
    #[serde(default)]
    mcp_servers: BTreeMap<String, ControlledMcpProfile>,
}

impl Config {
    fn load(path: PathBuf) -> Result<Self> {
        let contents = std::fs::read_to_string(path)
            .map_err(|_| anyhow::anyhow!("cannot read ACP configuration"))?;
        // TOML diagnostics include input contents; do not print them.
        let config: Self =
            toml::from_str(&contents).map_err(|_| anyhow::anyhow!("invalid ACP configuration"))?;
        ensure!(
            config.models.contains_key(&config.default_model),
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
        ensure!(
            config
                .delegation
                .question_timeout_ms
                .is_none_or(|ms| (1..=120_000).contains(&ms)),
            "question_timeout_ms must be between 1 and 120000"
        );
        Ok(config)
    }
}

pub(crate) async fn run(mut args: impl Iterator<Item = OsString>) -> Result<()> {
    match (
        args.next().as_deref().and_then(|arg| arg.to_str()),
        args.next(),
        args.next(),
    ) {
        (Some("--version"), None, None) => build_identity::print_version(false),
        (Some("--version"), Some(verbose), None) if verbose == "--verbose" => {
            build_identity::print_version(true);
        }
        (Some("--help"), None, None) => {
            println!("Usage: xiaoo acp --config FILE | --version [--verbose]");
        }
        (Some("--config"), Some(path), None) => {
            server::serve(Config::load(PathBuf::from(path))?).await?;
        }
        _ => bail!("usage: xiaoo acp --config FILE | --version [--verbose]"),
    }
    Ok(())
}
