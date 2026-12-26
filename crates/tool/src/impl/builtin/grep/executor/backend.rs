use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use agent_contracts::backend::capability::exec::{ExecRequest, LineSink};
use agent_contracts::backend::capability::path::{ResolveBase, ResolvePathRequest};
use agent_contracts::backend::{BackendPath, PathKind};
use agent_contracts::runtime::runtime_view::RuntimeView;
use agent_contracts::tool::{ToolExecutor, ToolSpecView};
use agent_types::tool::call_types::FinalToolCall;
use agent_types::tool::execution_types::{RawToolOutcome, ToolExecutionError, ToolExecutorOutput};
use async_trait::async_trait;

use super::super::validation::backend as validation;
use super::constants::{
    default_timeout_ms, max_timeout_ms, ABSOLUTE_HARD_CAP, DEFAULT_HEAD_LIMIT,
    MAX_COLLECTED_LINE_BYTES, MAX_COLLECTION_BYTES, MAX_COLLECTION_WINDOW, RG_MAX_COLUMNS,
    VCS_DIRECTORIES_TO_EXCLUDE,
};
use super::input::{GrepInput, OutputMode};
use super::output::GrepOutput;
use super::spec::GrepToolSpec;
use crate::r#impl::builtin::ExecutionTimeout;
use crate::r#impl::fs_timeout::timed_on_backend;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedSearchTarget {
    cwd: BackendPath,
    search_target: String,
}

/// Max concurrent `stat` calls when sorting `FilesWithMatches` by mtime.
/// Each `stat` runs on the Tokio blocking pool; bounding parallelism avoids
/// flooding it when the match set is large (e.g. thousands of files).
const STAT_CONCURRENCY_LIMIT: usize = 64;

/// Resolve the caller-supplied `head_limit` into the value actually used
/// downstream (sink cap, `--max-count`, `apply_head_limit`).
///
/// Semantics:
/// - `None` (omitted) → `DEFAULT_HEAD_LIMIT` (250)
/// - `Some(0)` ("unlimited") → `ABSOLUTE_HARD_CAP` (2_000) silently. The
///   caller still gets a `truncated: true, limit: 2000` signal in the
///   output metadata if the cap is actually hit, so the silent remap is
///   transparent rather than lossy.
/// - `Some(N)` where `N > ABSOLUTE_HARD_CAP` → `ABSOLUTE_HARD_CAP`. Same
///   rationale: bound the worst case.
/// - `Some(N)` where `0 < N <= ABSOLUTE_HARD_CAP` → `N` (pass through).
///
/// Centralizing this in one place keeps `build_rg_args`, `build_grep_args`,
/// `call_inner`, and the `BoundedLineCollector` sink all in lockstep about
/// what "the user wants N lines" actually means downstream.
fn resolve_head_limit(input: &GrepInput) -> u32 {
    let raw = input.head_limit.unwrap_or(DEFAULT_HEAD_LIMIT);
    if raw == 0 || raw > ABSOLUTE_HARD_CAP {
        ABSOLUTE_HARD_CAP
    } else {
        raw
    }
}

/// Content/Count collection window: `head_limit + offset + 1`, clamped to
/// `MAX_COLLECTION_WINDOW`. `resolve_head_limit` bounds `head_limit` but
/// not `offset` — this clamp is what keeps a huge `offset` from growing
/// the collector and the per-file `--max-count`/`-m` cap. Raw `offset`
/// still flows to the downstream `skip(offset)`.
fn content_window(head_limit: u32, offset: u32) -> u32 {
    head_limit
        .saturating_add(offset)
        .saturating_add(1)
        .min(MAX_COLLECTION_WINDOW)
}

fn terminate_options(mut args: Vec<String>) -> Vec<String> {
    args.insert(args.len() - 1, "--".to_string());
    args
}

enum RgError {
    Unavailable,
    Failed(String),
    /// The backend stopped reading at its hard stream byte cap. This is not
    /// a paging window: re-running with a larger `offset` cannot recover the
    /// dropped bytes, so report it instead of returning a partial page.
    OutputTruncated,
}

impl From<String> for RgError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl std::fmt::Display for RgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable => f.write_str("rg is unavailable"),
            Self::Failed(message) => f.write_str(message),
            Self::OutputTruncated => f.write_str(
                "grep output exceeded the 16 MiB stream limit; narrow the search path or pattern",
            ),
        }
    }
}

pub struct GrepExecutor {
    spec: Arc<GrepToolSpec>,
    timeout: ExecutionTimeout,
}

impl GrepExecutor {
    pub fn new(spec: Arc<GrepToolSpec>) -> Self {
        Self::with_timeout(spec, ExecutionTimeout::default())
    }

