use super::*;

fn state(timestamp: i64, offset: Option<u64>, limit: Option<u64>, partial: bool) -> FileReadState {
    FileReadState {
        timestamp,
        offset,
        limit,
        is_partial_view: partial,
    }
}

#[test]
fn mark_written_by_tool_preserves_partial_preview_state() {
    let mut store = DedupStateStore::new();
    store.set_preview_state("a.rs".into(), state(10, Some(4), Some(8), true));

    assert!(store.mark_written_by_tool("a.rs", 20));

    let updated = store.get_read_state("a.rs").expect("record");
    assert_eq!(updated.timestamp, 20);
    assert_eq!(updated.offset, Some(4));
    assert_eq!(updated.limit, Some(8));
    assert!(updated.is_partial_view);
    assert!(!store.is_file_unchanged("a.rs", 20, Some(4), Some(8), true));
}

#[test]
fn mark_written_by_tool_does_not_create_missing_record() {
    let mut store = DedupStateStore::new();

    assert!(!store.mark_written_by_tool("new.rs", 20));
    assert!(store.get_read_state("new.rs").is_none());
    assert!(!store.is_file_unchanged("new.rs", 20, None, None, false));
}

#[test]
fn mark_written_by_tool_invalidates_complete_read() {
    let mut store = DedupStateStore::new();
    store.set_read_state("full.rs".into(), state(10, None, None, false));
    assert!(store.is_file_unchanged("full.rs", 10, None, None, false));

    assert!(store.mark_written_by_tool("full.rs", 20));

    let updated = store.get_read_state("full.rs").expect("record");
    assert_eq!(updated.timestamp, 20);
    assert_eq!(updated.offset, None);
    assert_eq!(updated.limit, None);
    assert!(!updated.is_partial_view);
    assert!(!store.is_file_unchanged("full.rs", 20, None, None, false));
}
