use super::{
    build_system_prompt, force_e2b_remote_roots, resolve_agent_role, resolve_allowed_tool_names,
    resolve_local_workspace, resolve_profile_agent_role, resolve_profile_allowed_tool_names,
    validate_existing_e2b_binding, ConfiguredRuntimeResolver, RuntimeCapabilityProfile,
    MCP_CHATBOT_TOOLS,
};
use crate::daemon_config::{AgentRoleConfig, DaemonConfig};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use tempfile::{tempdir, TempDir};
use xiaoo_api::chat::{AgentId, ReasoningEffort, ToolName};
use xiaoo_shared::backend::GatewayBackendConfig;
use xiaoo_shared::gateway::tool_assembly::SubagentPolicy;
use xiaoo_shared::gateway::{
    GatewayEntryContext, LlmRuntimeConfig, SessionRuntimeBuildInput, SessionRuntimeResolveError,
    SessionRuntimeResolver,
};

/// Base `SessionRuntimeBuildInput` for resolver tests; callers override the
/// fields their scenario exercises.
fn build_input(entry: GatewayEntryContext) -> SessionRuntimeBuildInput {
    SessionRuntimeBuildInput {
        session_id: "session".to_string(),
        conversation_id: "conversation".to_string(),
        sender_id: "sender".to_string(),
        channel: None,
        channel_instance_id: None,
        channel_identity_prompt: None,
        entry,
        agent_id_override: None,
        max_turns_override: None,
        subagent_role_id: None,
        llm: None,
        workspace: None,
        skills: None,
    }
}

#[tokio::test]
async fn explicit_output_must_leave_room_for_system_and_input() {
    let root = tempdir().unwrap();
    for (limit, valid) in [(8192, true), (63_488, false), (150_000, false)] {
        let model = cases::VALID
            .replace("49152", "65536")
            .replace("3072", &limit.to_string());
        let config = write_model_config(&root, &model).unwrap();
        let result = ConfiguredRuntimeResolver::from_config(&config).await;
        assert_eq!(result.is_ok(), valid);
    }
}

#[test]
fn build_system_prompt_includes_workspace_agents_before_channel_rules() {
    let temp = tempdir().unwrap();
    fs::write(temp.path().join("AGENTS.md"), "repo rules").unwrap();
    let mut request = build_input(GatewayEntryContext::channel(None));
    request.channel = Some("feishu".to_string());

    let prompt = build_system_prompt(
        "base rules",
        Some(temp.path()),
        &request,
        &BTreeMap::new(),
        false,
        &Vec::new(),
    );

    assert!(prompt.contains("base rules"));
    assert!(prompt.contains("repo rules"));
    assert!(prompt.contains("当前通道"));
    assert!(prompt.find("repo rules").unwrap() < prompt.find("## 当前通道").unwrap());
}

#[test]
fn resolve_allowed_tool_names_requires_exact_tool_names() {
    let all_tool_names = vec![
        ToolName("file_edit".to_string()),
        ToolName("file_write".to_string()),
    ];
    let agent_role = AgentRoleConfig {
        description: String::new(),
        prompt: None,
        max_turns: None,
        tools: BTreeMap::from([
            ("write".to_string(), false),
            ("file_write".to_string(), false),
        ]),
    };

    let allowed =
        resolve_allowed_tool_names(&all_tool_names, Some(&agent_role), SubagentPolicy::Root);
    let allowed: Vec<_> = allowed.into_iter().map(|tool| tool.0).collect();

    assert!(allowed.contains(&"file_edit".to_string()));
    assert!(!allowed.contains(&"file_write".to_string()));
}

