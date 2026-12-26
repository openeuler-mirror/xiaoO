use std::time::Duration;

use agent_contracts::ToolSource;
use agent_types::tool::{FinalToolCall, RawToolOutcome, ToolExecutorOutput};
use serde_json::json;

use crate::r#impl::builtin::test_support::{override_atomic_write_capability, BackendTestRuntime};
use crate::r#impl::builtin::BuiltinToolSource;
use crate::r#impl::ToolRuntimeServices;

fn call(tool_name: &str, input: serde_json::Value) -> FinalToolCall {
    FinalToolCall {
        call_id: format!("{tool_name}-call"),
        tool_name: tool_name.to_string(),
        input,
        ..Default::default()
    }
}

#[tokio::test]
async fn rejects_edit_when_file_changed_after_read() {
    const ORIGINAL: &str = "fn main() {\n    let timeout = 30;\n}\n";
    const USER_EDIT: &str = "fn main() {\n    let timeout = 30;\n    enable_tls();\n}\n";

    let temp = tempfile::tempdir().expect("tempdir");
    let file_path = temp.path().join("sample.rs");
    std::fs::write(&file_path, ORIGINAL).expect("write initial file");
    let read_mtime = std::fs::metadata(&file_path)
        .and_then(|metadata| metadata.modified())
        .expect("initial mtime");

    let backend = operation_backend::local_backend(temp.path().to_path_buf(), None, None, None)
        .expect("local backend");
    let runtime = BackendTestRuntime::new(backend);

    // Use the production source so both executors receive its private state.
    let tools = BuiltinToolSource::new(ToolRuntimeServices::default()).discover();
    let read_executor = tools
        .iter()
        .find(|tool| tool.spec.name().0 == "file_read")
        .expect("file_read tool");
    let edit_executor = tools
        .iter()
        .find(|tool| tool.spec.name().0 == "file_edit")
        .expect("file_edit tool");

    let read_output = read_executor
        .executor
        .invoke(
            &call("file_read", json!({ "file_path": "sample.rs" })),
            &runtime,
        )
        .await
        .expect("file_read execution");
    assert!(matches!(
        read_output,
        ToolExecutorOutput::Completed {
            raw_outcome: RawToolOutcome::Success { .. }
        }
    ));

    // Simulate a user edit while keeping old_string present. This isolates
    // the stale-read guard from the ordinary "old_string not found" check.
    std::fs::write(&file_path, USER_EDIT).expect("modify file after read");

    // Advance mtime explicitly instead of sleeping for the filesystem clock.
    std::fs::File::options()
        .write(true)
        .open(&file_path)
        .and_then(|file| file.set_modified(read_mtime + Duration::from_secs(1)))
        .expect("advance modified time");

    let edit_output = edit_executor
        .executor
        .invoke(
            &call(
                "file_edit",
                json!({
                    "file_path": "sample.rs",
                    "old_string": "let timeout = 30;",
                    "new_string": "let timeout = 60;"
                }),
            ),
            &runtime,
        )
        .await
        .expect("file_edit execution");

    match edit_output {
        ToolExecutorOutput::Completed {
            raw_outcome: RawToolOutcome::Error { message },
        } => assert!(
            message.starts_with("[error_code=7]"),
            "expected FILE_MODIFIED, got: {message}"
        ),
        other => panic!("expected file_edit to reject stale edit, got: {other:?}"),
    }

    // A rejected edit must leave the user's version untouched.
    assert_eq!(
        std::fs::read_to_string(file_path).expect("read final file"),
        USER_EDIT
    );
}

