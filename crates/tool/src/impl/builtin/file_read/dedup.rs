use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FileReadState {
    pub timestamp: i64,
    pub offset: Option<u64>,
    pub limit: Option<u64>,
    pub is_partial_view: bool,
}

#[derive(Debug)]
struct RecordedRead {
    state: FileReadState,
    complete: bool,
}

#[derive(Debug, Default)]
pub struct DedupStateStore {
    states: HashMap<String, RecordedRead>,
}

impl DedupStateStore {
    pub fn new() -> Self {
        Self {
            states: HashMap::new(),
        }
    }

    pub fn get_read_state(&self, path: &str) -> Option<FileReadState> {
        self.states.get(path).map(|read| read.state.clone())
    }

    pub fn set_read_state(&mut self, path: String, state: FileReadState) {
        self.states.insert(
            path,
            RecordedRead {
                state,
                complete: true,
            },
        );
    }

    /// Advance an existing record after our own write without claiming the
    /// agent has a complete read of the new content. Offset/limit/partial and
    /// the complete flag are deliberately preserved; a missing record is left
    /// missing so a later file_read still reads a newly created file.
    pub fn refresh_read_timestamp(&mut self, path: &str, timestamp: i64) -> bool {
        match self.states.get_mut(path) {
            Some(read) => {
                read.state.timestamp = timestamp;
                true
            }
            None => false,
        }
    }

    pub(crate) fn set_preview_state(&mut self, path: String, state: FileReadState) {
        // Keep the freshness check for an edit while allowing the read to be retried.
        self.states.insert(
            path,
            RecordedRead {
                state,
                complete: false,
            },
        );
    }

    pub fn is_file_unchanged(
        &self,
        path: &str,
        current_mtime: i64,
        offset: Option<u64>,
        limit: Option<u64>,
        is_partial_view: bool,
    ) -> bool {
        self.states.get(path).is_some_and(|read| {
            read.complete
                && read.state.timestamp == current_mtime
                && read.state.offset == offset
                && read.state.limit == limit
                && read.state.is_partial_view == is_partial_view
        })
    }
}

// Millisecond resolution, not seconds: dedup suppresses *full* re-reads as
// well as paged ones, so a re-read after an edit that landed in the same
// wall-clock second as the prior read must still be seen as changed —
// otherwise the agent gets a stale "File is unchanged" and never sees the
// new content.
pub fn system_time_to_timestamp(time: Option<SystemTime>) -> i64 {
    time.and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(
        timestamp: i64,
        offset: Option<u64>,
        limit: Option<u64>,
        partial: bool,
    ) -> FileReadState {
        FileReadState {
            timestamp,
            offset,
            limit,
            is_partial_view: partial,
        }
    }

    #[test]
    fn refresh_preserves_partial_preview_state() {
        let mut store = DedupStateStore::new();
        store.set_preview_state("a.rs".into(), state(10, Some(4), Some(8), true));

        assert!(store.refresh_read_timestamp("a.rs", 20));

        let updated = store.get_read_state("a.rs").expect("record");
        assert_eq!(updated.timestamp, 20);
        assert_eq!(updated.offset, Some(4));
        assert_eq!(updated.limit, Some(8));
        assert!(updated.is_partial_view);
        assert!(!store.is_file_unchanged("a.rs", 20, Some(4), Some(8), true));
    }

    #[test]
    fn refresh_does_not_create_a_missing_record() {
        let mut store = DedupStateStore::new();

        assert!(!store.refresh_read_timestamp("new.rs", 20));
        assert!(store.get_read_state("new.rs").is_none());
        assert!(!store.is_file_unchanged("new.rs", 20, None, None, false));
    }

    #[test]
    fn refresh_keeps_full_read_complete() {
        let mut store = DedupStateStore::new();
        store.set_read_state("full.rs".into(), state(10, None, None, false));

        assert!(store.refresh_read_timestamp("full.rs", 20));

        let updated = store.get_read_state("full.rs").expect("record");
        assert_eq!(updated.timestamp, 20);
        assert_eq!(updated.offset, None);
        assert_eq!(updated.limit, None);
        assert!(!updated.is_partial_view);
        assert!(store.is_file_unchanged("full.rs", 20, None, None, false));
    }
}
