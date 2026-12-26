use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use agent_contracts::backend::{BackendPath, OperationBackend};
use tokio::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::r#impl::fs_timeout::timed_on_backend;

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

    /// Mark an existing read record as written by this tool.
    ///
    /// The timestamp is advanced so the edit guard does not reject the next
    /// edit as an external modification. `complete` is cleared because the
    /// post-write bytes are not in the model's context; otherwise a later
    /// `file_read` would incorrectly report "File unchanged" and suppress the
    /// new content. Offset/limit/partial are preserved. A missing record is
    /// left missing so a later `file_read` still reads a newly created file.
    pub fn mark_written_by_tool(&mut self, path: &str, timestamp: i64) -> bool {
        match self.states.get_mut(path) {
            Some(read) => {
                read.state.timestamp = timestamp;
                read.complete = false;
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

/// Re-stat a file after a successful file_edit/file_write and refresh an
/// existing read record. External changes are still detected by the caller's
/// timestamp guard; a missing file or missing mtime leaves the old record in
/// place instead of writing a bogus timestamp.
pub(crate) async fn refresh_read_state_after_write(
    backend: &Arc<dyn OperationBackend>,
    store: &Arc<Mutex<DedupStateStore>>,
    resolved: &BackendPath,
) {
    let restat = timed_on_backend(
        backend.as_ref(),
        "file restat after write",
        backend.files().stat(resolved),
    )
    .await;
    match restat {
        Ok(stat) if stat.exists && stat.modified_at.is_some() => {
            let mut store = store.lock().await;
            store.mark_written_by_tool(
                &resolved.to_string(),
                system_time_to_timestamp(stat.modified_at),
            );
        }
        Ok(stat) => {
            tracing::debug!(
                path = %resolved.to_string(),
                exists = stat.exists,
                modified_at_present = stat.modified_at.is_some(),
                "file restat after write incomplete; keeping previous read state"
            );
        }
        Err(error) => {
            tracing::debug!(
                path = %resolved.to_string(),
                error = %error,
                "file restat after write failed; keeping previous read state"
            );
        }
    }
}

#[cfg(test)]
#[path = "../../../../../../tests/unit/tool/impl/builtin/file_read/dedup_test.rs"]
mod tests;