#[test]
fn mcp_profiles_apply_strict_tool_boundaries() {
    let all = [
        "web_search",
        "webfetch",
        "file_read",
        "glob",
        "grep",
        "file_write",
        "bash",
        "skill",
        "spawn_subagent",
        "ask_user_question",
        "send_file",
        "plugin_custom",
    ]
    .into_iter()
    .map(|name| ToolName(name.to_string()))
    .collect::<Vec<_>>();

    let chatbot = resolve_profile_allowed_tool_names(
        &all,
        RuntimeCapabilityProfile::McpChatbot,
        None,
        SubagentPolicy::Root,
    );
    let chatbot = chatbot.into_iter().map(|name| name.0).collect::<Vec<_>>();
    assert_eq!(chatbot, MCP_CHATBOT_TOOLS.map(str::to_string));

    let agent = resolve_profile_allowed_tool_names(
        &all,
        RuntimeCapabilityProfile::McpAgent,
        None,
        SubagentPolicy::Root,
    );
    let agent = agent.into_iter().map(|name| name.0).collect::<Vec<_>>();
    assert!(agent.contains(&"file_write".to_string()));
    assert!(agent.contains(&"spawn_subagent".to_string()));
    assert!(agent.contains(&"plugin_custom".to_string()));
    assert!(!agent.contains(&"ask_user_question".to_string()));
    assert!(!agent.contains(&"send_file".to_string()));

    let restricted_role = AgentRoleConfig {
        description: String::new(),
        prompt: None,
        max_turns: None,
        tools: BTreeMap::from([("spawn_subagent".to_string(), false)]),
    };
    let restricted = resolve_profile_allowed_tool_names(
        &all,
        RuntimeCapabilityProfile::McpAgent,
        Some(&restricted_role),
        SubagentPolicy::Root,
    )
    .into_iter()
    .map(|name| name.0)
    .collect::<Vec<_>>();
    assert!(!restricted.contains(&"spawn_subagent".to_string()));
    assert!(restricted.contains(&"file_write".to_string()));
    assert!(!restricted.contains(&"ask_user_question".to_string()));
}

#[test]
fn local_runtime_uses_request_workspace() {
    let default_workspace = tempdir().expect("default workspace");
    let requested_workspace = tempdir().expect("requested workspace");
    let mut request = build_input(GatewayEntryContext {
        kind: Some(xiaoo_shared::gateway::GatewayEntryKind::Mcp),
        instance_id: Some("agent".to_string()),
        runtime_profile_id: None,
        build_tags: Vec::new(),
    });
    request.session_id = "mcp-agent-session".to_string();
    request.workspace = Some(requested_workspace.path().to_path_buf());

    let resolved = resolve_local_workspace(&request, None, default_workspace.path())
        .expect("local workspace should resolve");
    assert_eq!(
        resolved,
        requested_workspace
            .path()
            .canonicalize()
            .expect("canonical workspace")
    );
}

#[test]
fn resolve_agent_role_uses_runtime_profile_id() {
    let mut agent_roles = BTreeMap::new();
    agent_roles.insert(
        "code-reviewer".to_string(),
        AgentRoleConfig {
            description: "Reviews code".to_string(),
            prompt: Some("You are a code reviewer.".to_string()),
            max_turns: None,
            tools: BTreeMap::new(),
        },
    );
    let mut request = build_input(GatewayEntryContext {
        runtime_profile_id: Some("code-reviewer".to_string()),
        ..GatewayEntryContext::channel(None)
    });
    request.channel = Some("http".to_string());

    let resolved = resolve_agent_role(&agent_roles, &request)
        .expect("agent role should resolve")
        .expect("agent role should exist");
    assert_eq!(resolved.prompt.as_deref(), Some("You are a code reviewer."));
}

#[test]
fn mcp_agent_role_applies_only_to_the_root_lane() {
    let mut agent_roles = BTreeMap::new();
    agent_roles.insert(
        "xuanyuan".to_string(),
        AgentRoleConfig {
            description: "Operations controller".to_string(),
            prompt: Some("Run the delegated operations workflow.".to_string()),
            max_turns: Some(24),
            tools: BTreeMap::new(),
        },
    );
    let mut request = build_input(GatewayEntryContext {
        kind: Some(xiaoo_shared::gateway::GatewayEntryKind::Mcp),
        instance_id: Some("agent".to_string()),
        runtime_profile_id: Some("xuanyuan".to_string()),
        build_tags: Vec::new(),
    });
    request.session_id = "mcp-agent-session".to_string();
    request.sender_id = "mcp-user".to_string();

    let root_role = resolve_profile_agent_role(
        &agent_roles,
        &request,
        RuntimeCapabilityProfile::McpAgent,
        false,
    )
    .expect("MCP root role should resolve")
    .expect("MCP root should use the configured role");
    assert_eq!(
        root_role.prompt.as_deref(),
        Some("Run the delegated operations workflow.")
    );

    let child_role = resolve_profile_agent_role(
        &agent_roles,
        &request,
        RuntimeCapabilityProfile::McpAgent,
        true,
    )
    .expect("MCP child role resolution should succeed");
    assert!(
        child_role.is_none(),
        "subagent lanes must not inherit the root Xuanyuan prompt"
    );
}