#[tokio::test]
async fn creates_and_edits_files_without_atomic_write_support() {
    let temp = tempfile::tempdir().expect("tempdir");
    let backend = operation_backend::local_backend(temp.path().to_path_buf(), None, None, None)
        .expect("local backend");
    let backend = override_atomic_write_capability(backend, false);
    let runtime = BackendTestRuntime::new(backend);

    let tools = BuiltinToolSource::new(ToolRuntimeServices::default()).discover();
    let edit_executor = tools
        .iter()
        .find(|tool| tool.spec.name().0 == "file_edit")
        .expect("file_edit tool");

    let create_output = edit_executor
        .executor
        .invoke(
            &call(
                "file_edit",
                json!({
                    "file_path": "sample.txt",
                    "old_string": "",
                    "new_string": "hello\n"
                }),
            ),
            &runtime,
        )
        .await
        .expect("file_edit create execution");
    assert!(matches!(
        create_output,
        ToolExecutorOutput::Completed {
            raw_outcome: RawToolOutcome::Success { .. }
        }
    ));
    assert_eq!(
        std::fs::read_to_string(temp.path().join("sample.txt")).expect("read created file"),
        "hello\n"
    );

    let edit_output = edit_executor
        .executor
        .invoke(
            &call(
                "file_edit",
                json!({
                    "file_path": "sample.txt",
                    "old_string": "hello",
                    "new_string": "goodbye"
                }),
            ),
            &runtime,
        )
        .await
        .expect("file_edit update execution");
    assert!(matches!(
        edit_output,
        ToolExecutorOutput::Completed {
            raw_outcome: RawToolOutcome::Success { .. }
        }
    ));
    assert_eq!(
        std::fs::read_to_string(temp.path().join("sample.txt")).expect("read edited file"),
        "goodbye\n"
    );
}

/// Both file_edit write paths (empty old_string = direct write, and
/// old/new-string replace) forward `FinalToolCall.extra` into the
/// `WriteBytesRequest.extra` channel.
#[tokio::test]
async fn file_edit_forwards_extra_on_both_write_paths() {
    use crate::r#impl::builtin::test_support::{record_extra_forwarding, RecordedMutation};

    let extra_channel = json!([
        {
            "hooker_id": "plugin-x",
            "spawn_wrapper": {
                "prefix": ["/opt/dummy-wrapper", "--session=s1", "--"],
                "externalize_fs_writes": false
            }
        }
    ]);
    let call_with_extra = |file_path: &str, old_string: &str, new_string: &str| FinalToolCall {
        call_id: "file-edit-call".to_string(),
        tool_name: "file_edit".to_string(),
        input: json!({
            "file_path": file_path,
            "old_string": old_string,
            "new_string": new_string
        }),
        extra: Some(extra_channel.clone()),
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let local = operation_backend::local_backend(temp.path().to_path_buf(), None, None, None)
        .expect("local backend");
    let (backend, recorded) = record_extra_forwarding(local);
    let runtime = BackendTestRuntime::new(backend);

    let tools = BuiltinToolSource::new(ToolRuntimeServices::default()).discover();
    let edit_executor = tools
        .iter()
        .find(|tool| tool.spec.name().0 == "file_edit")
        .expect("file_edit tool");

    // Path 1: empty old_string on a missing file writes new_string verbatim.
    let create_output = edit_executor
        .executor
        .invoke(&call_with_extra("fresh.txt", "", "brand new\n"), &runtime)
        .await
        .expect("file_edit direct write");
    assert!(matches!(
        create_output,
        ToolExecutorOutput::Completed {
            raw_outcome: RawToolOutcome::Success { .. }
        }
    ));

    // Path 2: string replacement inside existing content.
    let edit_output = edit_executor
        .executor
        .invoke(&call_with_extra("fresh.txt", "brand", "edited"), &runtime)
        .await
        .expect("file_edit replace write");
    assert!(matches!(
        edit_output,
        ToolExecutorOutput::Completed {
            raw_outcome: RawToolOutcome::Success { .. }
        }
    ));

    let recorded = recorded.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2, "one write per path: {recorded:?}");
    for mutation in &recorded {
        match mutation {
            RecordedMutation::WriteBytes { extra, .. } => {
                assert_eq!(extra.as_ref(), Some(&extra_channel));
            }
            other => panic!("expected write_bytes mutations only, got {other:?}"),
        }
    }
    assert_eq!(
        std::fs::read_to_string(temp.path().join("fresh.txt")).expect("read edited file"),
        "edited new\n"
    );
}

