//! `file_read` follows opencode's read semantics for text files:
//! - the file is paged with byte ranges and never materialised — no size
//!   rejection, `next` points at the line to continue from;
//! - a line larger than one page is never returned whole: the page carries only
//!   its 2000-character excerpt as `oversized`, with `next = line + 1`;
//! - a NUL byte inside the consumed range is reported as a binary file.

use agent_contracts::tool::source::DiscoveredTool;
use agent_contracts::ToolSource;
use agent_types::tool::{FinalToolCall, RawToolOutcome, ToolExecutorOutput};
use serde_json::json;

use crate::r#impl::builtin::file_read::readers::page::read_text_page_with_budget;
use crate::r#impl::builtin::test_support::BackendTestRuntime;
use crate::r#impl::builtin::BuiltinToolSource;
use crate::r#impl::ToolRuntimeServices;
use agent_contracts::backend::capability::filesystem::{
    OperationFileSystem, ReadBytesRequest, ReadRangeRequest,
};
use agent_contracts::backend::{BackendPath, OperationError, PathStat};

const PAGE_BYTES: usize = 50 * 1024;
const HUGE_LINE_CHARS: usize = 300_000;

fn call(file_path: &str) -> FinalToolCall {
    FinalToolCall {
        call_id: "file-read-call".to_string(),
        tool_name: "file_read".to_string(),
        input: json!({ "file_path": file_path }),
        extra: None,
    }
}

fn tools() -> Vec<DiscoveredTool> {
    BuiltinToolSource::new(ToolRuntimeServices::default()).discover()
}

fn file_read_tool() -> DiscoveredTool {
    tools()
        .into_iter()
        .find(|tool| tool.spec.name().0 == "file_read")
        .expect("file_read tool")
}

async fn invoke(file_path: &str, dir: &std::path::Path) -> ToolExecutorOutput {
    invoke_with(json!({ "file_path": file_path }), dir).await
}

async fn invoke_with(input: serde_json::Value, dir: &std::path::Path) -> ToolExecutorOutput {
    let local = operation_backend::local_backend(dir.to_path_buf(), None, None, None)
        .expect("local backend");
    let runtime = BackendTestRuntime::new(local);
    let tool = file_read_tool();
    tool.executor
        .invoke(
            &FinalToolCall {
                call_id: "file-read-call".to_string(),
                tool_name: "file_read".to_string(),
                input,
                extra: None,
            },
            &runtime,
        )
        .await
        .expect("file_read execution")
}

fn outcome_of(output: &ToolExecutorOutput) -> (&'static str, String) {
    match output {
        ToolExecutorOutput::Completed { raw_outcome } => match raw_outcome {
            RawToolOutcome::Success { output } => ("success", output.clone()),
            RawToolOutcome::Error { message } => ("error", message.clone()),
        },
        ToolExecutorOutput::Suspended { .. } => ("suspended", String::new()),
    }
}

/// A 30 MiB, 300k-line log is readable: one page comes back (~50 KiB) plus the
/// structured `next` line — the file is never rejected for its size.
#[tokio::test]
async fn file_read_pages_a_large_file_instead_of_refusing_it() {
    let temp = tempfile::tempdir().expect("tempdir");
    let log = temp.path().join("big.log");
    let line = "x".repeat(99) + "\n";
    std::fs::write(&log, line.repeat(300_000)).expect("write"); // ~30 MiB

    let (kind, output) = outcome_of(&invoke("big.log", temp.path()).await);
    println!("outcome={kind} payload={} B", output.len());

    assert_eq!(kind, "success", "a big text file must not be refused");
    assert!(
        output.len() < PAGE_BYTES * 2,
        "one page must stay bounded (got {} B)",
        output.len()
    );
    assert!(
        output.contains("\"next\":"),
        "page must expose the line to continue from"
    );
}

/// A single line bigger than a whole page becomes its 2000-character excerpt.
#[tokio::test]
async fn file_read_never_returns_an_oversized_line_whole() {
    let temp = tempfile::tempdir().expect("tempdir");
    let long = temp.path().join("oneline.log");
    std::fs::write(&long, "a".repeat(HUGE_LINE_CHARS)).expect("write");

    let (kind, output) = outcome_of(&invoke("oneline.log", temp.path()).await);
    println!("outcome={kind} payload={} B", output.len());

    assert_eq!(kind, "success");
    assert!(
        output.contains("\"oversized\":"),
        "oversized line must be reported structurally"
    );
    assert!(output.contains("\"line\":1"), "oversized line number");
    assert!(
        output.contains("larger than the 51200-byte page"),
        "content should explain the excerpt"
    );
    assert!(output.contains("offset=2"), "next offset after the line");
    assert!(
        output.len() < 10_000,
        "excerpt page must stay tiny, got {} B",
        output.len()
    );
}