#[test]
fn existing_e2b_binding_inherits_omissions_and_rejects_changes() {
    let workspace = PathBuf::from("/host/workspace");
    let skill_root = PathBuf::from("/host/skills");
    let binding = xiaoo_shared::gateway::RuntimeBootstrapBinding {
        source_workspace: Some(workspace.clone()),
        source_skill_roots: vec![skill_root.clone()],
        content_digest: "digest".to_string(),
        remote_workspace_root: PathBuf::from("/home/user/workspace"),
        remote_skill_roots: vec![PathBuf::from("/home/user/.xiaoo/skills/0")],
        skills: Vec::new(),
        manifest_version: xiaoo_shared::gateway::E2B_BOOTSTRAP_MANIFEST_VERSION,
    };
    let mut request = build_input(GatewayEntryContext::default());
    request.session_id = "runtime-1".to_string();

    validate_existing_e2b_binding(&request, None, None, &binding)
        .expect("omission inherits binding");

    request.workspace = Some(workspace.clone());
    request.skills = Some(vec![skill_root.clone()]);
    validate_existing_e2b_binding(
        &request,
        Some(&workspace),
        Some(&vec![skill_root]),
        &binding,
    )
    .expect("same canonical binding is accepted");

    let different = PathBuf::from("/host/different");
    assert!(matches!(
        validate_existing_e2b_binding(
            &request,
            Some(&different),
            Some(&binding.source_skill_roots),
            &binding,
        ),
        Err(SessionRuntimeResolveError::BootstrapConflict { .. })
    ));

    request.workspace = None;
    request.skills = Some(Vec::new());
    assert!(matches!(
        validate_existing_e2b_binding(&request, None, Some(&Vec::new()), &binding),
        Err(SessionRuntimeResolveError::BootstrapConflict { .. })
    ));
}

#[test]
fn e2b_api_runtime_forces_fixed_remote_roots() {
    let backend = force_e2b_remote_roots(GatewayBackendConfig::new(
        "e2b",
        serde_json::json!({
            "workspaceRoot": "/configured/workspace",
            "homeDir": "/configured/home",
            "api_key_env": "E2B_API_KEY"
        }),
    ));

    assert_eq!(backend.options["workspace_root"], "/home/user/workspace");
    assert_eq!(backend.options["home_dir"], "/home/user");
    assert!(backend.options.get("workspaceRoot").is_none());
    assert!(backend.options.get("homeDir").is_none());
    assert_eq!(backend.options["api_key_env"], "E2B_API_KEY");
}

#[tokio::test]
async fn exploration_child_has_only_read_tools_and_its_own_turn_limit() {
    let (config, _workspace_temp) = minimal_test_config().await;
    let resolver = ConfiguredRuntimeResolver::from_config(&config)
        .await
        .expect("construct resolver from minimal config");

    let subagent_agent_id = AgentId(uuid::Uuid::new_v4().to_string());

    let mut request = build_input(GatewayEntryContext::tui(None));
    request.session_id = "test-session".to_string();
    request.conversation_id = "test-session".to_string();
    request.sender_id = "test-user".to_string();
    request.agent_id_override = Some(subagent_agent_id.clone());
    request.max_turns_override = Some(5);

    let resolved = resolver
        .resolve(&request, None)
        .await
        .expect("resolve should succeed for subagent lane");

    assert_eq!(
        resolved.descriptor.agent_id, subagent_agent_id,
        "descriptor.agent_id must honor agent_id_override for subagent lanes"
    );

    let registry = resolved
        .tool_registry
        .as_ref()
        .expect("tool_registry must be Some for a subagent lane");
    let filter = registry.filter_for(&subagent_agent_id);
    let names: BTreeSet<_> = filter
        .visible_tools()
        .into_iter()
        .map(|tool| tool.name().0.as_str())
        .collect();
    assert_eq!(names, BTreeSet::from(["file_read", "glob", "grep"]));
    assert!(resolved.skill_registry.is_none());
    assert_eq!(resolved.descriptor.max_turns, Some(5));
}

