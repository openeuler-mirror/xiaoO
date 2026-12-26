use crate::backends::local::factory::local_backend;
use crate::test_support::test_workspace_root;
use agent_contracts::backend::capability::exec::LineSink;
use agent_contracts::backend::{capability::exec::ExecRequest, BackendPath};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::spawn_pipe_drainer;

/// Shared fixture for the pipe/streaming tests below: hold the process-group
/// lock, create the workspace, and stand up a bash backend plus its
/// single-thread runtime.
#[allow(clippy::type_complexity)]
fn locked_bash_backend(
    prefix: &str,
    name: &str,
) -> (
    std::sync::MutexGuard<'static, ()>,
    std::path::PathBuf,
    std::path::PathBuf,
    Arc<dyn agent_contracts::backend::OperationBackend>,
    tokio::runtime::Runtime,
) {
    let guard = crate::test_support::process_group_test_lock()
        .lock()
        .unwrap();
    let root = test_workspace_root(prefix, name);
    let workspace = root.join("workspace");
    let backend = local_backend(workspace.clone(), None, None, Some("bash".to_string())).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    (guard, root, workspace, backend, runtime)
}

/// Bash-shell exec request bound to the workspace cwd.
fn bash_request(workspace: &std::path::Path, command: &str, timeout_ms: u64) -> ExecRequest {
    ExecRequest {
        command: command.to_string(),
        args: vec![],
        shell: Some("bash".to_string()),
        cwd: Some(BackendPath::from_raw(
            workspace.to_string_lossy().into_owned(),
        )),
        timeout_ms: Some(timeout_ms),
        ..Default::default()
    }
}

// Regression test for the stdout-pipe deadlock: a background process spawned
// by the script (`sleep 3 &`) inherits bash's piped stdout and keeps its
// write end open for longer than the exec timeout. The old implementation
// only wrapped `child.wait()` in the timeout; bash exits almost instantly,
// then the subsequent unbounded `stdout_task.await` blocked until the
// background `sleep` finally exited (~3s) and released the pipe. With the
// fix, the post-exit drain is bounded by `DRAIN_GRACE` (1s), so exec returns
// promptly with the partial output captured before the drain gave up.
#[test]
fn exec_returns_promptly_when_background_process_holds_stdout_pipe() {
    let (_guard, root, workspace, backend, runtime) = locked_bash_backend("xiaoo-pipe-", "pipe");

    let start = Instant::now();
    let result = runtime
        .block_on(backend.exec().exec(bash_request(
            &workspace,
            "echo main-output; sleep 3 &",
            2_000,
        )))
        .unwrap();
    let elapsed = start.elapsed();

    assert_eq!(result.exit_code, Some(0));
    assert!(!result.timed_out, "should not hit the overall timeout");
    let out = String::from_utf8_lossy(result.stdout.as_slice());
    assert!(out.contains("main-output"), "captured stdout was: {out:?}");
    // The background `sleep 3` keeps the pipe open for 3s. The fix must
    // return within the ~1s drain grace, well before that — the old impl
    // returned only after ~3s.
    assert!(
        elapsed < Duration::from_secs(2),
        "exec took {elapsed:?}, expected to return within the drain grace (~1s)"
    );

    let _ = std::fs::remove_dir_all(root.as_path());
}

// When the background writer releases the pipe on its own *before* the
// drain grace elapses, the reader observes EOF normally and we capture the
// full stream including the background writer's output.
#[test]
fn exec_captures_background_output_when_writer_exits_within_grace() {
    let (_guard, root, workspace, backend, runtime) = locked_bash_backend("xiaoo-pipe-", "bg");

    // The background subshell writes three lines over ~0.3s then exits,
    // releasing the inherited stdout pipe. All of it should be captured.
    let result = runtime
        .block_on(backend.exec().exec(bash_request(
            &workspace,
            "echo main; ( for i in 1 2 3; do echo bg-$i; sleep 0.1; done ) & echo done",
            5_000,
        )))
        .unwrap();

    assert_eq!(result.exit_code, Some(0));
    let out = String::from_utf8_lossy(result.stdout.as_slice());
    assert!(out.contains("main"), "stdout was: {out:?}");
    assert!(out.contains("done"), "stdout was: {out:?}");
    assert!(out.contains("bg-1"), "stdout was: {out:?}");
    assert!(out.contains("bg-3"), "stdout was: {out:?}");

    let _ = std::fs::remove_dir_all(root.as_path());
}

// The non-streaming path used by the bash tool must also bound its stdout
// buffer. Without this cap, `cat` on a multi-GiB file allocates the whole
// file before `window_stream` gets a chance to truncate it.
#[test]
fn exec_caps_oversized_stdout_and_marks_truncation() {
    let (_guard, root, workspace, backend, runtime) =
        locked_bash_backend("xiaoo-pipe-", "stdout-cap");

    let result = runtime
        .block_on(backend.exec().exec(bash_request(
            &workspace,
            // 20 MB of 'A', over the 16 MiB stream budget.
            "head -c 20000000 /dev/zero | tr '\\0' A",
            30_000,
        )))
        .unwrap();

    let out = String::from_utf8_lossy(&result.stdout);
    assert!(
        out.len() <= 16 * 1024 * 1024 + 200,
        "stdout must stop at the 16 MiB cap plus the marker, got {} bytes",
        out.len()
    );
    assert!(
        out.contains("xiaoo: output truncated"),
        "truncated stream must carry a visible marker"
    );
    assert!(
        result.stream_truncated,
        "buffered exec must report the hard stream cap"
    );

    let _ = std::fs::remove_dir_all(root.as_path());
}