    pub(in crate::r#impl::builtin) fn with_timeout(
        spec: Arc<GrepToolSpec>,
        timeout: ExecutionTimeout,
    ) -> Self {
        Self { spec, timeout }
    }

    fn build_rg_args(input: &GrepInput, search_target: &str) -> Vec<String> {
        let mut args = vec![
            "--hidden".to_string(),
            "--max-columns".to_string(),
            RG_MAX_COLUMNS.to_string(),
        ];

        for dir in VCS_DIRECTORIES_TO_EXCLUDE {
            args.push("--glob".to_string());
            args.push(format!("!{}", dir));
        }

        if input.multiline.unwrap_or(false) {
            args.push("-U".to_string());
            args.push("--multiline-dotall".to_string());
        }

        if input.case_insensitive.unwrap_or(false) {
            args.push("-i".to_string());
        }

        let output_mode = input.output_mode.unwrap_or(OutputMode::FilesWithMatches);
        // Effective head_limit — remap semantics live in `resolve_head_limit`.
        let head_limit = resolve_head_limit(input);
        let offset = input.offset.unwrap_or(0);
        match output_mode {
            OutputMode::FilesWithMatches => {
                args.push("-l".to_string());
            }
            OutputMode::Count => {
                args.push("--count-matches".to_string());
            }
            OutputMode::Content => {
                // `--max-count` is a *per-file* cap in rg, not a global one:
                // it bounds the pathological single-file case (e.g. a
                // minified bundle with millions of matches). The global cap
                // is `run_rg`'s streaming sink + early kill; the +1-sentinel
                // and `offset`-inclusion rationale lives on
                // `BoundedLineCollector::for_head_limit`, the window clamp
                // on `content_window`. Without `offset` in the per-file cap,
                // paging through a file with many matches would silently
                // return matches from later files.
                if head_limit > 0 {
                    let per_file_cap = content_window(head_limit, offset);
                    args.push("--max-count".to_string());
                    args.push(per_file_cap.to_string());
                }

                if input.show_line_numbers.unwrap_or(true) {
                    args.push("-n".to_string());
                }

                if let Some(ctx) = input.context {
                    args.push("-C".to_string());
                    args.push(ctx.to_string());
                } else if let Some(ctx_c) = input.context_c {
                    args.push("-C".to_string());
                    args.push(ctx_c.to_string());
                } else {
                    if let Some(before) = input.context_before {
                        args.push("-B".to_string());
                        args.push(before.to_string());
                    }
                    if let Some(after) = input.context_after {
                        args.push("-A".to_string());
                        args.push(after.to_string());
                    }
                }
            }
        }

        if input.pattern.starts_with('-') {
            args.push("-e".to_string());
            args.push(input.pattern.clone());
        } else {
            args.push(input.pattern.clone());
        }

        if let Some(ref file_type) = input.file_type {
            args.push("--type".to_string());
            args.push(file_type.clone());
        }

        if let Some(ref glob) = input.glob {
            for pattern in glob.split([',', ' ']).filter(|s| !s.is_empty()) {
                args.push("--glob".to_string());
                args.push(pattern.trim().to_string());
            }
        }

        args.push(search_target.to_string());
        args
    }

    async fn resolve_search_target(
        path: Option<&str>,
        backend: &dyn agent_contracts::backend::OperationBackend,
    ) -> Result<ResolvedSearchTarget, String> {
        match path {
            None => Ok(ResolvedSearchTarget {
                cwd: backend.paths().workspace_root().clone(),
                search_target: ".".to_string(),
            }),
            Some(path) => {
                let resolved = timed_on_backend(
                    backend,
                    "grep resolve_path",
                    backend.paths().resolve_path(ResolvePathRequest {
                        raw_path: path.trim().to_string(),
                        base: ResolveBase::WorkspaceRoot,
                    }),
                )
                .await
                .map_err(|e| format!("Failed to resolve path: {}", e))?;

                let stat = timed_on_backend(backend, "grep stat", backend.files().stat(&resolved))
                    .await
                    .map_err(|e| format!("Failed to stat path: {}", e))?;

                if !stat.exists {
                    return Err(format!("Path does not exist: {}", path));
                }

                match stat.kind {
                    Some(PathKind::Directory) => Ok(ResolvedSearchTarget {
                        cwd: resolved,
                        search_target: ".".to_string(),
                    }),
                    Some(PathKind::File) => {
                        let resolved_path = Path::new(resolved.native());
                        let parent = resolved_path
                            .parent()
                            .and_then(|value| value.to_str())
                            .ok_or_else(|| {
                                format!(
                                    "Failed to resolve parent directory for file path: {}",
                                    resolved.native()
                                )
                            })?;
                        let file_name = resolved_path
                            .file_name()
                            .and_then(|value| value.to_str())
                            .ok_or_else(|| {
                                format!(
                                    "Failed to resolve file name for path: {}",
                                    resolved.native()
                                )
                            })?;
                        Ok(ResolvedSearchTarget {
                            cwd: BackendPath::from_raw(parent.to_string()),
                            search_target: file_name.to_string(),
                        })
                    }
                    _ => Err(format!("Unsupported path kind: {}", path)),
                }
            }
        }
    }

