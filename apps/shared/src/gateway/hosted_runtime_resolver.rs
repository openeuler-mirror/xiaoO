use crate::backend::GatewayBackendConfig;
use crate::gateway::prompt_utils::{compose_subagent_delegation_rules, generate_skills_dirs_table};
use crate::gateway::{
    compose_repo_map, compose_workspace_system_prompt, MemoryAutomationConfig, ResolvedBtwRuntime,
    ResolvedSessionRuntime, SessionRecord, SessionRuntimeBindings, SessionRuntimeBuildInput,
    SessionRuntimeDescriptor, SessionRuntimeResolveError, SessionRuntimeResolver,
};
use agent_contracts::{CompressionPipeline, SkillRegistry, ToolRegistry, ToolRegistryBuilder};
use agent_types::common::ids::{AgentId, ToolName};
use agent_types::hook::HookerRegistryConfig;
use agent_types::tool::{ToolRegistryConfig, ToolVisibilityConfig};
use async_trait::async_trait;
use llm_client::{create_llm_provider, LlmProviderConfig, LlmProviderWrapper};
use lsp::LspServiceRegistry;
use serde_json::Value;
use skill::{FileSkillRegistry, SkillsConfig};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::sync::{Arc, RwLock};
use subagent::SubagentControl;
use tool::{
    load_tool_sources_with_services, SubagentRoleConfig, ToolRegistryBuilderImpl,
    ToolRuntimeServices,
};

#[derive(Clone)]
pub struct SubagentRoleConfigEntry {
    pub description: String,
    pub prompt: Option<String>,
    pub max_turns: Option<u32>,
    pub tools: BTreeMap<String, bool>,
}

/// Slim system prompt for spawned exploration subagents, instead of the parent's
/// full composed prompt (identity, output-economy rules, delegation guidance the
/// child cannot act on, skills catalog), which would be re-sent every child turn.
const SUBAGENT_SYSTEM_PROMPT: &str =
    include_str!("../../../endside/src/prompts/subagent_system_prompt.txt");

/// Tools a read-only exploration subagent receives: the minimal search/read set.
/// Allowlist, not blocklist — every other tool (mutation, side effects, user
/// interaction, further delegation, web access) is dead weight in the child's
/// per-turn tool-spec overhead, or a way to waste its final turn and lose its reply.
fn is_subagent_allowed_tool(name: &str) -> bool {
    matches!(name, "file_read" | "glob" | "grep")
}

#[derive(Clone)]
pub struct HostedSessionRuntimeConfig {
    pub descriptor: SessionRuntimeDescriptor,
    pub provider: String,
    pub model: String,
    pub api_key: Option<String>,
    pub api_key_env: Option<String>,
    pub api_base: Option<String>,
    pub request_headers: llm_client::RequestHeadersConfig,
    pub visible_tool_names: Option<Vec<String>>,
    pub compression_pipeline: Option<Arc<dyn CompressionPipeline>>,
    /// `[compact]` overrides used when `compression_pipeline` is `None`.
    pub compact: Option<compact::CompactOverrides>,
    pub llm_provider: Option<Arc<LlmProviderWrapper>>,
    pub trace: Value,
    pub hooker: HookerRegistryConfig,
    pub lsp_registry: Option<Arc<LspServiceRegistry>>,
    pub operation_backend: Option<GatewayBackendConfig>,
    pub skills_config: SkillsConfig,
    pub subagent_roles: BTreeMap<String, SubagentRoleConfigEntry>,
    pub mcp_servers: Vec<mcp::McpServerConfig>,
    pub memory_automation: MemoryAutomationConfig,
}

pub struct HostedSessionRuntimeResolver {
    config: HostedSessionRuntimeConfig,
    bindings: SessionRuntimeBindings,
    tool_runtime_services: Arc<RwLock<ToolRuntimeServices>>,
    mcp_init: tokio::sync::Mutex<()>,
}

