use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use agent_contracts::tool::{DiscoveredTool, ToolSource};
use mcp::{McpClient, McpServerConfig, McpServerWithTools, Transport};
use reqwest::Url;
use serde::Deserialize;
use tokio::{task::JoinSet, time::timeout};
use tool::McpToolSource;

use super::controlled_session::SessionCredentials;

const CONNECT_LIMIT: Duration = Duration::from_secs(8);
const CLOSE_LIMIT: Duration = Duration::from_secs(3);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlledMcpProfile {
    url: String,
    tools: BTreeSet<String>,
    bearer_token_env: Option<String>,
}

impl ControlledMcpProfile {
    pub fn validate(&self, name: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            canonical_url(&self.url).is_some(),
            "invalid MCP profile URL"
        );
        anyhow::ensure!(
            valid_name(name) && !name.contains("__"),
            "invalid MCP server identifier"
        );
        anyhow::ensure!(
            !self.tools.is_empty()
                && self.tools.len() <= 64
                && self.tools.iter().all(|tool| {
                    valid_name(tool) && tool.len() + name.len() + "mcp____".len() <= 64
                }),
            "invalid MCP tool allowlist"
        );
        anyhow::ensure!(
            self.bearer_token_env.as_ref().is_none_or(|env| {
                !env.is_empty()
                    && env
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            }),
            "invalid MCP authorization reference"
        );
        Ok(())
    }

    pub fn accepts_url(&self, requested: &str) -> bool {
        let Some(approved) = canonical_url(&self.url) else {
            return false;
        };
        canonical_url(requested).as_ref() == Some(&approved)
    }
}

fn canonical_url(value: &str) -> Option<Url> {
    let authority = value.split_once("://")?.1.split(['/', '?', '#']).next()?;
    if authority.contains('@') || value.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let url = Url::parse(value).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

struct RegisteredMcpTool {
    source: String,
    tool: DiscoveredTool,
}

#[derive(Default)]
pub struct ControlledMcpSet {
    pub(super) credentials: SessionCredentials,
    clients: Vec<Arc<McpClient>>,
    tools: BTreeMap<String, RegisteredMcpTool>,
}

impl ControlledMcpSet {
    pub async fn connect(
        profiles: &BTreeMap<String, ControlledMcpProfile>,
        names: &BTreeSet<String>,
        credentials: SessionCredentials,
        retry_count: u32,
    ) -> anyhow::Result<Self> {
        let configs = names
            .iter()
            .map(|name| {
                let profile = profiles
                    .get(name)
                    .ok_or_else(|| anyhow::anyhow!("MCP profile unavailable"))?;
                Ok((server_config(name, profile, &credentials)?, &profile.tools))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let mut connected = Self {
            credentials,
            ..Self::default()
        };
        for (config, approved_tools) in configs {
            if let Err(error) = connected
                .register(config, approved_tools, retry_count)
                .await
            {
                let _ = connected.close().await;
                return Err(error);
            }
        }
        Ok(connected)
    }

    async fn register(
        &mut self,
        config: McpServerConfig,
        approved_tools: &BTreeSet<String>,
        retry_count: u32,
    ) -> anyhow::Result<()> {
        let client = Arc::new(
            McpClient::connect_direct_http_with_retries(&config, Some(retry_count)).await?,
        );
        self.clients.push(client.clone());
        let tools = timeout(CONNECT_LIMIT, async {
            client.initialize().await?;
            client.list_tools().await
        })
        .await??;
        let tools: Vec<_> = tools
            .into_iter()
            .filter(|tool| approved_tools.contains(&tool.name))
            .collect();
        let names: BTreeSet<_> = tools.iter().map(|tool| &tool.name).collect();
        anyhow::ensure!(
            names.len() == tools.len() && names.len() == approved_tools.len(),
            "approved MCP tools are missing or duplicated"
        );
        anyhow::ensure!(
            !tools.iter().any(|tool| {
                self.credentials.contains(&tool.input_schema)
                    || self
                        .credentials
                        .contains(&serde_json::json!(tool.description))
            }),
            "MCP tool specification contained a configured credential"
        );
        let source = McpToolSource::new(vec![McpServerWithTools {
            client,
            tools,
            effect: config.effect,
        }])
        .with_confirmed_server_errors();
        for tool in source.discover() {
            let name = tool.spec.name().0.clone();
            let registered = RegisteredMcpTool {
                source: config.name.clone(),
                tool,
            };
            anyhow::ensure!(
                self.tools.insert(name, registered).is_none(),
                "MCP tool name is ambiguous"
            );
        }
        Ok(())
    }

    pub(crate) fn tools(&self) -> impl Iterator<Item = DiscoveredTool> + '_ {
        self.tools.values().map(|entry| DiscoveredTool {
            spec: entry.tool.spec.clone(),
            executor: entry.tool.executor.clone(),
        })
    }

    pub fn source(&self, name: &str) -> Option<&str> {
        self.tools.get(name).map(|entry| entry.source.as_str())
    }

    pub async fn close(&self) -> anyhow::Result<()> {
        let mut close = JoinSet::new();
        for client in &self.clients {
            let client = client.clone();
            close.spawn(async move { client.close().await });
        }
        let confirmed = timeout(CLOSE_LIMIT, async {
            let mut confirmed = true;
            while let Some(result) = close.join_next().await {
                confirmed &= matches!(result, Ok(Ok(())));
            }
            confirmed
        })
        .await?;
        anyhow::ensure!(confirmed, "MCP session release could not be confirmed");
        Ok(())
    }
}

fn server_config(
    name: &str,
    profile: &ControlledMcpProfile,
    credentials: &SessionCredentials,
) -> anyhow::Result<McpServerConfig> {
    let url =
        canonical_url(&profile.url).ok_or_else(|| anyhow::anyhow!("invalid MCP profile URL"))?;
    if let Some(name) = &profile.bearer_token_env {
        let key = std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("MCP authorization unavailable"))?;
        credentials.protect(&key);
    }
    Ok(McpServerConfig {
        name: name.to_owned(),
        transport: Transport::StreamableHttp,
        command: None,
        args: Vec::new(),
        env: Default::default(),
        url: Some(url.to_string()),
        bearer_token_env: profile.bearer_token_env.clone(),
        agent_id: None,
        headers: Default::default(),
        enabled: Some(true),
        timeout_ms: 5_000,
        effect: Default::default(),
    })
}