// Streaming exec + line sink that returns `false` after N lines must
// (a) kill the child process group, (b) set `stopped_early = true`,
// (c) not buffer the remaining N+1..∞ lines into memory. This is the
// upstream throttle that bounds runaway `rg`/`grep` output before it
// ever reaches the downstream truncation layer in `agent_loop.rs`.
//
// We use `seq 1 1_000_000` as the producer (one million lines, takes
// seconds to fully emit) and a sink that stops after 5 lines. The
// streaming exec must return well before the producer finishes
// (otherwise this test would take seconds).
struct FiveLineCollector {
    kept: Mutex<Vec<String>>,
}
impl LineSink for FiveLineCollector {
    fn on_line(&self, line: &str) -> bool {
        let mut guard = self.kept.lock().unwrap();
        if guard.len() >= 5 {
            return false;
        }
        guard.push(line.to_string());
        true
    }
}

#[test]
fn exec_streaming_kills_child_when_sink_returns_false() {
    let (_guard, root, workspace, backend, runtime) = locked_bash_backend("xiaoo-stream-", "kill");

    let collector = Arc::new(FiveLineCollector {
        kept: Mutex::new(Vec::new()),
    });
    let sink: Arc<dyn LineSink> = Arc::clone(&collector) as Arc<dyn LineSink>;

    let start = Instant::now();
    let result = runtime
        .block_on(backend.exec().exec_streaming(
            // generous upper bound; we expect to return way before
            bash_request(&workspace, "seq 1 1000000", 30_000),
            sink,
        ))
        .unwrap();
    let elapsed = start.elapsed();

    // Sink asked for early termination — flag must be set.
    assert!(
        result.stopped_early,
        "stopped_early must be true when the sink returned false; got {result:?}"
    );

    // We must NOT have hit the overall timeout — that's the whole
    // point of streaming + early kill.
    assert!(
        !result.timed_out,
        "must not time out; expected to kill child after 5 lines"
    );

    // Bounded wall-clock: a million lines take seconds to emit
    // fully. The early-kill path should return in well under a
    // second (5 lines + process-group teardown ~300ms grace).
    assert!(
        elapsed < Duration::from_secs(5),
        "exec_streaming took {elapsed:?}, expected to return within seconds after early kill"
    );

    // Sink collected exactly 5 lines (the cap), no more — i.e. the
    // remaining 999,995 lines were never read into memory.
    let guard = collector.kept.lock().unwrap();
    assert_eq!(
        guard.len(),
        5,
        "collector must hold exactly 5 lines, got {}",
        guard.len()
    );
    assert_eq!(guard[0], "1");
    assert_eq!(guard[4], "5");

    // stdout in the result is empty — the sink owns collected state,
    // streaming bypassed the buffering.
    assert!(
        result.stdout.is_empty(),
        "streaming result.stdout must be empty (sink owns state); got {} bytes",
        result.stdout.len()
    );

    let _ = std::fs::remove_dir_all(root.as_path());
}

// Streaming exec with a sink that never returns `false` (consumer
// wants everything) must behave like the non-streaming `exec` —
// exit code is the child's natural exit, `stopped_early = false`,
// and the sink sees every line in order.
struct AllLinesCollector {
    kept: Mutex<Vec<String>>,
}
impl LineSink for AllLinesCollector {
    fn on_line(&self, line: &str) -> bool {
        self.kept.lock().unwrap().push(line.to_string());
        true
    }
}

#[test]
fn exec_streaming_drains_to_eof_when_sink_never_stops() {
    let (_guard, root, workspace, backend, runtime) = locked_bash_backend("xiaoo-stream-", "eof");

    let collector = Arc::new(AllLinesCollector {
        kept: Mutex::new(Vec::new()),
    });
    let sink: Arc<dyn LineSink> = Arc::clone(&collector) as Arc<dyn LineSink>;

    let result = runtime
        .block_on(backend.exec().exec_streaming(
            bash_request(&workspace, "printf 'a\\nb\\nc\\n'", 5_000),
            sink,
        ))
        .unwrap();

    // Child exited naturally → exit_code 0, no early kill.
    assert_eq!(result.exit_code, Some(0));
    assert!(!result.stopped_early);
    assert!(!result.timed_out);

    // Sink observed all 3 lines in order.
    let guard = collector.kept.lock().unwrap();
    assert_eq!(*guard, vec!["a", "b", "c"]);

    let _ = std::fs::remove_dir_all(root.as_path());
}