impl HostedSessionRuntimeResolver {
    pub fn new(config: HostedSessionRuntimeConfig, bindings: SessionRuntimeBindings) -> Self {
        let disable_plugin_tools = config
            .operation_backend
            .as_ref()
            .map(|backend| backend.kind == "e2b")
            .unwrap_or(false);
        let subagent_roles = config
            .subagent_roles
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    SubagentRoleConfig {
                        description: v.description.clone(),
                        prompt: v.prompt.clone(),
                        max_turns: v.max_turns,
                        tools: v.tools.clone(),
                    },
                )
            })
            .collect();
        let initial_services = ToolRuntimeServices {
            disable_plugin_tools,
            lsp_registry: config.lsp_registry.clone(),
            workspace_root: Some(config.descriptor.workspace_root.clone()),
            subagent_roles,
            ..ToolRuntimeServices::default()
        };
        Self {
            config,
            bindings,
            tool_runtime_services: Arc::new(RwLock::new(initial_services)),
            mcp_init: tokio::sync::Mutex::new(()),
        }
    }

    fn resolve_api_key(&self) -> Result<Option<String>, SessionRuntimeResolveError> {
        if let Some(api_key) = &self.config.api_key {
            return Ok(Some(api_key.clone()));
        }

        let Some(env_name) = self.config.api_key_env.as_deref() else {
            return Ok(None);
        };

        match env::var(env_name) {
            Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
            Ok(_) | Err(env::VarError::NotPresent) => {
                Err(SessionRuntimeResolveError::ResolveFailed {
                    message: format!("missing required API key environment variable: {env_name}"),
                })
            }
            Err(env::VarError::NotUnicode(_)) => Err(SessionRuntimeResolveError::ResolveFailed {
                message: format!("API key environment variable is not valid unicode: {env_name}"),
            }),
        }
    }

    fn build_tool_registry(
        &self,
        agent_id: &AgentId,
        apply_readonly_profile: bool,
        subagent_role_tools: Option<(&str, &BTreeMap<String, bool>)>,
        services: ToolRuntimeServices,
    ) -> Result<Option<Arc<dyn ToolRegistry>>, SessionRuntimeResolveError> {
        let tool_sources = load_tool_sources_with_services(services.clone());
        let available_names: BTreeSet<String> = tool_sources
            .iter()
            .flat_map(|source| source.discover())
            .map(|tool| tool.spec.name().0.clone())
            .collect();

        // Base set: the config-level visible list when present (the main
        // agent's mask), otherwise everything discovered. Default
        // exploration subagents get the read-only search/read allowlist;
        // the main agent and custom-role subagents keep the full toolset.
        let mut visible_names: BTreeSet<String> = self
            .config
            .visible_tool_names
            .as_ref()
            .map(|configured| configured.iter().cloned().collect())
            .unwrap_or_else(|| available_names.clone());
        if apply_readonly_profile {
            visible_names.retain(|name| is_subagent_allowed_tool(name));
        }
        // A custom-role subagent's `[subagent.<role>.tools]` mask edits the
        // base set: `false` removes, `true` re-inserts bounded by the
        // discovered set (the registry builder rejects unknown names).
        super::tool_assembly::apply_subagent_role_tools(
            &mut visible_names,
            &available_names,
            subagent_role_tools,
        );
        if visible_names.is_empty() {
            return Ok(None);
        }

        let allowed: Vec<ToolName> = visible_names.into_iter().map(ToolName).collect();

        let mut per_agent_allowed_tools = HashMap::new();
        per_agent_allowed_tools.insert(agent_id.clone(), allowed);

        let registry = ToolRegistryBuilderImpl::new()
            .with_sources(tool_sources)
            .with_config(ToolRegistryConfig {
                visibility: ToolVisibilityConfig {
                    per_agent_allowed_tools,
                },
            })
            .build()
            .map_err(|error| SessionRuntimeResolveError::ResolveFailed {
                message: format!("failed to build tool registry: {error}"),
            })?;

        Ok(Some(Arc::from(registry)))
    }

    fn build_skill_registry(skills_config: &SkillsConfig) -> Arc<dyn SkillRegistry> {
        Arc::new(FileSkillRegistry::new(skills_config))
    }

    /// Build only the provider wrapper for `agent_id`.
    ///
    /// Shared by the full `resolve` path and the lightweight `/btw`
    /// resolution so both wrap the same admission-gated provider with the
    /// same agent id (hooks stay disabled because no runtime view is bound,
    /// exactly as on the main turn's wrapper construction).
    fn build_llm_provider(
        &self,
        agent_id: &AgentId,
    ) -> Result<Arc<LlmProviderWrapper>, SessionRuntimeResolveError> {
        match self.config.llm_provider.clone() {
            Some(provider) => Ok(Arc::new(provider.for_agent(agent_id.0.clone()))),
            None => {
                let api_key = self.resolve_api_key()?;
                let llm_config = LlmProviderConfig {
                    provider: self.config.provider.clone(),
                    api_key,
                    api_base: self.config.api_base.clone(),
                    model: self.config.model.clone(),
                    request_headers: self.config.request_headers.clone(),
                };
                Ok(Arc::new(
                    create_llm_provider(&llm_config, Some(agent_id.0.clone()), None).map_err(
                        |error| SessionRuntimeResolveError::ResolveFailed {
                            message: format!("failed to create llm provider: {error}"),
                        },
                    )?,
                ))
            }
        }
    }

    /// A caller-supplied pipeline wins; otherwise build a `ContextManager`
    /// from the caller's `[compact]` overrides. Invalid overrides fail the
    /// resolve.
    fn build_compression_pipeline(
        &self,
        llm_provider: &Arc<LlmProviderWrapper>,
    ) -> Result<Arc<dyn CompressionPipeline>, SessionRuntimeResolveError> {
        if let Some(pipeline) = self.config.compression_pipeline.clone() {
            return Ok(pipeline);
        }
        compact::build_context_manager(self.config.compact.as_ref(), Arc::clone(llm_provider))
            .map_err(|error| SessionRuntimeResolveError::ResolveFailed {
                message: format!("invalid [compact] section: {error}"),
            })
    }
}