    async fn run_rg(
        backend: &dyn agent_contracts::backend::OperationBackend,
        args: Vec<String>,
        cwd: BackendPath,
        timeout_ms: Option<u64>,
        head_limit: u32,
        offset: u32,
        output_mode: OutputMode,
    ) -> Result<(Vec<String>, bool), RgError> {
        // Stream rg's stdout line-by-line through a BoundedLineCollector
        // capped at the collection window (no stream-level `offset` skip —
        // that happens exactly once, downstream in `apply_head_limit`);
        // once the window fills, the backend kills the rg process group.
        // This bounds both memory and CPU, the throttle a fully-buffered
        // `output.stdout` path lacks.
        //
        // For `FilesWithMatches` the cap is widened to
        // `MAX_COLLECTION_WINDOW` (and stream-level `offset` skip is
        // disabled) so the downstream mtime top-K sort sees the full
        // match set — see `BoundedLineCollector::for_rg_mode`.
        //
        // The returned `bool` is `result.stopped_early` — true when the
        // collector hit its cap and asked the backend to kill rg. The
        // `FilesWithMatches` branch uses this to fix truncation
        // detection: `total_matches > want_k` alone misses the case
        // where `want_k > cap` and the collector capped (actual matches
        // exceed `want_k` but `total_matches == cap < want_k`).
        //
        // Backends without an `exec_streaming` override fall back to the
        // trait default: full-buffer `exec()` then iterate lines through
        // the sink. They lose the early-kill benefit but still bound the
        // `Vec<String>` returned here.
        let collector = Arc::new(BoundedLineCollector::for_rg_mode(
            head_limit,
            offset,
            output_mode,
        ));
        let sink: Arc<dyn LineSink> = Arc::clone(&collector) as Arc<dyn LineSink>;

        let result = backend
            .exec()
            .exec_streaming(
                ExecRequest {
                    command: "rg".to_string(),
                    args,
                    cwd: Some(cwd),
                    timeout_ms,
                    ..Default::default()
                },
                sink,
            )
            .await
            .map_err(|e| format!("Failed to execute rg via backend exec_streaming: {}", e))?;

        // Exit codes: 0 = matches, 1 = no matches, >1 = error. When the
        // sink asked for early kill (`stopped_early`), exit_code is
        // typically `None` or a signal-induced value (e.g. 137 for
        // SIGKILL on Unix); we treat `stopped_early` as success since
        // *we* asked for the termination.
        if result.timed_out {
            return Err(search_timeout("rg", timeout_ms).into());
        }

        if backend.requires_text_files() && result.exit_code == Some(127) {
            return Err(RgError::Unavailable);
        }

        if !(result.exit_code == Some(0) || result.exit_code == Some(1) || result.stopped_early) {
            return Err(format!(
                "rg exited with code {:?}: {}",
                result.exit_code,
                String::from_utf8_lossy(result.stderr.as_slice())
            )
            .into());
        }

        if result.stream_truncated {
            return Err(RgError::OutputTruncated);
        }

        let collector_capped = result.stopped_early;

        let lines = match Arc::try_unwrap(collector) {
            Ok(c) => c.into_lines(),
            Err(_) => panic!("BoundedLineCollector Arc must be unique after exec_streaming"),
        };
        Ok((lines, collector_capped))
    }

