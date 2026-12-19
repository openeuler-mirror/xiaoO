use super::*;
use agent_types::context::TokenBudgetConfig;

#[tokio::test]
async fn only_a_configured_role_can_expand_exploration_permissions() {
    let workspace = tempfile::tempdir().unwrap();
    let config = HostedSessionRuntimeConfig {
        descriptor: SessionRuntimeDescriptor {
            agent_id: AgentId("main".into()),
            model: "llama3".into(),
            llm: None,
            system_prompt: String::new(),
            feature_flags: Default::default(),
            token_budget: TokenBudgetConfig {
                total_budget: 4096,
                reserved_for_output: 1024,
                reserved_for_system: 256,
                hard_limit_ratio: 0.9,
            },
            workspace_root: workspace.path().into(),
            max_turns: Some(40),
            subagent_roles: BTreeMap::new(),
        },
        provider: "ollama".into(),
        model: "llama3".into(),
        api_key: None,
        api_key_env: None,
        api_base: Some("http://127.0.0.1:1".into()),
        request_headers: Default::default(),
        visible_tool_names: Some(vec!["file_read".into(), "grep".into(), "file_write".into()]),
        compression_pipeline: None,
        compact: None,
        llm_provider: None,
        trace: serde_json::json!({}),
        hooker: Default::default(),
        lsp_registry: None,
        operation_backend: None,
        skills_config: Default::default(),
        subagent_roles: BTreeMap::from([(
            "writer".into(),
            SubagentRoleConfigEntry {
                description: "Writer".into(),
                prompt: None,
                max_turns: None,
                tools: BTreeMap::from([("grep".into(), false), ("glob".into(), true)]),
            },
        )]),
        mcp_servers: Vec::new(),
        memory_automation: Default::default(),
    };
    let resolver = HostedSessionRuntimeResolver::new(config, Default::default());
    let mut request = SessionRuntimeBuildInput {
        session_id: "session".into(),
        conversation_id: "conversation".into(),
        sender_id: "sender".into(),
        channel: None,
        channel_instance_id: None,
        channel_identity_prompt: None,
        entry: crate::gateway::GatewayEntryContext::tui(None),
        agent_id_override: Some(AgentId("child".into())),
        max_turns_override: Some(6),
        subagent_role_id: None,
        llm: None,
        workspace: None,
        skills: None,
    };

    for role in [None, Some(" "), Some("missing"), Some("writer")] {
        request.subagent_role_id = role.map(String::from);
        let runtime = resolver.resolve(&request, None).await.unwrap();
        let tools = runtime
            .tool_registry
            .unwrap()
            .filter_for(&runtime.descriptor.agent_id);
        let visible: BTreeSet<_> = tools
            .visible_tools()
            .into_iter()
            .map(|tool| tool.name().0.as_str())
            .collect();
        let expected = if role == Some("writer") {
            BTreeSet::from(["file_read", "file_write", "glob"])
        } else {
            BTreeSet::from(["file_read", "grep"])
        };
        assert_eq!(visible, expected, "role {role:?}");
        assert_eq!(runtime.skill_registry.is_some(), role == Some("writer"));
        assert_eq!(runtime.descriptor.max_turns, Some(6));
    }
}