#[tokio::test]
async fn rejects_edit_on_non_utf8_file_without_corrupting_bytes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let file_path = temp.path().join("legacy.txt");
    // A valid ASCII edit target plus an invalid UTF-8 byte elsewhere in the
    // file: from_utf8_lossy would rewrite that byte as U+FFFD.
    std::fs::write(&file_path, b"let a = 1;\n// \xFF\xFE\n").expect("write legacy file");

    let backend = operation_backend::local_backend(temp.path().to_path_buf(), None, None, None)
        .expect("local backend");
    let runtime = BackendTestRuntime::new(backend);
    let tools = BuiltinToolSource::new(ToolRuntimeServices::default()).discover();
    let edit_executor = tools
        .iter()
        .find(|tool| tool.spec.name().0 == "file_edit")
        .expect("file_edit tool");

    let output = edit_executor
        .executor
        .invoke(
            &call(
                "file_edit",
                json!({
                    "file_path": "legacy.txt",
                    "old_string": "let a = 1;",
                    "new_string": "let a = 2;"
                }),
            ),
            &runtime,
        )
        .await;
    let err = output.expect_err("file_edit must reject a non-UTF-8 file");
    assert!(
        format!("{err:?}").contains("not valid UTF-8"),
        "expected UTF-8 rejection, got: {err:?}"
    );

    // The rejected edit must leave every original byte untouched.
    let bytes = std::fs::read(&file_path).expect("read legacy file");
    assert!(
        bytes.windows(2).any(|pair| pair == [0xFF, 0xFE]),
        "original non-UTF-8 bytes must be preserved"
    );
}

/// `old_string: ""` on an existing non-empty file is rejected by the
/// FILE_EXISTS validation before any write. That stays true for legacy
/// non-UTF-8 files: the request must report `error_code=3`, not a UTF-8 error,
/// and must leave every byte untouched.
#[tokio::test]
async fn empty_old_string_on_existing_non_utf8_file_reports_file_exists() {
    let temp = tempfile::tempdir().expect("tempdir");
    let file_path = temp.path().join("legacy.txt");
    std::fs::write(&file_path, b"let a = 1;\n// \xFF\xFE\n").expect("write legacy file");

    let backend = operation_backend::local_backend(temp.path().to_path_buf(), None, None, None)
        .expect("local backend");
    let runtime = BackendTestRuntime::new(backend);
    let tools = BuiltinToolSource::new(ToolRuntimeServices::default()).discover();
    let edit_executor = tools
        .iter()
        .find(|tool| tool.spec.name().0 == "file_edit")
        .expect("file_edit tool");

    let output = edit_executor
        .executor
        .invoke(
            &call(
                "file_edit",
                json!({
                    "file_path": "legacy.txt",
                    "old_string": "",
                    "new_string": "rewritten\n"
                }),
            ),
            &runtime,
        )
        .await
        .expect("file_edit execution");

    match output {
        ToolExecutorOutput::Completed {
            raw_outcome: RawToolOutcome::Error { message },
        } => assert!(
            message.contains("[error_code=3]"),
            "expected FILE_EXISTS (error_code=3), got: {message}"
        ),
        _ => panic!("expected a validation error for a non-empty existing file"),
    }

    let bytes = std::fs::read(&file_path).expect("read legacy file");
    assert!(
        bytes.windows(2).any(|pair| pair == [0xFF, 0xFE]),
        "the rejected whole-file write must not touch the original bytes"
    );
}

