use super::*;
use crate::backends::local::backend::LocalBackendState;
use crate::backends::local::policy::LocalBackendPolicy;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEST_ROOT: AtomicU64 = AtomicU64::new(0);

fn test_root() -> PathBuf {
    let sequence = NEXT_TEST_ROOT.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "xiaoo-local-fs-policy-{}-{sequence}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(root.as_path());
    std::fs::create_dir_all(root.join("workspace")).unwrap();
    std::fs::create_dir_all(root.join("outside")).unwrap();
    root.canonicalize().unwrap()
}

fn filesystem(root: &Path) -> LocalFileSystem {
    let workspace = root.join("workspace");
    let temp = workspace.join("tmp");
    std::fs::create_dir_all(temp.as_path()).unwrap();
    LocalFileSystem::new(Arc::new(LocalBackendState {
        backend_id: "local-test".to_string(),
        workspace_root: BackendPath::from_raw(workspace.display().to_string()),
        workspace_root_host: workspace.clone(),
        temp_root_host: temp.clone(),
        policy: LocalBackendPolicy::test_macos_seatbelt(
            vec![workspace.clone(), temp.clone()],
            vec![temp],
            false,
        ),
        ..Default::default()
    }))
}

#[test]
fn read_outside_policy_root_is_denied() {
    let root = test_root();
    let file = root.join("outside").join("secret.txt");
    std::fs::write(file.as_path(), b"secret").unwrap();
    let fs = filesystem(root.as_path());

    let result = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(fs.read_bytes(ReadBytesRequest {
            path: BackendPath::from_raw(file.display().to_string()),
        }));

    assert!(matches!(
        result,
        Err(OperationError::SandboxPolicyDenied { .. })
    ));
    let _ = std::fs::remove_dir_all(root.as_path());
}

#[test]
fn write_outside_writable_root_is_denied() {
    let root = test_root();
    let file = root.join("workspace").join("src.txt");
    let fs = filesystem(root.as_path());

    let result = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(fs.write_bytes(WriteBytesRequest {
            path: BackendPath::from_raw(file.display().to_string()),
            content: b"change".to_vec(),
            mode: WriteMode::Overwrite,
            extra: None,
        }));

    assert!(matches!(
        result,
        Err(OperationError::SandboxPolicyDenied { .. })
    ));
    let _ = std::fs::remove_dir_all(root.as_path());
}

#[cfg(unix)]
#[test]
fn stat_keeps_symlink_entry_semantics() {
    let root = test_root();
    let workspace = root.join("workspace");
    let target = workspace.join("target.txt");
    std::fs::write(target.as_path(), b"target").unwrap();
    let link = workspace.join("link.txt");
    std::os::unix::fs::symlink(target.as_path(), link.as_path()).unwrap();
    let fs = filesystem(root.as_path());

    let stat = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(fs.stat(&BackendPath::from_raw(link.display().to_string())))
        .unwrap();

    assert_eq!(stat.kind, Some(agent_contracts::backend::PathKind::Symlink));

    let loop_link = workspace.join("loop.txt");
    std::os::unix::fs::symlink("loop.txt", loop_link.as_path()).unwrap();
    let loop_stat = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(fs.stat(&BackendPath::from_raw(loop_link.display().to_string())))
        .expect("a symlink loop is still a stat-able entry");
    assert_eq!(
        loop_stat.kind,
        Some(agent_contracts::backend::PathKind::Symlink)
    );

    let dangling = workspace.join("dangling.txt");
    std::os::unix::fs::symlink(workspace.join("missing.txt"), dangling.as_path()).unwrap();
    let dangling_stat = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(fs.stat(&BackendPath::from_raw(dangling.display().to_string())))
        .expect("a dangling symlink is still a stat-able entry");
    assert_eq!(
        dangling_stat.kind,
        Some(agent_contracts::backend::PathKind::Symlink)
    );
    let _ = std::fs::remove_dir_all(root.as_path());
}

#[cfg(unix)]
fn spawn_concurrent_exec_loop(
    backend: &Arc<dyn agent_contracts::backend::OperationBackend>,
) -> (
    Arc<std::sync::atomic::AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    use agent_contracts::backend::capability::exec::ExecRequest;
    use std::sync::atomic::Ordering;

    let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let spawns = std::thread::spawn({
        let backend = Arc::clone(backend);
        let stopped = Arc::clone(&stopped);
        move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    for _ in 0..512 {
                        if stopped.load(Ordering::Acquire) {
                            break;
                        }
                        backend
                            .exec()
                            .exec(ExecRequest {
                                command: "/bin/true".into(),
                                ..Default::default()
                            })
                            .await
                            .unwrap();
                    }
                })
        }
    });
    (stopped, spawns)
}