/// NUL bytes mean the file is not text; opencode raises BinaryFileError here.
#[tokio::test]
async fn file_read_reports_binary_files() {
    let temp = tempfile::tempdir().expect("tempdir");
    let bin = temp.path().join("blob.log");
    std::fs::write(&bin, b"abc\0def").expect("write");

    let (kind, message) = outcome_of(&invoke("blob.log", temp.path()).await);
    println!("outcome={kind} message={message}");

    assert_eq!(kind, "error");
    assert!(
        message.contains("binary"),
        "error should call out the binary file, got: {message}"
    );
}

/// opencode decodes with `ignoreBOM: true`: a leading UTF-8 BOM must not leak
/// into the returned text or shift line numbers.
#[tokio::test]
async fn file_read_strips_a_leading_bom() {
    let temp = tempfile::tempdir().expect("tempdir");
    let bom = temp.path().join("bom.log");
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice(b"first\nsecond\n");
    std::fs::write(&bom, bytes).expect("write");

    let (kind, output) = outcome_of(&invoke("bom.log", temp.path()).await);
    println!("outcome={kind} payload={} B", output.len());

    assert_eq!(kind, "success");
    assert!(
        !output.contains('\u{feff}'),
        "leading BOM must not leak into content"
    );
    assert!(output.contains("first"), "line 1 must stay readable");
}

/// An offset past EOF used to echo the request back as the total line count
/// (`offset=99` on a 3-line file reported `totalLines: 99`), so a model was told
/// the file had 99 lines and got silent empty content with no way to correct.
#[tokio::test]
async fn file_read_reports_the_real_total_and_says_so_when_offset_is_past_eof() {
    let temp = tempfile::tempdir().expect("tempdir");
    std::fs::write(temp.path().join("three.log"), "a\nb\nc\n").expect("write");

    let (kind, output) = outcome_of(
        &invoke_with(
            json!({ "file_path": "three.log", "offset": 99 }),
            temp.path(),
        )
        .await,
    );
    println!("outcome={kind} payload={output}");

    assert_eq!(kind, "success");
    assert!(
        output.contains("\"totalLines\":3"),
        "total must be the real 3 lines, got: {output}"
    );
    assert!(
        output.contains("beyond end of file (3 lines)"),
        "empty content must explain that the offset is past EOF, got: {output}"
    );
    assert!(
        output.contains("\"content\":\"…[offset 99"),
        "the note must not start with blank lines, got: {output}"
    );
    assert!(output.contains("\"numLines\":0"), "no lines in this page");
    assert!(
        output.contains("\"startLine\":4"),
        "start line is clamped to the first line past the end, got: {output}"
    );
}

/// An empty file has zero lines — not the one implied by echoing `startLine`.
#[tokio::test]
async fn file_read_reports_zero_total_lines_for_an_empty_file() {
    let temp = tempfile::tempdir().expect("tempdir");
    std::fs::write(temp.path().join("empty.log"), "").expect("write");

    let (kind, output) = outcome_of(&invoke("empty.log", temp.path()).await);
    println!("outcome={kind} payload={output}");

    assert_eq!(kind, "success");
    assert!(
        output.contains("\"totalLines\":0"),
        "an empty file has 0 lines, got: {output}"
    );
}

/// A default read (no offset/limit) of a long file only delivers the first
/// page, so it must not be remembered as a "full read": the dedup notice would
/// otherwise claim the whole file is already in context.
#[tokio::test]
async fn a_default_read_of_a_long_file_is_not_booked_as_a_full_read() {
    let temp = tempfile::tempdir().expect("tempdir");
    let log = temp.path().join("big.log");
    std::fs::write(&log, ("x".repeat(99) + "\n").repeat(300_000)).expect("write");

    let local = operation_backend::local_backend(temp.path().to_path_buf(), None, None, None)
        .expect("local backend");
    let runtime = BackendTestRuntime::new(local);
    // Same tool instance both times: the dedup store lives on it.
    let tool = file_read_tool();
    let first = tool
        .executor
        .invoke(&call("big.log"), &runtime)
        .await
        .expect("first read");
    let second = tool
        .executor
        .invoke(&call("big.log"), &runtime)
        .await
        .expect("second read");
    let (kind1, payload1) = outcome_of(&first);
    let (kind2, payload2) = outcome_of(&second);
    println!("first={kind1} second={kind2} second_len={}", payload2.len());

    assert_eq!(kind2, "success");
    assert!(
        !payload2.contains("already in your context"),
        "a paged default read must not be suppressed as a full read, got: {payload2}"
    );
    assert!(
        payload1.contains("\"next\":") && payload2.contains("\"next\":"),
        "both reads deliver the first page and advertise the next offset"
    );
}

