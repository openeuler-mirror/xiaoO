use super::{
    install_builtin_agent_roles, AgentConfig, AgentRoleConfig, AgentsConfig, CompactSection,
    CronSection, ExtraServerConfig, LspConfig,
};
use crate::config_defaults;
use std::collections::BTreeMap;
use xiaoo_api::llm::CompactOverrides;

fn agent(id: &str, default: bool) -> AgentConfig {
    AgentConfig {
        id: id.to_string(),
        default,
        ..AgentConfig::default()
    }
}

#[test]
fn compact_section_reports_empty_and_maps_overrides() {
    assert!(CompactSection::default().is_empty());

    let section = CompactSection {
        summary_max_tokens: Some(128),
        summary_llm_attempt_timeout_secs: Some(300),
        ..CompactSection::default()
    };
    assert!(!section.is_empty());
    let overrides = CompactOverrides::from(&section);
    assert_eq!(overrides.summary_max_tokens, Some(128));
    assert_eq!(overrides.summary_llm_attempt_timeout_secs, Some(300));
}

#[test]
fn agents_resolve_default_chain() {
    let mut config = AgentsConfig {
        default_agent_id: None,
        list: vec![agent("main", false), agent("review", true)],
    };
    assert_eq!(config.resolve_default_agent_id(), "review");

    config.default_agent_id = Some("main".to_string());
    assert_eq!(config.resolve_default_agent_id(), "main");

    config.default_agent_id = Some("  review  ".to_string());
    assert_eq!(config.resolve_default_agent_id(), "review");

    config.default_agent_id = Some("   ".to_string());
    assert_eq!(config.resolve_default_agent_id(), "review");

    let empty = AgentsConfig::default();
    assert_eq!(empty.resolve_default_agent_id(), "main");
}

#[test]
fn agents_validate_accepts_valid_structure() {
    let config = AgentsConfig {
        default_agent_id: Some("main".to_string()),
        list: vec![agent("main", true), agent("review", false)],
    };
    assert!(config.validate().is_ok());
}

#[test]
fn agents_validate_rejects_invalid_ids_duplicates_and_bad_defaults() {
    let invalid_id = AgentsConfig {
        default_agent_id: None,
        list: vec![agent("bad id", false)],
    };
    assert!(invalid_id
        .validate()
        .unwrap_err()
        .to_string()
        .contains("must use letters"));

    let duplicate = AgentsConfig {
        default_agent_id: None,
        list: vec![agent("main", false), agent("main", false)],
    };
    assert!(duplicate
        .validate()
        .unwrap_err()
        .to_string()
        .contains("duplicate agent id"));

    let missing_default = AgentsConfig {
        default_agent_id: Some("missing".to_string()),
        list: vec![agent("main", false)],
    };
    assert!(missing_default
        .validate()
        .unwrap_err()
        .to_string()
        .contains("does not exist"));

    let two_defaults = AgentsConfig {
        default_agent_id: None,
        list: vec![agent("main", true), agent("review", true)],
    };
    assert!(two_defaults
        .validate()
        .unwrap_err()
        .to_string()
        .contains("only one"));
}

#[test]
fn agents_serialization_does_not_materialize_unset_default_agent_id() {
    let config = AgentsConfig {
        default_agent_id: None,
        list: vec![agent("main", false)],
    };
    let value = toml::Value::try_from(&config).expect("serialize agents");
    assert!(value.get("default_agent_id").is_none());
    assert!(value
        .get("list")
        .and_then(|list| list.as_array())
        .and_then(|list| list.first())
        .and_then(|entry| entry.get("default"))
        .is_none());
}

#[test]
fn optional_sections_do_not_materialize_unset_fields() {
    let compact = CompactSection {
        summary_max_tokens: Some(128),
        ..CompactSection::default()
    };
    let compact = toml::Value::try_from(&compact).expect("serialize compact");
    assert_eq!(
        compact
            .get("summary_max_tokens")
            .and_then(|v| v.as_integer()),
        Some(128)
    );
    assert!(compact.get("auto_compact_ratio").is_none());
    assert!(compact.get("summary_llm_attempt_timeout_secs").is_none());

    let role = AgentRoleConfig {
        description: "role".to_string(),
        ..AgentRoleConfig::default()
    };
    let role = toml::Value::try_from(&role).expect("serialize agent role");
    assert_eq!(
        role.get("description").and_then(|v| v.as_str()),
        Some("role")
    );
    assert!(role.get("prompt").is_none());
    assert!(role.get("max_turns").is_none());

    let subagent = super::SubagentRoleConfig {
        description: "subagent".to_string(),
        ..super::SubagentRoleConfig::default()
    };
    let subagent = toml::Value::try_from(&subagent).expect("serialize subagent role");
    assert_eq!(
        subagent.get("description").and_then(|v| v.as_str()),
        Some("subagent")
    );
    assert!(subagent.get("prompt").is_none());
    assert!(subagent.get("max_turns").is_none());
}

#[test]
fn builtin_agent_role_cannot_be_overridden() {
    let mut roles = BTreeMap::new();
    install_builtin_agent_roles(&mut roles).expect("install builtin");
    assert!(roles.contains_key("plan"));

    let mut overridden = BTreeMap::from([(
        "plan".to_string(),
        AgentRoleConfig {
            description: "custom".to_string(),
            ..AgentRoleConfig::default()
        },
    )]);
    assert!(install_builtin_agent_roles(&mut overridden).is_err());
}

#[test]
fn lsp_section_parses_extra_servers() {
    let config: LspConfig = toml::from_str(
        r#"
enabled = true
disabled_servers = ["pyright"]

[[extra_servers]]
id = "custom"
extensions = ["foo"]
command = "foo-ls"
root_markers = [".foo"]
language_id = "foo"
"#,
    )
    .expect("parse lsp");
    assert!(config.enabled);
    assert_eq!(config.disabled_servers, vec!["pyright"]);
    let extra: &ExtraServerConfig = &config.extra_servers[0];
    assert_eq!(extra.id, "custom");
    assert!(extra.args.is_empty());
}

#[test]
fn cron_section_defaults_match_shared_defaults() {
    let section: CronSection = toml::from_str("").expect("parse empty cron section");
    assert_eq!(
        section.max_concurrent_jobs,
        config_defaults::DEFAULT_CRON_MAX_CONCURRENT_JOBS
    );
    assert_eq!(
        section.default_timeout_secs,
        config_defaults::DEFAULT_CRON_TIMEOUT_SECS
    );
    assert!(section.jobs_dir.is_none());
    assert!(section
        .resolve_jobs_dir()
        .expect("resolve cron jobs dir")
        .ends_with("cron"));
}

#[test]
fn cron_section_explicit_jobs_dir_wins_over_default() {
    let section: CronSection =
        toml::from_str(r#"jobs_dir = "/srv/xiaoo/cron""#).expect("parse cron section");
    assert_eq!(
        section.resolve_jobs_dir().expect("resolve cron jobs dir"),
        "/srv/xiaoo/cron"
    );
}