#[tokio::test]
async fn configured_child_overrides_parent_tools_and_turns() {
    let (mut config, _workspace) = minimal_test_config().await;
    config.app.agent.insert(
        "parent".into(),
        AgentRoleConfig {
            max_turns: Some(45),
            tools: BTreeMap::from([("file_write".into(), false)]),
            ..Default::default()
        },
    );
    config.app.subagent.insert(
        "writer".into(),
        crate::daemon_config::SubagentRoleConfig {
            tools: BTreeMap::from([("file_write".into(), true), ("grep".into(), false)]),
            ..Default::default()
        },
    );
    let resolver = ConfiguredRuntimeResolver::from_config(&config)
        .await
        .unwrap();
    let mut request = build_input(GatewayEntryContext {
        runtime_profile_id: Some("parent".into()),
        ..GatewayEntryContext::tui(None)
    });
    request.agent_id_override = Some(AgentId("child".into()));
    request.subagent_role_id = Some("writer".into());
    request.max_turns_override = Some(7);

    let resolved = resolver.resolve(&request, None).await.unwrap();
    let tools = resolved
        .tool_registry
        .unwrap()
        .filter_for(&resolved.descriptor.agent_id);
    assert!(tools.allows_tool_name("file_write"));
    assert!(!tools.allows_tool_name("grep"));
    assert!(resolved.skill_registry.is_some());
    assert_eq!(resolved.descriptor.max_turns, Some(7));
}

#[tokio::test]
async fn resolve_selects_requested_llm_profile() {
    let temp = tempdir().expect("temp dir");
    let workspace = temp.path().join("workspace");
    let config_path = temp.path().join("config.toml");
    let workspace_str = workspace.to_string_lossy().replace('\\', "\\\\");
    std::fs::write(
        &config_path,
        format!(
            r#"
[llm]
active_profile = "primary"

[llm.request_header_env]
x-profile = "XIAOO_TEST_TOP_LEVEL_HEADER_REFERENCE_UNUSED"

[llm.profiles.primary]
provider = "local"
model = "llama3"
api_base = "http://127.0.0.1:1"
context_window = 32768

[llm.profiles.primary.request_header]
x-profile = "primary"

[llm.profiles.alternate]
provider = "local"
model = "qwen2.5-coder"
api_base = "http://127.0.0.1:1"
context_window = 32768
max_tokens = 4096
kvcache_enabled = true
reasoning_effort = "high"

[llm.profiles.alternate.request_header]
x-profile = "alternate"

[[agents.list]]
id = "main"
default = true
workspace = "{workspace_str}"
"#
        ),
    )
    .expect("write profile config");
    let config = DaemonConfig::load_from(&config_path).expect("load profile config");
    let resolver = ConfiguredRuntimeResolver::from_config(&config)
        .await
        .expect("construct resolver");
    let mut request = build_input(GatewayEntryContext::default());
    request.session_id = "profile-session".to_string();
    request.conversation_id = "profile-session".to_string();
    request.sender_id = "test-user".to_string();
    request.llm = Some(LlmRuntimeConfig {
        profile_id: Some("alternate".to_string()),
        provider: None,
        model: None,
        api_base: None,
        api_key_env: None,
        api_key: None,
        reasoning_effort: None,
    });

    let default_request = SessionRuntimeBuildInput {
        llm: None,
        ..request.clone()
    };
    let primary = resolver
        .effective_llm_config(&default_request, None)
        .unwrap();
    let alternate = resolver.effective_llm_config(&request, None).unwrap();
    assert_eq!(
        primary.request_headers.request_header.as_ref().unwrap()["x-profile"],
        "primary"
    );
    assert_eq!(
        alternate.request_headers.request_header.as_ref().unwrap()["x-profile"],
        "alternate"
    );
    assert!(primary.request_headers.request_header_env.is_none());
    assert!(alternate.request_headers.request_header_env.is_none());

    let mut override_request = request.clone();
    override_request.llm.as_mut().unwrap().provider = Some("openai".into());
    assert!(resolver
        .effective_llm_config(&override_request, None)
        .is_err());

    let resolved = resolver
        .resolve(&request, None)
        .await
        .expect("resolve selected profile");
    assert_eq!(resolved.descriptor.model, "qwen2.5-coder");
    assert_eq!(
        resolved
            .descriptor
            .llm
            .as_ref()
            .and_then(|llm| llm.profile_id.as_deref()),
        Some("alternate")
    );
    assert_eq!(resolved.descriptor.token_budget.reserved_for_output, 4096);
    assert!(resolved.descriptor.feature_flags.kvcache_enabled);
    assert_eq!(
        resolved
            .descriptor
            .llm
            .as_ref()
            .and_then(|llm| llm.reasoning_effort),
        Some(ReasoningEffort::High)
    );
}

