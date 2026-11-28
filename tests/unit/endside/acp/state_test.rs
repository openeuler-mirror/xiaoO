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
