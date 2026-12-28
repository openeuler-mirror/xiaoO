use crate::backends::local::backend::{io_error_for_path, LocalBackendState};
use agent_contracts::backend::{
    capability::{
        search::{GlobRequest, GlobResult, GrepMode, GrepRequest, GrepResult},
        OperationSearch,
    },
    OperationError,
};
use async_trait::async_trait;
use glob::Pattern;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Maximum filesystem entries visited by one glob/grep walk.
///
/// A recursive walk over a large tree (for example the whole workshop
/// `workdirs` directory) can run for many minutes. The walk runs on a
/// blocking thread, so cancelling the async tool call does not stop it and
/// the CLI cannot exit until the walk finishes. Bound it explicitly.
const MAX_SEARCH_ENTRIES: usize = 200_000;

/// Maximum wall-clock time for one glob/grep walk.
const MAX_SEARCH_DURATION: Duration = Duration::from_secs(30);

/// Per-walk budget shared by `collect_paths` and `collect_files`.
struct SearchBudget {
    deadline: Instant,
    visited: usize,
    max_entries: usize,
    exhausted: bool,
}

impl SearchBudget {
    fn new() -> Self {
        Self::with_limits(MAX_SEARCH_ENTRIES, MAX_SEARCH_DURATION)
    }

    fn with_limits(max_entries: usize, duration: Duration) -> Self {
        Self {
            deadline: Instant::now() + duration,
            visited: 0,
            max_entries,
            exhausted: false,
        }
    }

    /// Account for one filesystem entry. Returns `false` once the walk has
    /// exhausted its entry or time budget; callers must stop and report a
    /// truncated result instead of propagating an error.
    fn visit(&mut self) -> bool {
        self.visited += 1;
        if self.visited > self.max_entries {
            self.exhausted = true;
            return false;
        }
        if Instant::now() >= self.deadline {
            self.exhausted = true;
            return false;
        }
        true
    }
}

pub(crate) struct LocalSearch {
    _state: Arc<LocalBackendState>,
}

impl LocalSearch {
    pub(crate) fn new(state: Arc<LocalBackendState>) -> Self {
        Self { _state: state }
    }
}