/// Minimal `DaemonConfig` for resolver tests. Uses the `ollama`
/// provider with `api_base` pointed at an unreachable loopback port
/// so the context-window probe fails instantly (no network wait)
/// and the static fallback kicks in. The agent's `workspace` is
/// set to a tempdir so the test does not pollute `$HOME/.xiaoo`.
async fn minimal_test_config() -> (DaemonConfig, TempDir) {
    let temp = tempdir().expect("temp dir");
    let workspace = temp.path().join("workspace");
    let config_path = temp.path().join("config.toml");
    let workspace_str = workspace.to_string_lossy().replace('\\', "\\\\");
    std::fs::write(
        &config_path,
        format!(
            "[llm]\n\
                 provider = \"ollama\"\n\
                 model = \"llama3\"\n\
                 api_base = \"http://127.0.0.1:1\"\n\
                 [[agents.list]]\n\
                 id = \"main\"\n\
                 default = true\n\
                 workspace = \"{workspace_str}\"\n"
        ),
    )
    .expect("write minimal config");
    let config = DaemonConfig::load_from(&config_path).expect("load minimal config");
    (config, temp)
}

#[path = "../shared/user_llm_cases.rs"]
mod cases;

fn write_model_config(root: &TempDir, model: &str) -> anyhow::Result<DaemonConfig> {
    let path = root.path().join("config.toml");
    fs::write(
        &path,
        format!(
            "{model}\n[[agents.list]]\nid = 'main'\nworkspace = '{}'\n",
            root.path().display()
        ),
    )?;
    DaemonConfig::load_from(path)
}

#[tokio::test]
async fn daemon_uses_the_shared_user_model() {
    let root = tempdir().unwrap();
    let config = write_model_config(&root, cases::VALID).unwrap();
    let resolver = ConfiguredRuntimeResolver::from_config(&config)
        .await
        .unwrap();
    let request = build_input(GatewayEntryContext::default());
    let runtime = resolver.resolve_llm_runtime(&request, None).await.unwrap();
    assert_eq!(runtime.llm_config.api_base, None);
    assert_eq!(
        runtime.llm_config.reasoning_effort,
        Some(ReasoningEffort::High)
    );
    assert_eq!(runtime.token_budget.total_budget, 49152);
    assert_eq!(runtime.token_budget.reserved_for_output, 3072);
    assert!(runtime.feature_flags.kvcache_enabled);
    assert!(runtime.feature_flags.kvcache_debug_enabled);

    for content in cases::invalid_configs() {
        if let Ok(config) = write_model_config(&root, &content) {
            assert!(
                ConfiguredRuntimeResolver::from_config(&config)
                    .await
                    .is_err(),
                "{content}"
            );
        }
    }
}