// tokio `Lines` strips the `\r` of a CRLF line; `read_bounded_line` must
// preserve that contract at the `exec_streaming` call site.
#[test]
fn exec_streaming_strips_crlf_before_handing_lines_to_sink() {
    let (_guard, root, workspace, backend, runtime) = locked_bash_backend("xiaoo-stream-", "crlf");

    let collector = Arc::new(AllLinesCollector {
        kept: Mutex::new(Vec::new()),
    });
    let sink: Arc<dyn LineSink> = Arc::clone(&collector) as Arc<dyn LineSink>;

    let result = runtime
        .block_on(backend.exec().exec_streaming(
            bash_request(&workspace, "printf 'a\\r\\nb\\r\\n'", 5_000),
            sink,
        ))
        .unwrap();

    assert_eq!(result.exit_code, Some(0));
    let guard = collector.kept.lock().unwrap();
    assert_eq!(
        *guard,
        vec!["a", "b"],
        "CRLF must be normalized to bare lines"
    );
    let _ = std::fs::remove_dir_all(root.as_path());
}

// A single output line far larger than the 1 MiB per-line budget must be
// delivered to the sink as a bounded prefix plus a truncation marker, not
// allocated in full. This is the regression test for the task-5264 OOM:
// GNU grep emitted a 354 MB single line, `BufReader::lines()` allocated all
// of it, and xiaoO aborted on a 1.3 GB allocation.
#[test]
fn exec_streaming_truncates_giant_single_line() {
    let (_guard, root, workspace, backend, runtime) =
        locked_bash_backend("xiaoo-stream-", "giant-line");

    let collector = Arc::new(AllLinesCollector {
        kept: Mutex::new(Vec::new()),
    });
    let sink: Arc<dyn LineSink> = Arc::clone(&collector) as Arc<dyn LineSink>;

    let result = runtime
        .block_on(backend.exec().exec_streaming(
            // 2 MB with no newline: well over the 1 MiB line budget.
            bash_request(&workspace, "head -c 2000000 /dev/zero | tr '\\0' A", 30_000),
            sink,
        ))
        .unwrap();

    assert!(!result.timed_out, "must finish before the timeout");
    assert!(
        !result.stopped_early,
        "2 MB is under the 16 MiB stream cap, so the stream must not be cut"
    );
    assert!(
        !result.stream_truncated,
        "a line-level cut must not be reported as a stream-level cap"
    );

    let guard = collector.kept.lock().unwrap();
    assert_eq!(guard.len(), 1, "the single line must still be delivered");
    assert!(
        guard[0].len() < 1_100_000,
        "line must be bounded to ~1 MiB, got {} bytes",
        guard[0].len()
    );
    assert!(
        guard[0].contains("xiaoo: line truncated"),
        "truncated line must carry a visible marker; got tail: {:?}",
        &guard[0][guard[0].len().saturating_sub(120)..]
    );

    let _ = std::fs::remove_dir_all(root.as_path());
}

// Even when the sink always says "keep going", the backend must stop at the
// 16 MiB total stream budget and kill the child, otherwise a command like
// `seq 1 5000000` would be buffered without bound.
struct DiscardSink;
impl LineSink for DiscardSink {
    fn on_line(&self, _line: &str) -> bool {
        true
    }
}

#[test]
fn exec_streaming_stops_at_total_stream_cap() {
    let (_guard, root, workspace, backend, runtime) =
        locked_bash_backend("xiaoo-stream-", "stream-cap");

    let start = Instant::now();
    let result = runtime
        .block_on(backend.exec().exec_streaming(
            // ~38 MB of short lines, well over the 16 MiB stream budget.
            bash_request(&workspace, "seq 1 5000000", 30_000),
            Arc::new(DiscardSink),
        ))
        .unwrap();

    assert!(
        result.stopped_early,
        "stream cap must stop the child early; got {result:?}"
    );
    assert!(
        result.stream_truncated,
        "the 16 MiB hard cap must be distinguishable from a sink stop; got {result:?}"
    );
    assert!(!result.timed_out, "must stop before the overall timeout");
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "stream cap should trigger quickly, took {:?}",
        start.elapsed()
    );

    let _ = std::fs::remove_dir_all(root.as_path());
}

// The pipe drainer must stop growing the shared buffer once it reaches the
// byte cap, but keep reading so the child does not block on a full pipe.
// This is the non-streaming counterpart of the bounded line reader: without
// it, `bash` executing `cat` on a multi-GiB file would buffer the whole file.
#[tokio::test]
async fn pipe_drainer_caps_buffer_but_keeps_draining() {
    let payload = vec![b'x'; 4096];
    let sink = Arc::new(Mutex::new(Vec::new()));
    let truncated = Arc::new(AtomicBool::new(false));

    let task = spawn_pipe_drainer(
        std::io::Cursor::new(payload),
        sink.clone(),
        1024,
        truncated.clone(),
    );
    task.await.unwrap();

    assert!(
        truncated.load(Ordering::Relaxed),
        "truncated flag must be set once bytes are discarded"
    );
    assert_eq!(
        sink.lock().unwrap().len(),
        1024,
        "buffer must stop at the byte cap"
    );
}