/// A backend whose `read_range` never returns: exactly the "stale mount parks
/// `seek`/`read` in `spawn_blocking`" case the review flagged. Before the fix
/// this call never came back; it must now fail within the per-call budget.
struct StuckBackend;

fn unused<T>() -> Result<T, OperationError> {
    Err(OperationError::Unsupported {
        message: "not used by the paging reader".into(),
    })
}

#[async_trait::async_trait]
impl OperationFileSystem for StuckBackend {
    async fn stat(&self, _path: &BackendPath) -> Result<PathStat, OperationError> {
        unused()
    }

    async fn read_bytes(&self, _request: ReadBytesRequest) -> Result<Vec<u8>, OperationError> {
        unused()
    }

    async fn read_range(&self, _request: ReadRangeRequest) -> Result<Vec<u8>, OperationError> {
        // Never resolves.
        std::future::pending::<Result<Vec<u8>, OperationError>>().await
    }

    async fn write_bytes(
        &self,
        _request: agent_contracts::backend::capability::filesystem::WriteBytesRequest,
    ) -> Result<agent_contracts::backend::capability::filesystem::WriteBytesOutcome, OperationError>
    {
        unused()
    }

    async fn create_dir_all(&self, _path: &BackendPath) -> Result<(), OperationError> {
        unused()
    }

    async fn temp_path(
        &self,
        _request: agent_contracts::backend::capability::filesystem::TempPathRequest,
    ) -> Result<BackendPath, OperationError> {
        unused()
    }
}

/// A backend that answers, but slowly and a dribble at a time: each call is
/// under its own budget while the *sum* would grow without bound.
struct DrippingBackend;

#[async_trait::async_trait]
impl OperationFileSystem for DrippingBackend {
    async fn stat(&self, _path: &BackendPath) -> Result<PathStat, OperationError> {
        unused()
    }

    async fn read_bytes(&self, _request: ReadBytesRequest) -> Result<Vec<u8>, OperationError> {
        unused()
    }

    async fn read_range(&self, _request: ReadRangeRequest) -> Result<Vec<u8>, OperationError> {
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        // No newline and no NUL: the page never fills, so the loop keeps asking.
        Ok(vec![b'x'; 64])
    }

    async fn write_bytes(
        &self,
        _request: agent_contracts::backend::capability::filesystem::WriteBytesRequest,
    ) -> Result<agent_contracts::backend::capability::filesystem::WriteBytesOutcome, OperationError>
    {
        unused()
    }

    async fn create_dir_all(&self, _path: &BackendPath) -> Result<(), OperationError> {
        unused()
    }

    async fn temp_path(
        &self,
        _request: agent_contracts::backend::capability::filesystem::TempPathRequest,
    ) -> Result<BackendPath, OperationError> {
        unused()
    }
}

#[tokio::test]
async fn a_stuck_read_range_is_cut_off_instead_of_hanging_forever() {
    let path = BackendPath::from_raw("/stuck.log");
    let started = std::time::Instant::now();
    let err =
        read_text_page_with_budget(&StuckBackend, &path, "/stuck.log", None, None, 150, 5_000)
            .await
            .expect_err("a never-returning read_range must time out");
    let elapsed = started.elapsed();
    println!("err={err} elapsed={elapsed:?}");

    assert!(
        err.to_string().contains("timed out after 150ms"),
        "error must name the read_range budget, got: {err}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(3),
        "the call must not hang, took {elapsed:?}"
    );
}

#[tokio::test]
async fn the_paging_loop_stops_at_the_total_budget() {
    let path = BackendPath::from_raw("/drip.log");
    let started = std::time::Instant::now();
    let err =
        read_text_page_with_budget(&DrippingBackend, &path, "/drip.log", None, None, 5_000, 120)
            .await
            .expect_err("the accumulated paging time must be bounded");
    let elapsed = started.elapsed();
    println!("err={err} elapsed={elapsed:?}");

    assert!(
        err.to_string().contains("paging budget"),
        "error must name the total paging budget, got: {err}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(3),
        "the loop must stop early, took {elapsed:?}"
    );
}