#[tokio::test]
async fn profile_windows_are_isolated_and_invalid_budgets_return_errors() {
    let root = tempdir().unwrap();
    let mut profiles = "[llm]\nactive_profile = 'normal'\n".to_owned();
    for (id, window) in [
        ("normal", 32768),
        ("small", 8192),
        ("large", 65536),
        ("invalid", 4096),
    ] {
        profiles.push_str(&format!(
            "
[llm.profiles.{id}]
provider = 'ollama'
model = 'llama3'
context_window = {window}
max_tokens = 4096
"
        ));
    }
    let config = write_model_config(&root, &profiles).unwrap();
    let resolver = ConfiguredRuntimeResolver::from_config(&config)
        .await
        .unwrap();
    let mut request = build_input(GatewayEntryContext::default());
    for (id, window) in [
        ("small", 8192),
        ("large", 65536),
        ("invalid", 4096),
        ("normal", 32768),
    ] {
        request.llm = Some(LlmRuntimeConfig {
            profile_id: Some(id.into()),
            ..Default::default()
        });
        let result = resolver.resolve_llm_runtime(&request, None).await;
        if id == "invalid" {
            assert!(
                matches!(result, Err(SessionRuntimeResolveError::ResolveFailed {message}) if message.contains("max_tokens"))
            );
        } else {
            assert_eq!(result.unwrap().token_budget.total_budget, window);
        }
    }
    let invalid = write_model_config(
        &root,
        &profiles.replace("active_profile = 'normal'", "active_profile = 'invalid'"),
    )
    .unwrap();
    let error = ConfiguredRuntimeResolver::from_config(&invalid)
        .await
        .err()
        .unwrap();
    assert!(error.downcast_ref::<SessionRuntimeResolveError>().is_some());
}

#[tokio::test]
async fn startup_checks_the_agent_profile_budget() {
    let root = tempdir().unwrap();
    let path = root.path().join("config.toml");
    fs::write(
        &path,
        format!(
            r#"
[llm]
active_profile = "default"

[llm.profiles.default]
provider = "local"
model = "fixture"
context_window = 8192
max_tokens = 8192

[llm.profiles.assigned]
provider = "local"
model = "fixture"
context_window = 32768
max_tokens = 2048

[[agents.list]]
id = "main"
profile_id = "assigned"
workspace = "{}"
"#,
            root.path().display()
        ),
    )
    .unwrap();
    let config = DaemonConfig::load_from(path).unwrap();
    let resolver = ConfiguredRuntimeResolver::from_config(&config)
        .await
        .unwrap();
    assert_eq!(resolver.effective_context_window, 32768);
    let request = build_input(GatewayEntryContext::default());
    let runtime = resolver.resolve_llm_runtime(&request, None).await.unwrap();
    assert_eq!(runtime.token_budget.reserved_for_output, 2048);
}

#[tokio::test]
async fn daemon_uses_the_shared_large_window_budget() {
    let root = tempdir().unwrap();
    let config = write_model_config(&root, cases::LARGE_WINDOW).unwrap();
    let resolver = ConfiguredRuntimeResolver::from_config(&config)
        .await
        .unwrap();
    let request = build_input(GatewayEntryContext::default());
    let runtime = resolver.resolve_llm_runtime(&request, None).await.unwrap();
    let model = resolver.effective_llm_config(&request, None).unwrap();
    let budget = model
        .budget(runtime.token_budget.total_budget, config.config_path())
        .await
        .unwrap();
    assert_eq!(budget.max_tokens, 104_857);
    cases::assert_turn_budget(&runtime.token_budget, 1_048_576, budget.max_tokens);
    assert!(runtime.feature_flags.kvcache_enabled && runtime.feature_flags.kvcache_debug_enabled);
    let compact = resolver.compact.unwrap();
    assert_eq!(compact.auto_compact_ratio, Some(0.6));
    assert_eq!(compact.summary_llm_max_tokens, Some(8192));
}
