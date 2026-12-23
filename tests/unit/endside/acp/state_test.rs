use super::*;

#[test]
fn export_rejects_an_unfinished_tool_call() {
    let mut history = History::new(ControlledLimits::default());
    history
        .push(HistoryEvent::ToolCall {
            id: "call-1".into(),
            title: "Read".into(),
            kind: ToolKind::Read,
        })
        .unwrap();

    assert!(matches!(
        Conversation::encode(
            "default",
            PortableContext::default(),
            &history,
            &Default::default()
        ),
        Err(EncodeError::IncompleteHistory)
    ));
}

#[test]
fn default_history_evicts_an_oversized_open_tool_group() {
    let limits = ControlledLimits::default();
    let mut history = History::new(limits);
    let id = "call-1".to_owned();
    history
        .push(HistoryEvent::ToolCall {
            id: id.clone(),
            title: "Read".into(),
            kind: ToolKind::Read,
        })
        .unwrap();
    history
        .push(HistoryEvent::Assistant {
            text: "x".repeat(STATE_BYTES),
        })
        .unwrap();
    assert!(history.events.is_empty());
    assert!(history.ensure_complete().is_err());
    history
        .push(HistoryEvent::ToolStatus {
            id,
            status: ToolStatus::Completed,
        })
        .unwrap();
    history
        .push(HistoryEvent::Assistant {
            text: "recent".into(),
        })
        .unwrap();

    let exported = Conversation::encode(
        "default",
        PortableContext::default(),
        &history,
        &Default::default(),
    )
    .unwrap();
    let decoded = Conversation::decode(&exported).unwrap();
    let imported = History::import(decoded.history, limits).unwrap();
    assert_eq!(
        imported.as_json().unwrap(),
        serde_json::json!([{"type": "assistant", "text": "recent"}])
    );
}

#[tokio::test]
async fn export_rejects_overlapping_tool_ids_that_collide_after_redaction() {
    use xiaoo_shared::gateway::controlled_session::{ControlledModel, ControlledModelProfile};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("key");
    std::fs::write(&path, "secret").unwrap();
    let profile: ControlledModelProfile = serde_json::from_value(serde_json::json!({
        "provider":"openai", "model":"fixture", "api_key_file":path
    }))
    .unwrap();
    let model = ControlledModel::from(&profile);
    model.remember_credential().await;
    let events = serde_json::from_value(serde_json::json!([
        {"type":"tool_call","id":"secret","title":"Read","kind":"read"},
        {"type":"tool_call","id":"******","title":"Read","kind":"read"},
        {"type":"tool_status","id":"secret","status":"completed"},
        {"type":"tool_status","id":"******","status":"completed"}
    ]))
    .unwrap();
    let history = History::import(events, ControlledLimits::default()).unwrap();
    assert!(matches!(
        Conversation::encode("default", PortableContext::default(), &history, &model.2),
        Err(EncodeError::Credential)
    ));
}