#[async_trait]
impl SessionRuntimeResolver for HostedSessionRuntimeResolver {
    fn bind_subagent_control(&self, control: Arc<dyn SubagentControl>) {
        self.tool_runtime_services
            .write()
            .expect("tool runtime services lock should not be poisoned")
            .subagent_control = Some(control);
    }

    fn skills_listing_limit(&self) -> usize {
        self.config.skills_config.max_listing_description_chars
    }

    async fn resolve(
        &self,
        request: &SessionRuntimeBuildInput,
        _existing: Option<&SessionRecord>,
    ) -> Result<ResolvedSessionRuntime, SessionRuntimeResolveError> {
        let agent_id = request
            .agent_id_override
            .clone()
            .unwrap_or_else(|| self.config.descriptor.agent_id.clone());
        let llm_provider = self.build_llm_provider(&agent_id)?;
        let mut services = self
            .tool_runtime_services
            .read()
            .expect("tool runtime services lock should not be poisoned")
            .clone();
        services.workspace_root = Some(self.config.descriptor.workspace_root.clone());

        // Lazily initialise MCP servers (connect + initialize + list_tools)
        // once, then cache the result in the shared services so subsequent
        // resolves reuse the live connections. `None` = not yet initialised;
        // `Some(vec)` = init completed (even if the vec is empty, e.g. all
        // servers were unreachable). Using `None` as the sentinel prevents
        // re-running the expensive init on every resolve() when no servers
        // are reachable.
        if services.mcp_servers.is_none() && !self.config.mcp_servers.is_empty() {
            let _init_guard = self.mcp_init.lock().await;
            let shared = self
                .tool_runtime_services
                .read()
                .expect("tool runtime services lock should not be poisoned")
                .mcp_servers
                .clone();
            if shared.is_none() {
                let mcp_servers = mcp::init_mcp_tools(&self.config.mcp_servers).await;
                services.mcp_servers = Some(mcp_servers.clone());
                let mut write_guard = self
                    .tool_runtime_services
                    .write()
                    .expect("tool runtime services lock should not be poisoned");
                write_guard.mcp_servers = Some(mcp_servers);
            } else {
                services.mcp_servers = shared;
            }
        }
        let mut descriptor = self.config.descriptor.clone();
        descriptor.agent_id = agent_id.clone();

        let is_subagent = agent_id != self.config.descriptor.agent_id;
        let is_default_subagent = is_subagent && request.subagent_role_id.is_none();
        let subagent_role_tools = super::tool_assembly::resolve_subagent_role_tools(
            is_subagent,
            request.subagent_role_id.as_deref(),
            &self.config.subagent_roles,
            |role| &role.tools,
        );

        if is_default_subagent {
            // The child gets the slim exploration prompt, not the parent's full
            // composed one (re-billed every child turn). Its task arrives via the
            // spawn_subagent template as the first user message, so the system
            // slot only needs the exploration contract.
            descriptor.system_prompt = SUBAGENT_SYSTEM_PROMPT.trim().to_string();
        } else {
            descriptor.system_prompt = compose_workspace_system_prompt(
                &descriptor.system_prompt,
                &descriptor.workspace_root,
            );
            descriptor.system_prompt = descriptor.system_prompt.replace(
                "{{skills_dirs_table}}",
                &generate_skills_dirs_table(&self.config.skills_config.skills_dirs),
            );
            if !is_subagent {
                if let Some(repo_map) = compose_repo_map(&descriptor.workspace_root) {
                    descriptor.system_prompt.push_str("\n\n");
                    descriptor.system_prompt.push_str(&repo_map);
                }
            }
        }

        if request.max_turns_override.is_some() {
            descriptor.max_turns = request.max_turns_override;
        }

        if !is_subagent {
            if let Some(rules) = compose_subagent_delegation_rules(&descriptor.subagent_roles) {
                // Insert Subagent Delegation after identity introduction
                // Find the first double newline after the identity line
                if let Some(pos) = descriptor.system_prompt.find("\n\n") {
                    descriptor.system_prompt.insert_str(pos, &rules);
                } else {
                    descriptor.system_prompt.push_str(&rules);
                }
            }
        }

        let compression_pipeline = self.build_compression_pipeline(&llm_provider)?;

        Ok(ResolvedSessionRuntime {
            descriptor,
            entry_kind: request.entry.kind.clone(),
            llm_provider,
            tool_registry: self.build_tool_registry(
                &agent_id,
                is_default_subagent,
                subagent_role_tools,
                services,
            )?,
            // The default exploration child doesn't get the skills catalog: more
            // per-turn prompt surface, and the `skill` tool is outside its allowlist
            // anyway. Custom-role subagents keep skills, like the main agent.
            skill_registry: if is_default_subagent {
                None
            } else {
                Some(Self::build_skill_registry(&self.config.skills_config))
            },
            bindings: self.bindings.clone(),
            trace: self.config.trace.clone(),
            compression_pipeline: Some(compression_pipeline),
            hooker: self.config.hooker.clone(),
            operation_backend: self.config.operation_backend.clone(),
            backend_workspace_root: self.config.descriptor.workspace_root.clone(),
            e2b_bootstrap: None,
            bootstrap_binding: None,
            e2b_finalized: false,
        })
    }

    /// `/btw` only needs the provider and the skill catalog. Avoid the tool
    /// registry, MCP initialisation and compression-pipeline assembly.
    async fn resolve_btw_runtime(
        &self,
        request: &SessionRuntimeBuildInput,
        _existing: Option<&SessionRecord>,
    ) -> Result<ResolvedBtwRuntime, SessionRuntimeResolveError> {
        let agent_id = request
            .agent_id_override
            .clone()
            .unwrap_or_else(|| self.config.descriptor.agent_id.clone());
        Ok(ResolvedBtwRuntime {
            llm_provider: self.build_llm_provider(&agent_id)?,
            skill_registry: Some(Self::build_skill_registry(&self.config.skills_config)),
        })
    }
}