    /// Build GNU `grep` arguments mirroring [`Self::build_rg_args`].
    ///
    /// Used as a fallback when the `rg` binary is unavailable in the execution
    /// environment (e.g. SWE-bench containers ship `grep` but not ripgrep).
    /// `-P` selects the PCRE engine, the closest match to ripgrep's regex
    /// flavor (`\d`, `\w`, `\s`, lazy quantifiers). Multiline and `--type`
    /// have no clean grep equivalent and are intentionally dropped — degrading
    /// to a superset of results is safer than hard-failing the whole call.
    fn build_grep_args(input: &GrepInput, search_target: &str) -> Vec<String> {
        let recursive = search_target == ".";
        let mut args = vec!["-P".to_string()];

        if recursive {
            args.push("-r".to_string());
            for dir in VCS_DIRECTORIES_TO_EXCLUDE {
                args.push(format!("--exclude-dir={}", dir));
            }
        }

        if input.case_insensitive.unwrap_or(false) {
            args.push("-i".to_string());
        }

        let output_mode = input.output_mode.unwrap_or(OutputMode::FilesWithMatches);
        // Mirror `build_rg_args`: same resolution, same Content-mode-only
        // cap, same +1 sentinel + `offset` inclusion. `head_limit == 0` is
        // also remapped to `ABSOLUTE_HARD_CAP` here, so the grep fallback
        // path benefits from the same hard ceiling as the rg primary path.
        let head_limit = resolve_head_limit(input);
        let offset = input.offset.unwrap_or(0);
        match output_mode {
            OutputMode::FilesWithMatches => {
                args.push("-l".to_string());
            }
            OutputMode::Count => {
                args.push("-c".to_string());
            }
            OutputMode::Content => {
                // `-m NUM` is per-file in grep, same as rg's `--max-count`
                // — see `build_rg_args` for the rationale. The fallback
                // streams through the same `BoundedLineCollector`, so the
                // global sink cap applies there too.
                if head_limit > 0 {
                    let per_file_cap = content_window(head_limit, offset);
                    args.push("-m".to_string());
                    args.push(per_file_cap.to_string());
                }

                if input.show_line_numbers.unwrap_or(true) {
                    args.push("-n".to_string());
                }

                if let Some(ctx) = input.context {
                    args.push("-C".to_string());
                    args.push(ctx.to_string());
                } else if let Some(ctx_c) = input.context_c {
                    args.push("-C".to_string());
                    args.push(ctx_c.to_string());
                } else {
                    if let Some(before) = input.context_before {
                        args.push("-B".to_string());
                        args.push(before.to_string());
                    }
                    if let Some(after) = input.context_after {
                        args.push("-A".to_string());
                        args.push(after.to_string());
                    }
                }
            }
        }

        // `-e` keeps leading-dash patterns from being parsed as flags.
        args.push("-e".to_string());
        args.push(input.pattern.clone());

        if recursive {
            if let Some(ref glob) = input.glob {
                for pattern in glob.split([',', ' ']).filter(|s| !s.is_empty()) {
                    let pattern = pattern.trim();
                    if let Some(stripped) = pattern.strip_prefix('!') {
                        args.push(format!("--exclude={}", stripped));
                    } else {
                        args.push(format!("--include={}", pattern));
                    }
                }
            }
        }

        args.push(search_target.to_string());
        args
    }

    async fn run_grep(
        backend: &dyn agent_contracts::backend::OperationBackend,
        args: Vec<String>,
        cwd: BackendPath,
        output_mode: OutputMode,
        timeout_ms: Option<u64>,
        head_limit: u32,
        offset: u32,
    ) -> Result<(Vec<String>, bool), String> {
        let collector = Arc::new(BoundedLineCollector::for_rg_mode(
            head_limit,
            offset,
            output_mode,
        ));
        let sink: Arc<dyn LineSink> = Arc::clone(&collector) as Arc<dyn LineSink>;

        let result = backend
            .exec()
            .exec_streaming(
                ExecRequest {
                    command: "grep".to_string(),
                    args,
                    cwd: Some(cwd),
                    timeout_ms,
                    ..Default::default()
                },
                sink,
            )
            .await
            .map_err(|e| format!("Failed to execute grep via backend exec_streaming: {}", e))?;

        if result.timed_out {
            return Err(search_timeout("grep", timeout_ms));
        }

        if !(result.exit_code == Some(0) || result.exit_code == Some(1) || result.stopped_early) {
            return Err(format!(
                "grep exited with code {:?}: {}",
                result.exit_code,
                String::from_utf8_lossy(result.stderr.as_slice())
            ));
        }

        if result.stream_truncated {
            return Err(
                "grep output exceeded the 16 MiB stream limit; narrow the search path or pattern"
                    .to_string(),
            );
        }

        let collector_capped = result.stopped_early;
        let lines = match Arc::try_unwrap(collector) {
            Ok(c) => c.into_lines(),
            Err(_) => panic!("BoundedLineCollector Arc must be unique after exec_streaming"),
        };
        // `grep -rc` emits `path:0` for non-matching files; ripgrep's
        // `--count-matches` omits them. Drop zero-count lines in Count mode.
        let lines: Vec<String> = if matches!(output_mode, OutputMode::Count) {
            lines
                .into_iter()
                .filter(|line| {
                    line.rsplit_once(':')
                        .and_then(|(_, count)| count.parse::<u64>().ok())
                        .map(|c| c != 0)
                        .unwrap_or(true)
                })
                .collect()
        } else {
            lines
        };
        Ok((lines, collector_capped))
    }