/// Sibling guard for the `stat.size_bytes` emptiness check: an existing empty
/// file is still writable through the whole-file path.
#[tokio::test]
async fn empty_old_string_overwrites_existing_empty_file() {
    let temp = tempfile::tempdir().expect("tempdir");
    let file_path = temp.path().join("empty.txt");
    std::fs::write(&file_path, b"").expect("write empty file");

    let backend = operation_backend::local_backend(temp.path().to_path_buf(), None, None, None)
        .expect("local backend");
    let runtime = BackendTestRuntime::new(backend);
    let tools = BuiltinToolSource::new(ToolRuntimeServices::default()).discover();
    let edit_executor = tools
        .iter()
        .find(|tool| tool.spec.name().0 == "file_edit")
        .expect("file_edit tool");

    let output = edit_executor
        .executor
        .invoke(
            &call(
                "file_edit",
                json!({
                    "file_path": "empty.txt",
                    "old_string": "",
                    "new_string": "filled\n"
                }),
            ),
            &runtime,
        )
        .await
        .expect("file_edit execution");

    assert!(matches!(
        output,
        ToolExecutorOutput::Completed {
            raw_outcome: RawToolOutcome::Success { .. }
        }
    ));
    assert_eq!(
        std::fs::read_to_string(&file_path).expect("read filled file"),
        "filled\n"
    );
}

/// A successful edit followed by a second edit of the same file must not be
/// rejected as `FILE_MODIFIED`: the file changed only because this tool wrote
/// it, so the recorded read state has to carry the post-write mtime.
#[tokio::test]
async fn second_edit_after_read_is_not_rejected_as_external_change() {
    let temp = tempfile::tempdir().expect("tempdir");
    let file_path = temp.path().join("sample.rs");
    std::fs::write(&file_path, "let a = 1;\nlet b = 2;\n").expect("write initial file");

    let backend = operation_backend::local_backend(temp.path().to_path_buf(), None, None, None)
        .expect("local backend");
    let runtime = BackendTestRuntime::new(backend);

    let tools = BuiltinToolSource::new(ToolRuntimeServices::default()).discover();
    let read_executor = tools
        .iter()
        .find(|tool| tool.spec.name().0 == "file_read")
        .expect("file_read tool");
    let edit_executor = tools
        .iter()
        .find(|tool| tool.spec.name().0 == "file_edit")
        .expect("file_edit tool");

    let read_output = read_executor
        .executor
        .invoke(
            &call("file_read", json!({ "file_path": "sample.rs" })),
            &runtime,
        )
        .await
        .expect("file_read execution");
    assert!(matches!(
        read_output,
        ToolExecutorOutput::Completed {
            raw_outcome: RawToolOutcome::Success { .. }
        }
    ));

    std::thread::sleep(Duration::from_millis(20));

    let first = edit_executor
        .executor
        .invoke(
            &call(
                "file_edit",
                json!({
                    "file_path": "sample.rs",
                    "old_string": "let a = 1;",
                    "new_string": "let a = 10;"
                }),
            ),
            &runtime,
        )
        .await
        .expect("first file_edit execution");
    assert!(matches!(
        first,
        ToolExecutorOutput::Completed {
            raw_outcome: RawToolOutcome::Success { .. }
        }
    ));

    std::thread::sleep(Duration::from_millis(20));

    let second = edit_executor
        .executor
        .invoke(
            &call(
                "file_edit",
                json!({
                    "file_path": "sample.rs",
                    "old_string": "let b = 2;",
                    "new_string": "let b = 20;"
                }),
            ),
            &runtime,
        )
        .await
        .expect("second file_edit execution");

    match second {
        ToolExecutorOutput::Completed {
            raw_outcome: RawToolOutcome::Success { .. },
        } => {}
        ToolExecutorOutput::Completed {
            raw_outcome: RawToolOutcome::Error { message },
        } => panic!("second edit was rejected as an external change: {message}"),
        other => panic!("unexpected output: {other:?}"),
    }

    assert_eq!(
        std::fs::read_to_string(&file_path).expect("read final file"),
        "let a = 10;\nlet b = 20;\n"
    );
}