#[cfg(unix)]
async fn product_write_then_exec(mode: WriteMode) {
    use agent_contracts::backend::capability::exec::ExecRequest;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::Ordering;
    let temp = tempfile::tempdir().unwrap();
    let backend = crate::local_backend(temp.path().to_path_buf(), None, None, None).unwrap();
    let path = temp.path().join("product-executable.sh");
    if !matches!(mode, WriteMode::Create) {
        let seed = temp.path().join("seed");
        backend
            .files()
            .write_bytes(WriteBytesRequest {
                path: BackendPath::from_raw(seed.display().to_string()),
                content: b"#!/bin/sh\nexit 0\n".to_vec(),
                mode: WriteMode::Create,
                extra: None,
            })
            .await
            .unwrap();
        std::fs::rename(seed, &path).unwrap();
    }
    let (stopped, spawns) = spawn_concurrent_exec_loop(&backend);
    tokio::task::yield_now().await;
    let outcome = backend
        .files()
        .write_bytes(WriteBytesRequest {
            path: BackendPath::from_raw(path.display().to_string()),
            content: b"#!/bin/sh\nexit 0\n".to_vec(),
            mode,
            extra: None,
        })
        .await
        .unwrap();
    println!(
        "WRITE_RETURNED mode={mode:?} path={} created={}",
        path.display(),
        outcome.created
    );
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let result = backend
        .exec()
        .exec(ExecRequest {
            command: path.display().to_string(),
            ..Default::default()
        })
        .await;
    stopped.store(true, Ordering::Release);
    spawns.join().unwrap();
    assert_eq!(
        result
            .expect("execute successfully written product file")
            .exit_code,
        Some(0)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn product_create_then_exec_during_concurrent_spawns() {
    product_write_then_exec(WriteMode::Create).await;
}
#[cfg(unix)]
#[tokio::test]
async fn product_overwrite_then_exec_during_concurrent_spawns() {
    product_write_then_exec(WriteMode::Overwrite).await;
}
#[cfg(unix)]
#[tokio::test]
async fn product_atomic_overwrite_then_exec_during_concurrent_spawns() {
    product_write_then_exec(WriteMode::AtomicOverwrite).await;
}

#[cfg(unix)]
#[tokio::test]
async fn product_temp_file_then_write_and_exec_during_concurrent_spawns() {
    use agent_contracts::backend::capability::exec::ExecRequest;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::Ordering;
    let temp = tempfile::tempdir().unwrap();
    let backend = crate::local_backend(temp.path().to_path_buf(), None, None, None).unwrap();
    let (stopped, spawns) = spawn_concurrent_exec_loop(&backend);
    let path = backend
        .files()
        .temp_path(TempPathRequest {
            kind: TempPathKind::File,
            preferred_parent: Some(BackendPath::from_raw(temp.path().display().to_string())),
            prefix: Some("product-executable".into()),
            suffix: Some(".sh".into()),
        })
        .await
        .unwrap();
    backend
        .files()
        .write_bytes(WriteBytesRequest {
            path: path.clone(),
            content: b"#!/bin/sh\nexit 0\n".to_vec(),
            mode: WriteMode::Overwrite,
            extra: None,
        })
        .await
        .unwrap();
    println!("WRITE_RETURNED temp_path={}", path.native());
    std::fs::set_permissions(path.native(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let result = backend
        .exec()
        .exec(ExecRequest {
            command: path.native().into(),
            ..Default::default()
        })
        .await;
    stopped.store(true, Ordering::Release);
    spawns.join().unwrap();
    assert_eq!(result.unwrap().exit_code, Some(0));
}

#[cfg(unix)]
#[tokio::test]
async fn external_writer_still_causes_text_file_busy() {
    use agent_contracts::backend::capability::exec::ExecRequest;
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let temp = tempfile::tempdir().unwrap();
    let backend = crate::local_backend(temp.path().to_path_buf(), None, None, None).unwrap();
    let path = temp.path().join("external-writer.sh");
    backend
        .files()
        .write_bytes(WriteBytesRequest {
            path: BackendPath::from_raw(path.display().to_string()),
            content: b"#!/bin/sh\nexit 0\n".to_vec(),
            mode: WriteMode::Create,
            extra: None,
        })
        .await
        .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut writer = process_coordination::spawn_tokio(
        tokio::process::Command::new("/bin/sh")
            .args(["-c", "exec 3>>\"$1\"; echo ready; read line", "writer"])
            .arg(&path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true),
    )
    .await
    .unwrap();
    let mut lines = BufReader::new(writer.stdout.take().unwrap()).lines();
    assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("ready"));
    let result = backend
        .exec()
        .exec(ExecRequest {
            command: path.display().to_string(),
            ..Default::default()
        })
        .await;
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(b"release\n")
        .await
        .unwrap();
    writer.wait().await.unwrap();
    assert!(result.unwrap_err().to_string().contains("Text file busy"));
}

#[cfg(unix)]
#[tokio::test]
async fn exec_timeout_includes_creation_group_admission() {
    use agent_contracts::backend::capability::exec::ExecRequest;
    let temp = tempfile::tempdir().unwrap();
    let backend = crate::local_backend(temp.path().to_path_buf(), None, None, None).unwrap();
    let permit = process_coordination::write_permit().await;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        backend.exec().exec(ExecRequest {
            command: "/bin/true".into(),
            timeout_ms: Some(20),
            ..Default::default()
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(result.timed_out);
    assert_eq!(result.exit_code, None);
    drop(permit);
    assert_eq!(
        backend
            .exec()
            .exec(ExecRequest {
                command: "/bin/true".into(),
                ..Default::default()
            })
            .await
            .unwrap()
            .exit_code,
        Some(0)
    );
}

#[cfg(unix)]
fn blocking_pool_write_and_sync_creation(limit: usize, temp_file: bool) {
    use std::future::Future;
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;
    let temp = tempfile::tempdir().unwrap();
    let backend = crate::local_backend(temp.path().to_path_buf(), None, None, None).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(limit)
        .enable_all()
        .build()
        .unwrap();
    let result = runtime.block_on(async {
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let mut blockers = Vec::new();
        for _ in 0..limit {
            let release = Arc::clone(&release);
            let (started, ready) = tokio::sync::oneshot::channel();
            blockers.push(tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                let (lock, changed) = &*release;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = changed.wait(released).unwrap();
                }
                drop(released);
                process_coordination::spawn_std_blocking(&mut std::process::Command::new(
                    "/bin/true",
                ))
                .unwrap()
                .wait()
                .unwrap()
            }));
            ready.await.unwrap();
        }
        let mut write = Box::pin(async {
            if temp_file {
                backend
                    .files()
                    .temp_path(TempPathRequest {
                        kind: TempPathKind::File,
                        preferred_parent: Some(BackendPath::from_raw(
                            temp.path().display().to_string(),
                        )),
                        prefix: Some("pool-temp".into()),
                        suffix: None,
                    })
                    .await
                    .unwrap();
            } else {
                backend
                    .files()
                    .write_bytes(WriteBytesRequest {
                        path: BackendPath::from_raw(
                            temp.path().join("pool-write").display().to_string(),
                        ),
                        content: b"payload".to_vec(),
                        mode: WriteMode::Create,
                        extra: None,
                    })
                    .await
                    .unwrap();
            }
        });
        std::future::poll_fn(|cx| {
            assert!(write.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        let (lock, changed) = &*release;
        *lock.lock().unwrap() = true;
        changed.notify_all();
        tokio::time::timeout(Duration::from_secs(2), async {
            write.await;
            for blocker in blockers {
                assert!(blocker.await.unwrap().success());
            }
        })
        .await
    });
    runtime.shutdown_timeout(Duration::from_millis(200));
    assert!(
        result.is_ok(),
        "write and synchronous creation must progress with {limit} blocking threads"
    );
}

#[cfg(unix)]
#[test]
fn single_blocking_thread_write_and_sync_creation_make_progress() {
    blocking_pool_write_and_sync_creation(1, false);
}

#[cfg(unix)]
#[test]
fn two_blocking_threads_write_and_sync_creation_make_progress() {
    blocking_pool_write_and_sync_creation(2, false);
}

#[cfg(unix)]
#[tokio::test]
async fn exec_expired_ready_admission_does_not_report_success() {
    use agent_contracts::backend::capability::exec::ExecRequest;
    use std::future::Future;
    let temp = tempfile::tempdir().unwrap();
    let backend = crate::local_backend(temp.path().to_path_buf(), None, None, None).unwrap();
    let writer = process_coordination::write_permit().await;
    let mut call = Box::pin(backend.exec().exec(ExecRequest {
        command: "/bin/true".into(),
        timeout_ms: Some(20),
        ..Default::default()
    }));
    std::future::poll_fn(|cx| {
        assert!(call.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    std::thread::sleep(std::time::Duration::from_millis(30));
    drop(writer);
    let result = call.await.unwrap();
    assert!(result.timed_out);
    assert_eq!(result.exit_code, None);
}

#[cfg(unix)]
#[test]
fn single_blocking_thread_temp_file_and_sync_creation_make_progress() {
    blocking_pool_write_and_sync_creation(1, true);
}
#[cfg(unix)]
#[test]
fn two_blocking_threads_temp_file_and_sync_creation_make_progress() {
    blocking_pool_write_and_sync_creation(2, true);
}

#[cfg(unix)]
#[test]
fn cancelled_pool_queued_write_does_not_open_a_file() {
    use std::future::Future;
    use std::sync::{Condvar, Mutex};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("cancelled-write");
    let backend = crate::local_backend(temp.path().to_path_buf(), None, None, None).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let (started, ready) = tokio::sync::oneshot::channel();
        let blocker = tokio::task::spawn_blocking({
            let release = Arc::clone(&release);
            move || {
                started.send(()).unwrap();
                let (lock, changed) = &*release;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = changed.wait(released).unwrap();
                }
            }
        });
        ready.await.unwrap();
        {
            let mut write = Box::pin(backend.files().write_bytes(WriteBytesRequest {
                path: BackendPath::from_raw(path.display().to_string()),
                content: b"never".to_vec(),
                mode: WriteMode::Create,
                extra: None,
            }));
            std::future::poll_fn(|cx| {
                assert!(write.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
        }
        let (lock, changed) = &*release;
        *lock.lock().unwrap() = true;
        changed.notify_all();
        blocker.await.unwrap();
        // FIFO work queued behind the cancelled write confirms it was handled.
        tokio::task::spawn_blocking(|| ()).await.unwrap();
    });
    runtime.shutdown_timeout(std::time::Duration::from_millis(200));
    assert!(
        !path.exists(),
        "a cancelled queued operation must not open its target"
    );
}

/// A dangling symlink under the writable root cannot be resolved, so write
/// admission must fail closed instead of treating it as an absent component.
#[cfg(unix)]
#[test]
fn create_dir_all_through_dangling_symlink_ancestor_is_denied() {
    let root = test_root();
    let workspace = root.join("workspace");
    let temp = workspace.join("tmp");
    let missing_target = root.join("missing-target");
    let fs = filesystem(root.as_path());
    let link = temp.join("link");
    std::os::unix::fs::symlink(missing_target.as_path(), link.as_path()).unwrap();

    let escaped = link.join("deep").join("dir");
    let result = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(fs.create_dir_all(&BackendPath::from_raw(escaped.display().to_string())));

    let target_created = missing_target.join("deep").exists();
    let _ = std::fs::remove_dir_all(root.as_path());
    assert!(
        matches!(result, Err(OperationError::InvalidPath { .. })),
        "expected fail-closed invalid path, got {result:?}"
    );
    assert!(
        !target_created,
        "create_dir_all followed a dangling symlink"
    );
}

/// Multi-level creation inside the writable root must still be allowed after
/// resolving the deepest existing ancestor.
#[cfg(unix)]
#[test]
fn create_dir_all_multilevel_inside_workspace_is_allowed() {
    let root = test_root();
    let workspace = root.join("workspace");
    let fs = filesystem(root.as_path());
    let new_dir = workspace.join("tmp").join("new").join("deep").join("dir");

    let result = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(fs.create_dir_all(&BackendPath::from_raw(new_dir.display().to_string())));

    assert!(
        result.is_ok(),
        "expected allowed create_dir_all, got {result:?}"
    );
    assert!(new_dir.is_dir());
    let _ = std::fs::remove_dir_all(root.as_path());
}

/// A symlink under the writable root must not let `create_dir_all` build a
/// path outside it when the intermediate components do not exist yet.
#[cfg(unix)]
#[test]
fn create_dir_all_through_symlink_escape_is_denied() {
    let root = test_root();
    let workspace = root.join("workspace");
    let temp = workspace.join("tmp");
    let outside = root.join("outside");
    std::fs::create_dir_all(temp.as_path()).unwrap();
    let link = temp.join("link");
    std::os::unix::fs::symlink(outside.as_path(), link.as_path()).unwrap();
    let fs = filesystem(root.as_path());

    let escaped = link.join("deep").join("dir");
    let result = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(fs.create_dir_all(&BackendPath::from_raw(escaped.display().to_string())));

    let outside_created = outside.join("deep").exists();
    let _ = std::fs::remove_dir_all(root.as_path());
    assert!(
        matches!(result, Err(OperationError::SandboxPolicyDenied { .. })),
        "expected sandbox denial, got {result:?} (outside created: {outside_created})"
    );
    assert!(!outside_created, "create_dir_all escaped the writable root");
}