    async fn resolve_result_path(
        backend: &dyn agent_contracts::backend::OperationBackend,
        cwd: &BackendPath,
        raw_path: &str,
    ) -> Result<BackendPath, String> {
        timed_on_backend(
            backend,
            "grep resolve_result_path",
            backend.paths().resolve_path(ResolvePathRequest {
                raw_path: raw_path.to_string(),
                base: ResolveBase::Explicit(cwd.clone()),
            }),
        )
        .await
        .map_err(|e| format!("Failed to resolve grep result path: {}", e))
    }

    async fn call_inner(
        &self,
        input: &GrepInput,
        resolved_target: &ResolvedSearchTarget,
        backend: &std::sync::Arc<dyn agent_contracts::backend::OperationBackend>,
    ) -> Result<GrepOutput, String> {
        let output_mode = input.output_mode.unwrap_or(OutputMode::FilesWithMatches);
        // One resolved value feeds the streaming sink cap, `apply_head_limit`,
        // and the truncation flag — see `resolve_head_limit` for the remap
        // semantics (`0` / above-cap → `ABSOLUTE_HARD_CAP`).
        let head_limit = resolve_head_limit(input);
        let offset = input.offset.unwrap_or(0);
        let timeout_ms = input
            .timeout
            .or_else(|| self.timeout.value(default_timeout_ms));

        let client_backend = backend.requires_text_files();
        let search_target = &resolved_target.search_target;
        let rg_args = Self::build_rg_args(input, search_target);
        let rg_args = if client_backend {
            terminate_options(rg_args)
        } else {
            rg_args
        };
        // Compute a single wall-clock deadline for the whole search so the
        // `rg`→`grep` fallback path cannot double the hang: the fallback only
        // spends the *remaining* budget, and is skipped entirely once `rg`
        // exhausted it (e.g. a timed-out `rg` would just time out `grep` too,
        // slower, for no benefit).
        let deadline =
            timeout_ms.and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms)));
        // `collector_capped` — cap semantics and the `FilesWithMatches`
        // truncation-detection use are documented on `run_rg`'s return
        // value; the `run_grep` fallback reports the same flag.
        let (lines, collector_capped) = match Self::run_rg(
            backend.as_ref(),
            rg_args,
            resolved_target.cwd.clone(),
            timeout_ms,
            head_limit,
            offset,
            output_mode,
        )
        .await
        {
            Ok((lines, capped)) => (lines, capped),
            Err(RgError::OutputTruncated) => return Err(
                "grep output exceeded the 16 MiB stream limit; narrow the search path or pattern"
                    .into(),
            ),
            Err(RgError::Failed(message)) if client_backend => return Err(message),
            Err(rg_err) => {
                // `rg` is missing or errored; fall back to GNU `grep`, which is
                // present in environments (e.g. SWE-bench containers) that lack
                // ripgrep. Without this the tool fails on every call there.
                let grep_timeout = match deadline {
                    None => None,
                    Some(end) => {
                        let remaining = end.saturating_duration_since(Instant::now()).as_millis();
                        if remaining == 0 {
                            return Err(format!(
                                "search failed (rg: {rg_err}); no time budget left for grep fallback"
                            ));
                        }
                        Some(remaining as u64)
                    }
                };
                if client_backend && (input.multiline.unwrap_or(false) || input.file_type.is_some())
                {
                    return Err(
                        "client ripgrep is required for multiline or file type filters".into(),
                    );
                }
                let grep_args = Self::build_grep_args(input, search_target);
                let grep_args = if client_backend {
                    terminate_options(grep_args)
                } else {
                    grep_args
                };
                let (lines, collector_capped) = Self::run_grep(
                    backend.as_ref(),
                    grep_args,
                    resolved_target.cwd.clone(),
                    output_mode,
                    grep_timeout,
                    head_limit,
                    offset,
                )
                .await
                .map_err(|grep_err| {
                    format!("search failed (rg: {rg_err}) (grep fallback: {grep_err})")
                })?;
                (lines, collector_capped)
            }
        };

        match output_mode {
            OutputMode::Content => {
                let (limited_lines, applied_limit) =
                    Self::content_page(lines, head_limit, offset, collector_capped);
                let num_lines = limited_lines.len();

                let mut output = GrepOutput::new(OutputMode::Content)
                    .with_content(limited_lines.join("\n"), num_lines);

                if let Some(lim) = applied_limit {
                    output = output.with_limit(lim);
                }

                if offset > 0 {
                    output = output.with_offset(offset);
                }

                Ok(output)
            }
            OutputMode::Count => {
                let (limited_lines, applied_limit) =
                    Self::content_page(lines, head_limit, offset, collector_capped);

                let mut total_matches = 0usize;
                let mut file_count = 0usize;
                let mut content_lines = Vec::new();

                for line in &limited_lines {
                    if let Some((_, count_str)) = line.rsplit_once(':') {
                        if let Ok(count) = count_str.parse::<usize>() {
                            total_matches += count;
                            file_count += 1;
                        }
                    }
                    content_lines.push(line.clone());
                }

                let mut output = GrepOutput::new(OutputMode::Count).with_count(
                    total_matches,
                    file_count,
                    content_lines.join("\n"),
                );

                if let Some(lim) = applied_limit {
                    output = output.with_limit(lim);
                }

                if offset > 0 {
                    output = output.with_offset(offset);
                }

                Ok(output)
            }
            OutputMode::FilesWithMatches => {
                // Stat all matched files concurrently via a `JoinSet` so the
                // resolve + stat syscalls run in parallel (the previous
                // sequential loop blocked for N syscalls in series on slow
                // disks/network mounts). A semaphore bounds concurrency to
                // avoid flooding the blocking pool on large match sets.
                let stat_permits = Arc::new(tokio::sync::Semaphore::new(
                    STAT_CONCURRENCY_LIMIT.min(lines.len().max(1)),
                ));
                let mut join_set = tokio::task::JoinSet::new();
                for line in lines.iter().cloned() {
                    let backend_ref = Arc::clone(backend);
                    let cwd = resolved_target.cwd.clone();
                    let permit_source = Arc::clone(&stat_permits);
                    join_set.spawn(async move {
                        let _permit = permit_source
                            .acquire()
                            .await
                            .map_err(|e| format!("stat semaphore closed: {e}"))?;
                        let resolved_path =
                            Self::resolve_result_path(backend_ref.as_ref(), &cwd, &line).await?;
                        let stat = timed_on_backend(
                            backend_ref.as_ref(),
                            "grep result stat",
                            backend_ref.files().stat(&resolved_path),
                        )
                        .await
                        .map_err(|e| format!("Failed to stat grep result file: {}", e))?;
                        Ok::<_, String>((line, stat.modified_at.unwrap_or(SystemTime::UNIX_EPOCH)))
                    });
                }

                let mut files_with_mtime: Vec<(String, SystemTime)> =
                    Vec::with_capacity(lines.len());
                while let Some(res) = join_set.join_next().await {
                    match res {
                        Ok(Ok(value)) => files_with_mtime.push(value),
                        Ok(Err(e)) => return Err(e),
                        Err(join_error) => {
                            return Err(format!("stat task panicked: {join_error}"));
                        }
                    }
                }

                // Bounded top-K via a min-heap of size `head_limit + offset`.
                // O(N log K) vs. O(N log N) for a full sort, and the
                // intermediate Vec is bounded to K. `head_limit == 0` is
                // unreachable here (`resolve_head_limit` remaps it to
                // `ABSOLUTE_HARD_CAP` before `call_inner` dispatches); the
                // branch is defensive only.
                let total_matches = files_with_mtime.len();
                let want_k = if head_limit == 0 {
                    total_matches
                } else {
                    (head_limit as usize).saturating_add(offset as usize)
                };
                // Cap capacity at items we'll actually keep — `want_k` may
                // be much larger than `total_matches`.
                let heap_cap = want_k.min(total_matches).saturating_add(1).max(1);
                let mut heap: BinaryHeap<Reverse<(SystemTime, String)>> =
                    BinaryHeap::with_capacity(heap_cap);
                for (file, mtime) in files_with_mtime {
                    heap.push(Reverse((mtime, file)));
                    if want_k > 0 && heap.len() > want_k {
                        heap.pop();
                    }
                }
                let mut top_k: Vec<(SystemTime, String)> = Vec::with_capacity(heap.len());
                while let Some(Reverse((mtime, file))) = heap.pop() {
                    top_k.push((mtime, file));
                }
                // BinaryHeap::pop returns largest first → top_k is oldest-first;
                // reverse for newest-first.
                top_k.reverse();

                let skipped = top_k.len().min(offset as usize);
                let limited_files: Vec<String> = top_k
                    .into_iter()
                    .skip(skipped)
                    .map(|(_, file)| file)
                    .collect();

                let num_files = limited_files.len();
                let was_truncated = Self::files_with_matches_truncated(
                    head_limit,
                    total_matches,
                    want_k,
                    collector_capped,
                );
                let applied_limit = if was_truncated {
                    Some(head_limit)
                } else {
                    None
                };

                let mut output = GrepOutput::new(OutputMode::FilesWithMatches)
                    .with_files(limited_files, num_files);

                if let Some(lim) = applied_limit {
                    output = output.with_limit(lim);
                }

                if offset > 0 {
                    output = output.with_offset(offset);
                }

                Ok(output)
            }
        }
    }

    fn apply_head_limit<T>(items: Vec<T>, limit: u32, offset: u32) -> (Vec<T>, Option<u32>) {
        if limit == 0 {
            return (items.into_iter().skip(offset as usize).collect(), None);
        }

        let offset = offset as usize;
        let limit = limit as usize;
        let items_len = items.len();

        if offset >= items_len {
            return (Vec::new(), None);
        }

        let remaining = items_len - offset;
        let was_truncated = remaining > limit;
        let sliced: Vec<T> = items.into_iter().skip(offset).take(limit).collect();
        let applied_limit = if was_truncated {
            Some(limit as u32)
        } else {
            None
        };

        (sliced, applied_limit)
    }

    /// Truncation detection for FilesWithMatches: true when
    /// `total_matches > want_k` OR the collector capped (actual
    /// matches exceed `ABSOLUTE_HARD_CAP` but `total_matches == cap`).
    /// `head_limit == 0` is unreachable via `call_inner` (remapped to
    /// `ABSOLUTE_HARD_CAP` by `resolve_head_limit`); the guard is
    /// defensive only.
    fn files_with_matches_truncated(
        head_limit: u32,
        total_matches: usize,
        want_k: usize,
        collector_capped: bool,
    ) -> bool {
        head_limit > 0 && (total_matches > want_k || collector_capped)
    }

    /// Content/Count paging + truncation flag. `apply_head_limit`'s +1
    /// sentinel cannot see the `content_window` clamp — deep paging (an
    /// `offset` that consumes most of the clamped window, or exceeds it)
    /// can leave `remaining <= head_limit` or an empty page while matches
    /// exist beyond the window — so OR the collector's early-stop signal
    /// in, mirroring `files_with_matches_truncated`. When the window was
    /// clamped (`head_limit + offset > ABSOLUTE_HARD_CAP`), the reported
    /// limit is the binding cap `ABSOLUTE_HARD_CAP` rather than the page
    /// size, so a paging loop can tell "page truncated, keep paging"
    /// apart from "window exhausted, narrow `path`/`glob`".
    fn content_page(
        lines: Vec<String>,
        head_limit: u32,
        offset: u32,
        collector_capped: bool,
    ) -> (Vec<String>, Option<u32>) {
        let (limited, sentinel_limit) = Self::apply_head_limit(lines, head_limit, offset);
        let applied_limit = match sentinel_limit {
            Some(limit) => Some(limit),
            None if collector_capped => {
                if head_limit.saturating_add(offset) > ABSOLUTE_HARD_CAP {
                    Some(ABSOLUTE_HARD_CAP)
                } else {
                    Some(head_limit)
                }
            }
            None => None,
        };
        (limited, applied_limit)
    }
}

