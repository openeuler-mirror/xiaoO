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
        Conversation::encode("default", PortableContext::default(), &history),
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

    let exported = Conversation::encode("default", PortableContext::default(), &history).unwrap();
    let decoded = Conversation::decode(&exported).unwrap();
    let imported = History::import(decoded.history, limits).unwrap();
    assert_eq!(
        imported.as_json().unwrap(),
        serde_json::json!([{"type": "assistant", "text": "recent"}])
    );
}
