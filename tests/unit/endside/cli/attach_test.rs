use super::{
    attach_token, done_outcome, parse_sse_event, take_sse_frame, DoneOutcome, TurnOutcome,
    DAEMON_TOKEN,
};

#[test]
fn attach_uses_the_selected_store_only_when_the_token_is_unset() {
    use xiaoo_shared::llm_secrets::{llm_secrets_path, save_llm_secret};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    save_llm_secret(&path, DAEMON_TOKEN, "stored").unwrap();
    assert_eq!(attach_token(Some(&path), None).as_deref(), Some("stored"));
    assert_eq!(
        attach_token(Some(&path), Some("exported".into())).as_deref(),
        Some("exported")
    );
    assert_eq!(attach_token(Some(&path), Some("".into())), None);

    std::fs::write(llm_secrets_path(&path), b"invalid").unwrap();
    assert_eq!(attach_token(Some(&path), None), None);
}

#[test]
fn take_sse_frame_extracts_frame_and_drains() {
    let mut buf = String::from("data: {\"type\":\"x\"}\n\nleftover");
    let frame = take_sse_frame(&mut buf).unwrap();
    assert_eq!(frame, "data: {\"type\":\"x\"}");
    assert_eq!(buf, "leftover");
}

#[test]
fn take_sse_frame_returns_none_without_blank_line() {
    let mut buf = String::from("data: partial");
    assert!(take_sse_frame(&mut buf).is_none());
    assert_eq!(buf, "data: partial");
}

#[test]
fn parse_sse_event_parses_data_json() {
    let frame = "data: {\"type\":\"text_delta\",\"delta\":\"hi\"}";
    let event = parse_sse_event(frame).unwrap();
    assert_eq!(event["type"], "text_delta");
    assert_eq!(event["delta"], "hi");
}

#[test]
fn parse_sse_event_joins_multi_line_data() {
    let frame = "data: {\"type\":\"done\",\ndata: \"reply\":\"ok\"}";
    let event = parse_sse_event(frame).unwrap();
    assert_eq!(event["type"], "done");
    assert_eq!(event["reply"], "ok");
}

#[test]
fn parse_sse_event_ignores_comments_and_blank_lines() {
    assert!(parse_sse_event(": keepalive\n\n").is_none());
}

#[test]
fn parse_sse_event_returns_none_for_malformed_json() {
    assert!(parse_sse_event("data: {not json").is_none());
}

#[test]
fn done_outcome_reads_only_the_root_turn_outcome() {
    let outcome = |frame: &str| done_outcome(&parse_sse_event(frame).unwrap());
    assert!(matches!(
        outcome(
            "data: {\"type\":\"done\",\"turn_outcome\":\"max_turns_reached\",\"stop_reason\":\"complete\"}"
        ),
        DoneOutcome::Soft(TurnOutcome::MaxTurnsReached)
    ));
    assert!(matches!(
        outcome("data: {\"type\":\"done\",\"turn_outcome\":\"budget_exhausted\"}"),
        DoneOutcome::Soft(TurnOutcome::BudgetExhausted)
    ));

    // The per-lane `stop_reason` never decides the root outcome.
    for frame in [
        "data: {\"type\":\"done\",\"reply\":\"ok\"}",
        "data: {\"type\":\"done\",\"turn_outcome\":\"complete\"}",
        "data: {\"type\":\"done\",\"stop_reason\":\"max_turns\"}",
    ] {
        assert!(matches!(outcome(frame), DoneOutcome::Unreported), "{frame}");
    }
    for frame in [
        "data: {\"type\":\"done\",\"turn_outcome\":\"\"}",
        "data: {\"type\":\"done\",\"turn_outcome\":\"bogus\",\"stop_reason\":\"max_turns\"}",
    ] {
        assert!(matches!(outcome(frame), DoneOutcome::Unknown), "{frame}");
    }
}