fn search_timeout(command: &str, timeout_ms: Option<u64>) -> String {
    let elapsed = timeout_ms.map_or_else(String::new, |ms| format!(" after {ms}ms"));
    format!("{command} timed out{elapsed}; narrow the search path, tighten the pattern, or pass a larger `timeout`")
}

impl Default for GrepExecutor {
    fn default() -> Self {
        Self::new(Arc::new(GrepToolSpec::new()))
    }
}

#[async_trait]
impl ToolExecutor for GrepExecutor {
    fn spec(&self) -> &dyn ToolSpecView {
        self.spec.as_ref()
    }

    async fn invoke(
        &self,
        call: &FinalToolCall,
        runtime: &dyn RuntimeView,
    ) -> Result<ToolExecutorOutput, ToolExecutionError> {
        let input: GrepInput = serde_json::from_value(call.input.clone()).map_err(|e| {
            ToolExecutionError::ExecutionFailed {
                message: format!("Failed to parse input: {}", e),
            }
        })?;

        let validation_result =
            validation::validate_input(&input, self.timeout.value(max_timeout_ms));
        if !validation_result.result {
            let error_message = validation_result
                .message
                .unwrap_or_else(|| "Validation failed".to_string());
            let error_code = validation_result.error_code.unwrap_or(0);

            return Ok(ToolExecutorOutput::Completed {
                raw_outcome: RawToolOutcome::Error {
                    message: format!("[error_code={}] {}", error_code, error_message),
                },
            });
        }

        let backend = match runtime.operation_backend() {
            Some(backend) => backend,
            None => {
                return Ok(ToolExecutorOutput::Completed {
                    raw_outcome: RawToolOutcome::Error {
                        message: "grep requires operation backend access, but none is configured"
                            .to_string(),
                    },
                });
            }
        };

        let resolved_target = Self::resolve_search_target(input.path.as_deref(), &*backend)
            .await
            .map_err(|e| ToolExecutionError::ExecutionFailed { message: e })?;

        match self.call_inner(&input, &resolved_target, &backend).await {
            Ok(output) => {
                let json = super::super::super::result_json(&output, backend.requires_text_files())
                    .map_err(|e| ToolExecutionError::ExecutionFailed {
                        message: format!("Failed to serialize output: {}", e),
                    })?;
                Ok(ToolExecutorOutput::Completed {
                    raw_outcome: RawToolOutcome::Success { output: json },
                })
            }
            Err(e) => Ok(ToolExecutorOutput::Completed {
                raw_outcome: RawToolOutcome::Error { message: e },
            }),
        }
    }
}

