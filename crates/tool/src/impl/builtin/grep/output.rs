use serde::{Deserialize, Serialize};

use super::input::OutputMode;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrepOutput {
    pub mode: OutputMode,
    #[serde(skip_serializing_if = "usize_is_zero")]
    pub num_files: usize,
    #[serde(default)]
    pub filenames: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_lines: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_matches: Option<usize>,
    /// The cap that actually truncated the result, present iff the result
    /// was truncated. Usually the requested `head_limit`, but the 2000-entry
    /// window when the content/count `head_limit + offset` window hit
    /// `ABSOLUTE_HARD_CAP` — a paging loop should stop once `applied_offset`
    /// reaches it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applied_limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applied_offset: Option<u32>,
    /// `true` when the result was capped at `applied_limit` and the
    /// aggregate fields (`num_matches`, `num_files`, `num_lines`) reflect
    /// ONLY the shown subset, not the full match set. The caller should
    /// NOT treat the aggregates as totals — use `offset` to page through
    /// the rest (within the 2000-entry hard window in content/count mode)
    /// or narrow `path`/`glob` to reduce the match count.
    ///
    /// Always set together with `applied_limit: Some(_)`; `false` (or
    /// absent) means the aggregates are complete.
    #[serde(default, skip_serializing_if = "is_false")]
    pub partial: bool,
}

fn usize_is_zero(n: &usize) -> bool {
    *n == 0
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl GrepOutput {
    pub fn new(mode: OutputMode) -> Self {
        Self {
            mode,
            num_files: 0,
            filenames: Vec::new(),
            content: None,
            num_lines: None,
            num_matches: None,
            applied_limit: None,
            applied_offset: None,
            partial: false,
        }
    }

    pub fn with_content(mut self, content: String, num_lines: usize) -> Self {
        self.content = Some(content);
        self.num_lines = Some(num_lines);
        self
    }

    pub fn with_files(mut self, filenames: Vec<String>, num_files: usize) -> Self {
        self.filenames = filenames;
        self.num_files = num_files;
        self
    }

    pub fn with_count(mut self, num_matches: usize, num_files: usize, content: String) -> Self {
        self.num_matches = Some(num_matches);
        self.num_files = num_files;
        self.content = Some(content);
        self
    }

    pub fn with_limit(mut self, limit: u32) -> Self {
        self.applied_limit = Some(limit);
        // Setting `applied_limit` implies capping — see the `partial` field doc.
        self.partial = true;
        self
    }

    pub fn with_offset(mut self, offset: u32) -> Self {
        self.applied_offset = Some(offset);
        self
    }
}

#[cfg(test)]
#[path = "../../../../../../tests/unit/tool/impl/builtin/grep/output_test.rs"]
mod tests;