/// Check one directory entry for reading. A resolution failure (for example a
/// symlink loop, an unreadable component or ENOTDIR) is skipped with a warning
/// so one bad entry cannot abort a whole tree walk. Sandbox denials still
/// propagate to keep the existing boundary semantics.
fn check_walk_entry(
    state: &LocalBackendState,
    path: &Path,
    operation: &str,
) -> Result<Option<PathBuf>, OperationError> {
    match state.policy.check_read(path, operation) {
        Ok(checked) => Ok(Some(checked)),
        Err(OperationError::InvalidPath { message }) => {
            tracing::warn!(
                path = %path.display(),
                %message,
                "skipping search entry that cannot be resolved"
            );
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

#[async_trait]
impl OperationSearch for LocalSearch {
    async fn glob(&self, request: GlobRequest) -> Result<GlobResult, OperationError> {
        let base_dir = match request.base_dir.as_ref() {
            Some(path) => self._state.backend_path_to_host(path)?,
            None => self._state.workspace_root_host.clone(),
        };
        let state = Arc::clone(&self._state);
        let pattern = Pattern::new(request.pattern.as_str()).map_err(|error| {
            OperationError::InvalidPath {
                message: format!("invalid glob pattern: {error}"),
            }
        })?;
        let limit = request.limit;
        let mut budget = SearchBudget::new();

        // Move the recursive walk (read_dir + canonicalize + is_dir) onto a
        // blocking thread; it's purely CPU/IO-bound and would stall the
        // async worker.
        let (mut host_paths, walk_truncated) = tokio::task::spawn_blocking(move || {
            let checked_base_dir = state.policy.check_read(base_dir.as_path(), "glob")?;
            state.ensure_directory(checked_base_dir.as_path())?;
            let mut out = Vec::new();
            let mut truncated = false;
            collect_paths(
                state.as_ref(),
                base_dir.as_path(),
                base_dir.as_path(),
                &pattern,
                limit,
                &mut budget,
                &mut out,
                &mut truncated,
            )?;
            Ok::<_, OperationError>((out, truncated))
        })
        .await
        .map_err(|join_error| OperationError::Transport {
            message: format!("glob blocking task panicked: {join_error}"),
        })??;
        if walk_truncated {
            tracing::warn!(
                "glob walk stopped at the search budget ({} entries / {}s); returning partial results",
                MAX_SEARCH_ENTRIES,
                MAX_SEARCH_DURATION.as_secs()
            );
        }
        host_paths.sort();

        let mut entries = Vec::new();
        for path in host_paths {
            entries.push(self._state.host_path_to_backend(path.as_path())?);
            if limit.is_some_and(|limit| entries.len() >= limit) {
                break;
            }
        }
        Ok(GlobResult {
            entries,
            truncated: walk_truncated,
        })
    }

    async fn grep(&self, request: GrepRequest) -> Result<GrepResult, OperationError> {
        let target_dir = self._state.backend_path_to_host(&request.base_dir)?;
        let state = Arc::clone(&self._state);
        let include_pattern = match request.include.as_deref() {
            Some(pattern) => {
                Some(
                    Pattern::new(pattern).map_err(|error| OperationError::InvalidPath {
                        message: format!("invalid include pattern: {error}"),
                    })?,
                )
            }
            None => None,
        };

        // Walk the tree on the blocking pool — `read_dir` + `canonicalize`
        // per entry are syscalls we don't want on the async worker.
        let target_dir_for_walk = target_dir.clone();
        let mut budget = SearchBudget::new();
        let (mut files, walk_truncated): (Vec<PathBuf>, bool) =
            tokio::task::spawn_blocking(move || {
                let checked_target_dir = state
                    .policy
                    .check_read(target_dir_for_walk.as_path(), "grep")?;
                state.ensure_directory(checked_target_dir.as_path())?;
                let mut out = Vec::new();
                let mut truncated = false;
                collect_files(
                    state.as_ref(),
                    target_dir_for_walk.as_path(),
                    target_dir_for_walk.as_path(),
                    &mut budget,
                    &mut out,
                    &mut truncated,
                )?;
                Ok::<_, OperationError>((out, truncated))
            })
            .await
            .map_err(|join_error| OperationError::Transport {
                message: format!("grep walk blocking task panicked: {join_error}"),
            })??;
        if walk_truncated {
            tracing::warn!(
                "grep walk stopped at the search budget ({} entries / {}s); returning partial results",
                MAX_SEARCH_ENTRIES,
                MAX_SEARCH_DURATION.as_secs()
            );
        }
        files.sort();

        let mut entries = Vec::new();

        for path in files {
            let relative = path
                .strip_prefix(target_dir.as_path())
                .ok()
                .and_then(|value| value.to_str())
                .unwrap_or("");
            if let Some(pattern) = include_pattern.as_ref() {
                if !pattern.matches(relative) && !pattern.matches_path(path.as_path()) {
                    continue;
                }
            }

            let checked = self._state.policy.check_read(path.as_path(), "grep")?;
            let content = std::fs::read(checked.as_path())
                .map_err(|error| io_error_for_path(checked.as_path(), error))?;
            let text = String::from_utf8_lossy(content.as_slice());
            let matched_lines: Vec<String> = text
                .lines()
                .filter(|line| line.contains(request.query.as_str()))
                .map(|line| line.to_string())
                .collect();

            if matched_lines.is_empty() {
                continue;
            }

            let backend_path = self._state.host_path_to_backend(path.as_path())?;

            match &request.mode {
                GrepMode::FilesWithMatches => {
                    entries.push(backend_path.native().to_string());
                    if request
                        .head_limit
                        .is_some_and(|limit| entries.len() >= limit)
                    {
                        break;
                    }
                }
                GrepMode::Content => {
                    for line in matched_lines {
                        entries.push(format!("{}:{}", backend_path.native(), line));
                        if request
                            .head_limit
                            .is_some_and(|limit| entries.len() >= limit)
                        {
                            break;
                        }
                    }
                    if request
                        .head_limit
                        .is_some_and(|limit| entries.len() >= limit)
                    {
                        break;
                    }
                }
                GrepMode::Count => {
                    entries.push(format!("{}:{}", backend_path.native(), matched_lines.len()));
                    if request
                        .head_limit
                        .is_some_and(|limit| entries.len() >= limit)
                    {
                        break;
                    }
                }
            }
        }

        Ok(GrepResult {
            entries,
            truncated: walk_truncated,
        })
    }
}

fn collect_paths(
    state: &LocalBackendState,
    root: &Path,
    current: &Path,
    pattern: &Pattern,
    limit: Option<usize>,
    budget: &mut SearchBudget,
    entries: &mut Vec<PathBuf>,
    truncated: &mut bool,
) -> Result<(), OperationError> {
    let checked_current = if current == root {
        state.policy.check_read(current, "glob")?
    } else {
        match check_walk_entry(state, current, "glob")? {
            Some(checked) => checked,
            None => {
                *truncated = true;
                return Ok(());
            }
        }
    };
    let reader = match std::fs::read_dir(checked_current.as_path()) {
        Ok(reader) => reader,
        Err(error) if current != root => {
            tracing::warn!(
                path = %current.display(),
                %error,
                "skipping search directory that cannot be read"
            );
            *truncated = true;
            return Ok(());
        }
        Err(error) => return Err(io_error_for_path(current, error)),
    };
    for entry in reader {
        let entry = entry.map_err(|error| io_error_for_path(current, error))?;
        if !budget.visit() {
            *truncated = true;
            return Ok(());
        }
        // Keep the logical entry name for matching/result reporting; only the
        // policy-checked resolution is used for filesystem I/O and recursion.
        let logical = current.join(entry.file_name());
        let Some(checked) = check_walk_entry(state, logical.as_path(), "glob")? else {
            *truncated = true;
            continue;
        };
        let relative = logical
            .strip_prefix(root)
            .ok()
            .and_then(|value| value.to_str())
            .unwrap_or("");
        if pattern.matches(relative) || pattern.matches_path(logical.as_path()) {
            entries.push(logical.clone());
            if limit.is_some_and(|limit| entries.len() >= limit) {
                return Ok(());
            }
        }
        if checked.is_dir() {
            collect_paths(
                state,
                root,
                logical.as_path(),
                pattern,
                limit,
                budget,
                entries,
                truncated,
            )?;
            if *truncated || limit.is_some_and(|limit| entries.len() >= limit) {
                return Ok(());
            }
        }
    }
    Ok(())
}

fn collect_files(
    state: &LocalBackendState,
    root: &Path,
    current: &Path,
    budget: &mut SearchBudget,
    entries: &mut Vec<PathBuf>,
    truncated: &mut bool,
) -> Result<(), OperationError> {
    let checked_current = if current == root {
        state.policy.check_read(current, "grep")?
    } else {
        match check_walk_entry(state, current, "grep")? {
            Some(checked) => checked,
            None => {
                *truncated = true;
                return Ok(());
            }
        }
    };
    let reader = match std::fs::read_dir(checked_current.as_path()) {
        Ok(reader) => reader,
        Err(error) if current != root => {
            tracing::warn!(
                path = %current.display(),
                %error,
                "skipping search directory that cannot be read"
            );
            *truncated = true;
            return Ok(());
        }
        Err(error) => return Err(io_error_for_path(current, error)),
    };
    for entry in reader {
        let entry = entry.map_err(|error| io_error_for_path(current, error))?;
        if !budget.visit() {
            *truncated = true;
            return Ok(());
        }
        let logical = current.join(entry.file_name());
        let Some(checked) = check_walk_entry(state, logical.as_path(), "grep")? else {
            *truncated = true;
            continue;
        };
        if checked.is_dir() {
            collect_files(state, root, logical.as_path(), budget, entries, truncated)?;
            if *truncated {
                return Ok(());
            }
        } else if checked.is_file() {
            entries.push(logical);
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../../../../tests/unit/operation_backend/backends/local/search_test.rs"]
mod tests;