/// State shared between [`BoundedLineCollector::on_line`] calls. Lives
/// behind a `Mutex` so the sink is `Send + Sync` (required by
/// `Arc<dyn LineSink>`).
#[derive(Default)]
struct BoundedCollectorState {
    kept: Vec<String>,
    kept_bytes: usize,
}

/// [`LineSink`] that bounds collected stdout to a fixed number of lines.
/// `max_keep` is `content_window(head_limit, offset)` for Content/Count, or
/// `MAX_COLLECTION_WINDOW` for FilesWithMatches. Never pre-skips `offset`
/// at the stream level — pagination is applied downstream by
/// `apply_head_limit`, so skipping here too would double-skip.
struct BoundedLineCollector {
    max_keep: usize,
    max_bytes: usize,
    inner: Mutex<BoundedCollectorState>,
}

impl BoundedLineCollector {
    fn new(max_keep: usize) -> Self {
        Self {
            max_keep,
            max_bytes: MAX_COLLECTION_BYTES,
            inner: Mutex::new(BoundedCollectorState::default()),
        }
    }

    /// `max_keep = content_window(head_limit, offset)`. The +1 sentinel lets
    /// `apply_head_limit` detect truncation; `offset` is included so
    /// downstream `skip(offset).take(limit)` works in one pass.
    fn for_head_limit(head_limit: u32, offset: u32) -> Self {
        // Defensive: `head_limit: 0` is remapped by `resolve_head_limit`
        // before reaching here; mirror it so a future caller can't shrink
        // the window.
        let effective_head_limit = if head_limit == 0 {
            ABSOLUTE_HARD_CAP
        } else {
            head_limit
        };
        Self::new(content_window(effective_head_limit, offset) as usize)
    }

