use super::state::{History, HistoryEvent};
use super::Config;

fn load_config(settings: &str) -> anyhow::Result<Config> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("agent.toml");
    let base = r#"default_model = "test"
models.test.provider = "openai"
models.test.model = "test-model"
models.test.api_key_env = "ACP_TEST_KEY"
"#;
    std::fs::write(&path, format!("{base}{settings}"))?;
    Config::load(path)
}

#[test]
fn launcher_model_still_rejects_unsupported_reasoning() {
    let error = load_config(
        "models.test.default_reasoning = 'off'\nmodels.test.reasoning_efforts = ['off']",
    )
    .err()
    .expect("unsupported launcher model reasoning option");
    assert_eq!(error.to_string(), "invalid model reasoning options");
}

#[test]
fn zero_workload_limits_are_rejected() {
    for field in [
        "models.test.max_tokens",
        "limits.summary_llm_max_tokens",
        "limits.llm_attempt_timeout_ms",
        "limits.llm_total_timeout_ms",
        "limits.history_max_events",
        "limits.history_max_bytes",
        "delegation.question_timeout_ms",
        "delegation.permission_timeout_ms",
        "delegation.bash_timeout_ms",
        "delegation.operation_timeout_ms",
        "delegation.grep_timeout_ms",
    ] {
        let error = load_config(&format!("{field} = 0")).err().expect(field);
        let name = field.rsplit('.').next().unwrap();
        assert!(
            error
                .to_string()
                .contains(&format!("{name} must be positive")),
            "{field}: {error}"
        );
    }
    assert_eq!(
        load_config("limits.retry_count = 0")
            .unwrap()
            .limits
            .retry_count,
        0
    );
}

#[test]
fn configured_history_limits_apply_to_append_and_import() {
    let event = HistoryEvent::User { text: "hi".into() };
    let bytes = serde_json::to_vec(&event).unwrap().len() + 1;
    for (field, limit, excess) in [
        (
            "history_max_events",
            2,
            vec![event.clone(), event.clone(), event.clone()],
        ),
        (
            "history_max_bytes",
            2 * bytes,
            vec![event.clone(), HistoryEvent::User { text: "hi!".into() }],
        ),
    ] {
        let limits = load_config(&format!("limits.{field} = {limit}"))
            .unwrap()
            .limits;
        History::import(vec![event.clone(), event.clone()], limits).unwrap();
        let mut history = History::new(limits);
        let (last, prefix) = excess.split_last().unwrap();
        for item in prefix {
            history.push(item.clone()).unwrap();
        }
        let error = history.push(last.clone()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "session history limit reached",
            "{field}"
        );
        let error = History::import(excess, limits).err().expect(field);
        assert_eq!(
            error.to_string(),
            "session history limit reached",
            "{field}"
        );
    }
}