    /// FilesWithMatches: widen to `MAX_COLLECTION_WINDOW` so the
    /// downstream mtime top-K sort sees the full match set. Capping at
    /// `head_limit + 1` would truncate rg's traversal-order prefix
    /// before mtime ranking.
    fn for_rg_mode(head_limit: u32, offset: u32, output_mode: OutputMode) -> Self {
        match output_mode {
            OutputMode::FilesWithMatches => Self::new(MAX_COLLECTION_WINDOW as usize),
            OutputMode::Content | OutputMode::Count => Self::for_head_limit(head_limit, offset),
        }
    }

    /// Take ownership of collected lines. Panics if the `Arc` is not
    /// unique (i.e. the backend's reader task is still alive) — that
    /// would be a contract violation by the backend.
    fn into_lines(self) -> Vec<String> {
        self.inner
            .into_inner()
            .expect("BoundedLineCollector mutex poisoned")
            .kept
    }
}

impl LineSink for BoundedLineCollector {
    fn on_line(&self, line: &str) -> bool {
        let mut guard = self
            .inner
            .lock()
            .expect("BoundedLineCollector mutex poisoned");
        if guard.kept.len() >= self.max_keep {
            return false;
        }
        let normalized = normalize_collected_line(line);
        if guard.kept_bytes.saturating_add(normalized.len()) > self.max_bytes {
            return false;
        }
        guard.kept_bytes += normalized.len();
        guard.kept.push(normalized);
        true
    }
}

/// Normalize one collected line: strip `\r` and bound its byte length.
///
/// Do NOT pre-skip `offset` here — pagination is applied downstream by
/// `apply_head_limit`.
fn normalize_collected_line(line: &str) -> String {
    if line.len() <= MAX_COLLECTED_LINE_BYTES {
        return line.replace('\r', "");
    }
    let mut end = MAX_COLLECTED_LINE_BYTES;
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    let mut normalized = line[..end].replace('\r', "");
    normalized.push_str(" [...grep: line truncated at 1 MiB...]");
    normalized
}

#[cfg(test)]
#[path = "../../../../../../../tests/unit/tool/impl/builtin/grep/executor/backend_test.rs"]
mod tests;
