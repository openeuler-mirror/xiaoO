use super::*;

struct UnusedInteraction;

#[async_trait]
impl InteractionHandle for UnusedInteraction {
    async fn ask(&self, _request: &InteractionRequest) -> InteractionResponse {
        panic!("interaction is not used when reading the default shell")
    }
}

#[test]
fn permission_aware_exec_forwards_default_shell() {
    let root = tempfile::tempdir().expect("tempdir");
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let inner =
        operation_backend::local_backend(workspace, None, None, Some("/bin/bash".to_string()))
            .expect("local backend");
    let wrapped = PermissionAwareOperationBackend::new(inner, Arc::new(UnusedInteraction), None);

    assert_eq!(wrapped.exec().default_shell(), Some("/bin/bash"));
}

#[test]
fn parses_runtime_denial_paths_from_tool_and_redirection_stderr() {
    // Seatbelt denials surface as "tool: <path>: Operation not permitted" —
    // both direct tool reads and shell redirections.
    for (stderr, expected) in [
        (
            "cat: /Users/me/.ssh/config: Operation not permitted\n",
            "/Users/me/.ssh/config",
        ),
        (
            "bash: /Users/me/out.txt: Operation not permitted\n",
            "/Users/me/out.txt",
        ),
    ] {
        assert_eq!(denied_path_from_stderr(stderr).as_deref(), Some(expected));
    }
}

#[test]
fn runtime_denial_uses_write_grant_to_cover_unknown_path_access() {
    let result = ExecResult {
        stdout: vec![],
        stderr: b"cat: /Users/me/.ssh/config: Operation not permitted\n".to_vec(),
        exit_code: Some(1),
        timed_out: false,
        ..Default::default()
    };

    assert_eq!(
        runtime_seatbelt_denial(&result).map(|denial| denial.capability),
        Some(SandboxPermissionCapability::Write)
    );
}

#[cfg(unix)]
#[test]
fn runtime_seatbelt_denial_normalizes_symlinked_paths() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().canonicalize().expect("canonical tempdir");
    let real = root.join("real");
    std::fs::create_dir_all(real.as_path()).expect("real dir");
    let link = root.join("link");
    std::os::unix::fs::symlink(real.as_path(), link.as_path()).expect("symlink");
    let requested = link.join("probe.txt");
    let result = ExecResult {
        stdout: vec![],
        stderr: format!("touch: {}: Operation not permitted\n", requested.display()).into_bytes(),
        exit_code: Some(1),
        timed_out: false,
        ..Default::default()
    };

    let denial = runtime_seatbelt_denial(&result).expect("seatbelt denial");
    assert_eq!(
        denial.path,
        real.join("probe.txt").display().to_string(),
        "the denial must carry the canonical path the grant validator will accept"
    );
}

#[test]
fn bubblewrap_candidates_parse_read_write_and_quoted_paths() {
    // Missing-file stderr plus the original command reveal the path the
    // sandbox refused: direct reads, write-style redirections, pipeline
    // tool stderr, and quoted unicode names.
    for (stderr, command, expected_path, expected_capability) in [
        (
            "cat: /data/secret.txt: No such file or directory\n",
            "cat /data/secret.txt",
            "/data/secret.txt",
            SandboxPermissionCapability::Read,
        ),
        (
            "bash: /data/out.txt: No such file or directory\n",
            "printf hi > /data/out.txt",
            "/data/out.txt",
            SandboxPermissionCapability::Write,
        ),
        (
            "tee: /data/out.txt: No such file or directory\n",
            "printf hi | tee /data/out.txt",
            "/data/out.txt",
            SandboxPermissionCapability::Write,
        ),
        (
            "ls: cannot access ‘/data/input folder’: No such file or directory\n",
            "ls '/data/input folder'",
            "/data/input folder",
            SandboxPermissionCapability::Read,
        ),
    ] {
        assert_eq!(
            bubblewrap_path_candidates_from_stderr(stderr, command),
            vec![RuntimePathCandidate {
                path: expected_path.to_string(),
                capability: expected_capability,
            }]
        );
    }
}

#[test]
fn write_programs_are_recognized_in_localized_stderr() {
    // The locale-independent fallback only sees the program name and the
    // path in stderr. A write command missing from this list makes the probe
    // ask for read access first, then ask again for write after the retry
    // still fails.
    for program in ["mv", "cp", "dd", "install", "shred", "patch", "rsync"] {
        let line = format!("{program}: /data/out.txt: 权限不够\n");
        let command = format!("{program} input.txt /data/out.txt");
        assert_eq!(
            infer_bubblewrap_path_capability(&line, &command, "/data/out.txt"),
            SandboxPermissionCapability::Write,
            "program {program} should imply a write probe"
        );
    }
}

#[test]
fn missing_read_path_does_not_probe_parent_write_permission() {
    // `cat /protected/missing` is a read that cannot succeed because the path
    // does not exist; probing the parent for write access would prompt for a
    // semantically wrong capability. Read candidates with no host path are
    // skipped entirely.
    assert!(probe_capabilities(SandboxPermissionCapability::Read, false).is_empty());
    assert_eq!(
        probe_capabilities(SandboxPermissionCapability::Read, true),
        &[
            SandboxPermissionCapability::Read,
            SandboxPermissionCapability::Write,
        ]
    );
    assert_eq!(
        probe_capabilities(SandboxPermissionCapability::Write, false),
        &[
            SandboxPermissionCapability::Write,
            SandboxPermissionCapability::Read,
        ]
    );
}

#[test]
fn runtime_bubblewrap_denial_requires_permission_control_confirmation() {
    let control = TestPermissionControl {
        expected_path: "/data/secret.txt",
        expected_capability: SandboxPermissionCapability::Read,
        denial: Some(SandboxPolicyDenial {
            backend_id: "local".to_string(),
            isolation: "linux_bubblewrap".to_string(),
            operation: "bash".to_string(),
            capability: SandboxPermissionCapability::Read,
            path: "/data/secret.txt".to_string(),
        }),
    };
    let result = ExecResult {
        stdout: vec![],
        stderr: b"cat: /data/secret.txt: No such file or directory\n".to_vec(),
        exit_code: Some(1),
        timed_out: false,
        ..Default::default()
    };

    let denial = runtime_bubblewrap_denial(Some(&control), "cat /data/secret.txt", &result)
        .expect("expected denial");

    assert_eq!(denial.isolation, "linux_bubblewrap");
    assert_eq!(denial.capability, SandboxPermissionCapability::Read);
}

#[test]
fn runtime_bubblewrap_denial_skips_unconfirmed_paths() {
    let control = TestPermissionControl {
        expected_path: "/missing/path.txt",
        expected_capability: SandboxPermissionCapability::Read,
        denial: None,
    };
    let result = ExecResult {
        stdout: vec![],
        stderr: b"cat: /missing/path.txt: No such file or directory\n".to_vec(),
        exit_code: Some(1),
        timed_out: false,
        ..Default::default()
    };

    assert!(runtime_bubblewrap_denial(Some(&control), "cat /missing/path.txt", &result).is_none());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn bubblewrap_exec_prompts_and_retries_for_existing_hidden_read_path() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let temp_root = workspace.join("tmp");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(temp_root.as_path()).unwrap();
    std::fs::create_dir_all(outside.as_path()).unwrap();
    let secret = outside.join("secret.txt");
    std::fs::write(secret.as_path(), b"secret").unwrap();

    let inner = match operation_backend::local_backend_with_isolation(
        workspace.clone(),
        None,
        Some(temp_root),
        Some("/bin/bash".to_string()),
        Some(serde_json::json!({
            "kind": "linux_bubblewrap",
            "readable_roots": [workspace],
            "writable_roots": [workspace]
        })),
    ) {
        Ok(backend) => backend,
        Err(agent_contracts::backend::OperationBackendBuildError::Unsupported { .. }) => {
            return;
        }
        Err(error) => panic!("backend should build: {error}"),
    };
    let wrapped = PermissionAwareOperationBackend::new(
        inner,
        Arc::new(AllowSessionInteraction),
        Some("linux_bubblewrap"),
    );
    assert_eq!(wrapped.exec().default_shell(), Some("/bin/bash"));

    let result = wrapped
        .exec()
        .exec(ExecRequest {
            command: format!("cat {}", shell_quote(secret.as_path())),
            args: vec![],
            shell: Some("/bin/bash".to_string()),
            cwd: Some(BackendPath::from_raw(workspace.display().to_string())),
            timeout_ms: Some(5000),
            ..Default::default()
        })
        .await
        .unwrap();

    assert_eq!(result.exit_code, Some(0));
    assert_eq!(String::from_utf8_lossy(result.stdout.as_slice()), "secret");
}

/// Regression: localized libc wording must not hide a sandbox denial.
///
/// The English fast path only matches "No such file or directory"; with
/// `LANG=zh_CN.UTF-8` the sandboxed command reports "没有那个文件或目录" and the
/// permission retry used to be skipped. The probe-based fallback has to detect
/// the same denial from the path alone, without any locale installed in CI.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn bubblewrap_denial_is_detected_from_localized_stderr() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let temp_root = workspace.join("tmp");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(temp_root.as_path()).unwrap();
    std::fs::create_dir_all(outside.as_path()).unwrap();
    let secret = outside.join("secret.txt");
    std::fs::write(secret.as_path(), b"secret").unwrap();

    let backend = match operation_backend::local_backend_with_isolation(
        workspace.clone(),
        None,
        Some(temp_root),
        Some("/bin/bash".to_string()),
        Some(serde_json::json!({
            "kind": "linux_bubblewrap",
            "readable_roots": [workspace],
            "writable_roots": [workspace]
        })),
    ) {
        Ok(backend) => backend,
        Err(agent_contracts::backend::OperationBackendBuildError::Unsupported { .. }) => return,
        Err(error) => panic!("backend should build: {error}"),
    };

    let request = ExecRequest {
        command: format!("cat {}", shell_quote(secret.as_path())),
        args: vec![],
        shell: Some("/bin/bash".to_string()),
        cwd: Some(BackendPath::from_raw(workspace.display().to_string())),
        timeout_ms: Some(5000),
        ..Default::default()
    };
    let result = ExecResult {
        stdout: vec![],
        stderr: format!("cat: {}: 没有那个文件或目录\n", secret.display()).into_bytes(),
        exit_code: Some(1),
        timed_out: false,
        ..Default::default()
    };

    let denial = runtime_exec_denial(&backend, Some("linux_bubblewrap"), &request, &result)
        .await
        .expect("localized denial should still be detected");
    assert_eq!(denial.capability, SandboxPermissionCapability::Read);
    assert!(
        denial.path.ends_with("secret.txt"),
        "denial path: {}",
        denial.path
    );
}

/// Regression: argv-form requests (`shell == None`) must still get a working
/// probe. Before the fix the probe inherited `None`, so `build_command_spec`
/// treated the whole `test -r '...'` string as a program name; bwrap then
/// failed with `execvp ...: No such file or directory` and exit code 1, which
/// the probe misread as "path unreachable" even when the path was readable.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandbox_probe_runs_with_default_shell_for_argv_requests() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let temp_root = workspace.join("tmp");
    std::fs::create_dir_all(temp_root.as_path()).unwrap();
    let visible = workspace.join("visible.txt");
    std::fs::write(visible.as_path(), b"visible").unwrap();

    let backend = match operation_backend::local_backend_with_isolation(
        workspace.clone(),
        None,
        Some(temp_root),
        Some("/bin/bash".to_string()),
        Some(serde_json::json!({
            "kind": "linux_bubblewrap",
            "readable_roots": [workspace],
            "writable_roots": [workspace]
        })),
    ) {
        Ok(backend) => backend,
        Err(agent_contracts::backend::OperationBackendBuildError::Unsupported { .. }) => return,
        Err(error) => panic!("backend should build: {error}"),
    };

    let request = ExecRequest {
        command: format!("cat {}", shell_quote(visible.as_path())),
        args: vec![],
        // argv-form execution: no shell in the original request.
        shell: None,
        cwd: Some(BackendPath::from_raw(workspace.display().to_string())),
        timeout_ms: Some(5000),
        ..Default::default()
    };

    assert!(
        sandbox_reaches_path(
            &backend,
            &request,
            visible.to_str().unwrap(),
            SandboxPermissionCapability::Read,
        )
        .await,
        "probe must run through the backend's default shell, not treat the test command as a program name"
    );
}

/// Regression: a path that only shows up in an unrelated failure's output must
/// not be mistaken for a sandbox denial.
///
/// The fallback used to treat any absolute stderr path that exists on the
/// host, is policy-protected and is unreachable in the sandbox as a denial.
/// Here `false` fails without touching `secret.txt`, so no permission prompt
/// may be raised even though all of those conditions hold.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn bubblewrap_denial_ignores_paths_not_referenced_by_command() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let temp_root = workspace.join("tmp");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(temp_root.as_path()).unwrap();
    std::fs::create_dir_all(outside.as_path()).unwrap();
    let secret = outside.join("secret.txt");
    std::fs::write(secret.as_path(), b"secret").unwrap();

    let backend = match operation_backend::local_backend_with_isolation(
        workspace.clone(),
        None,
        Some(temp_root),
        Some("/bin/bash".to_string()),
        Some(serde_json::json!({
            "kind": "linux_bubblewrap",
            "readable_roots": [workspace],
            "writable_roots": [workspace]
        })),
    ) {
        Ok(backend) => backend,
        Err(agent_contracts::backend::OperationBackendBuildError::Unsupported { .. }) => return,
        Err(error) => panic!("backend should build: {error}"),
    };

    let request = ExecRequest {
        command: "false".to_string(),
        args: vec![],
        shell: Some("/bin/bash".to_string()),
        cwd: Some(BackendPath::from_raw(workspace.display().to_string())),
        timeout_ms: Some(5000),
        ..Default::default()
    };
    let result = ExecResult {
        stdout: vec![],
        stderr: format!("error: could not read {}\n", secret.display()).into_bytes(),
        exit_code: Some(1),
        timed_out: false,
        ..Default::default()
    };

    assert!(
        runtime_exec_denial(&backend, Some("linux_bubblewrap"), &request, &result)
            .await
            .is_none(),
        "a path merely printed by an unrelated failure must not prompt"
    );
}

/// Regression: a localized write denial must be reported as a write request.
/// Probing read first would pop the wrong prompt (and ask twice).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn bubblewrap_denial_reports_write_for_localized_write_failure() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let temp_root = workspace.join("tmp");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(temp_root.as_path()).unwrap();
    std::fs::create_dir_all(outside.as_path()).unwrap();
    let target = outside.join("out.txt");
    std::fs::write(target.as_path(), b"old").unwrap();

    let backend = match operation_backend::local_backend_with_isolation(
        workspace.clone(),
        None,
        Some(temp_root),
        Some("/bin/bash".to_string()),
        Some(serde_json::json!({
            "kind": "linux_bubblewrap",
            "readable_roots": [workspace],
            "writable_roots": [workspace]
        })),
    ) {
        Ok(backend) => backend,
        Err(agent_contracts::backend::OperationBackendBuildError::Unsupported { .. }) => return,
        Err(error) => panic!("backend should build: {error}"),
    };

    let request = ExecRequest {
        command: format!("tee {}", shell_quote(target.as_path())),
        args: vec![],
        shell: Some("/bin/bash".to_string()),
        cwd: Some(BackendPath::from_raw(workspace.display().to_string())),
        timeout_ms: Some(5000),
        ..Default::default()
    };
    let result = ExecResult {
        stdout: vec![],
        stderr: format!("tee: {}: 权限不够\n", target.display()).into_bytes(),
        exit_code: Some(1),
        timed_out: false,
        ..Default::default()
    };

    let denial = runtime_exec_denial(&backend, Some("linux_bubblewrap"), &request, &result)
        .await
        .expect("localized write denial should be detected");
    assert_eq!(denial.capability, SandboxPermissionCapability::Write);
    assert!(
        denial.path.ends_with("out.txt"),
        "denial path: {}",
        denial.path
    );
}

/// Regression: a host DAC denial (EACCES) must not be reported as a sandbox
/// denial. `cat /etc/shadow` as a normal user cannot be fixed by a bind-mount
/// grant; probing it would prompt for read and then write access for nothing.
#[cfg(unix)]
#[tokio::test]
async fn probed_denial_skips_host_dac_failure() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(workspace.as_path()).unwrap();
    let secret = root.path().join("host-denied.txt");
    std::fs::write(secret.as_path(), b"secret").unwrap();
    std::fs::set_permissions(secret.as_path(), std::fs::Permissions::from_mode(0o000)).unwrap();

    let path = secret.to_str().unwrap().to_string();
    if host_can_access(path.as_str(), SandboxPermissionCapability::Read) {
        // Running as root (or an ACL grants access): a host-side DAC denial
        // cannot be reproduced, so there is nothing to assert.
        return;
    }

    let backend = operation_backend::local_backend(
        workspace.clone(),
        None,
        None,
        Some("/bin/bash".to_string()),
    )
    .expect("local backend");
    let denial = SandboxPolicyDenial {
        backend_id: "local".to_string(),
        isolation: "linux_bubblewrap".to_string(),
        operation: "bash".to_string(),
        capability: SandboxPermissionCapability::Read,
        path: path.clone(),
    };
    let control = TestPermissionControl {
        expected_path: Box::leak(path.clone().into_boxed_str()),
        expected_capability: SandboxPermissionCapability::Read,
        denial: Some(denial),
    };
    let request = ExecRequest {
        command: format!("cat {}", quote_shell_arg(path.as_str())),
        args: vec![],
        shell: Some("/bin/bash".to_string()),
        cwd: Some(BackendPath::from_raw(workspace.display().to_string())),
        timeout_ms: Some(5000),
        ..Default::default()
    };

    assert!(
        probed_denial(
            &backend,
            &request,
            &control,
            path.as_str(),
            path.as_str(),
            SandboxPermissionCapability::Read,
        )
        .await
        .is_none(),
        "a host DAC failure must not be reported as a sandbox denial"
    );
}

#[test]
fn detects_silent_exec_denial() {
    let result = ExecResult {
        stdout: vec![],
        stderr: vec![],
        exit_code: None,
        timed_out: false,
        ..Default::default()
    };

    assert!(is_silent_seatbelt_exec_denial(&result));
}

#[test]
fn silent_runtime_denial_requests_exec_runtime() {
    let denial = silent_runtime_denial("local");

    assert_eq!(denial.capability, SandboxPermissionCapability::ExecRuntime);
    assert_eq!(denial.path, "<runtime path not reported by macOS Seatbelt>");
}

#[test]
fn exec_runtime_denial_only_offers_once_or_deny() {
    let denial = silent_runtime_denial("local");

    assert_eq!(
        permission_options(&denial, None),
        vec![ALLOW_ONCE.to_string(), DENY.to_string()]
    );
}

#[test]
fn permission_prompt_uses_bubblewrap_display_name() {
    let denial = SandboxPolicyDenial {
        backend_id: "local".to_string(),
        isolation: "linux_bubblewrap".to_string(),
        operation: "file_write".to_string(),
        capability: SandboxPermissionCapability::Write,
        path: "/workspace/src/lib.rs".to_string(),
    };

    let prompt = permission_prompt(&denial, None, None, None);

    assert!(prompt.starts_with("Linux Bubblewrap blocked"));
    assert!(!prompt.contains("macOS Seatbelt"));
}

#[test]
fn permission_prompt_explains_second_capability_on_same_path() {
    let read_denial = SandboxPolicyDenial {
        backend_id: "local".to_string(),
        isolation: "linux_bubblewrap".to_string(),
        operation: "bash".to_string(),
        capability: SandboxPermissionCapability::Read,
        path: "/workspace/out.txt".to_string(),
    };
    let write_denial = SandboxPolicyDenial {
        capability: SandboxPermissionCapability::Write,
        ..read_denial.clone()
    };

    let prompt = permission_prompt(&write_denial, None, Some(&read_denial), None);
    assert!(
        prompt.contains(
            "read access to this path was already granted; this request adds write access"
        ),
        "prompt should explain the second capability, got: {prompt}"
    );

    let other_path = SandboxPolicyDenial {
        path: "/workspace/other.txt".to_string(),
        ..read_denial
    };
    let prompt = permission_prompt(&write_denial, None, Some(&other_path), None);
    assert!(!prompt.contains("already granted"));
}

#[test]
fn derives_bash_prefix_from_denied_path_position() {
    assert_eq!(
        bash_command_prefix_for_denial("cat \"/Users/me/a.txt\"", "/Users/me/a.txt").as_deref(),
        Some("cat \"")
    );
}

#[test]
fn bash_rule_matches_prefix_and_parent_path() {
    let rules = BashSandboxApprovalRules::default();
    let denial = SandboxPolicyDenial {
        backend_id: "local".to_string(),
        isolation: "macos_seatbelt".to_string(),
        operation: "bash".to_string(),
        capability: SandboxPermissionCapability::Write,
        path: "/Users/me/docs/a.txt".to_string(),
    };

    let rule = BashSandboxApprovalRule::from_denial("cat \"/Users/me/docs/a.txt\"", &denial)
        .expect("a file denial should offer a rule");
    assert!(rules.add(rule));

    let next_denial = SandboxPolicyDenial {
        path: "/Users/me/docs/b.txt".to_string(),
        ..denial
    };
    assert!(rules.matches("cat \"/Users/me/docs/b.txt\"", &next_denial));
    assert!(!rules.matches("sed -n '1p' \"/Users/me/docs/b.txt\"", &next_denial));
}

#[test]
fn bash_rule_granted_for_read_does_not_authorize_write() {
    let rules = BashSandboxApprovalRules::default();
    let read_denial = SandboxPolicyDenial {
        backend_id: "local".to_string(),
        isolation: "macos_seatbelt".to_string(),
        operation: "bash".to_string(),
        capability: SandboxPermissionCapability::Read,
        path: "/Users/me/docs/a.txt".to_string(),
    };

    let rule = BashSandboxApprovalRule::from_denial("cat \"/Users/me/docs/a.txt\"", &read_denial)
        .expect("a read denial should offer a rule");
    assert!(rules.add(rule));

    let write_denial = SandboxPolicyDenial {
        capability: SandboxPermissionCapability::Write,
        path: "/Users/me/docs/b.txt".to_string(),
        ..read_denial.clone()
    };
    assert!(
        rules.matches("cat \"/Users/me/docs/b.txt\"", &read_denial),
        "the read rule must still cover reads inside the granted root"
    );
    assert!(
        !rules.matches("cat \"/Users/me/docs/b.txt\"", &write_denial),
        "a read approval must not silently authorize writes in the same root"
    );
}

#[test]
fn bash_rule_granted_for_write_does_not_authorize_read() {
    let rules = BashSandboxApprovalRules::default();
    let write_denial = SandboxPolicyDenial {
        backend_id: "local".to_string(),
        isolation: "macos_seatbelt".to_string(),
        operation: "bash".to_string(),
        capability: SandboxPermissionCapability::Write,
        path: "/Users/me/docs/a.txt".to_string(),
    };

    let rule = BashSandboxApprovalRule::from_denial("tee \"/Users/me/docs/a.txt\"", &write_denial)
        .expect("a write denial should offer a rule");
    assert!(rules.add(rule));

    let read_denial = SandboxPolicyDenial {
        capability: SandboxPermissionCapability::Read,
        path: "/Users/me/docs/b.txt".to_string(),
        ..write_denial.clone()
    };
    assert!(
        rules.matches("tee \"/Users/me/docs/b.txt\"", &write_denial),
        "the write rule must still cover writes inside the granted root"
    );
    assert!(
        !rules.matches("tee \"/Users/me/docs/b.txt\"", &read_denial),
        "a write approval must not silently authorize reads in the same root"
    );
}

#[test]
fn bash_rule_for_directory_denial_grants_only_that_directory() {
    let root = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(root.path()).expect("canonical tempdir");
    let docs = base.join("docs");
    std::fs::create_dir_all(docs.as_path()).expect("docs dir");
    let sibling = base.join("other");
    std::fs::create_dir_all(sibling.as_path()).expect("sibling dir");

    let denial = SandboxPolicyDenial {
        backend_id: "local".to_string(),
        isolation: "linux_bubblewrap".to_string(),
        operation: "file_read".to_string(),
        capability: SandboxPermissionCapability::Read,
        path: docs.display().to_string(),
    };
    let rules = BashSandboxApprovalRules::default();
    let rule =
        BashSandboxApprovalRule::from_denial(format!("ls {}", docs.display()).as_str(), &denial)
            .expect("a directory denial should offer a rule");
    assert!(rules.add(rule));

    let inside = SandboxPolicyDenial {
        path: docs.join("a.txt").display().to_string(),
        ..denial.clone()
    };
    let outside = SandboxPolicyDenial {
        path: sibling.join("b.txt").display().to_string(),
        ..denial.clone()
    };
    assert!(
        rules.matches(format!("ls {}", inside.path).as_str(), &inside),
        "the directory rule must cover paths inside the approved directory"
    );
    assert!(
        !rules.matches(format!("ls {}", outside.path).as_str(), &outside),
        "approving a directory must not cover its parent's other entries"
    );
}

#[test]
fn bash_rule_normalizes_denied_path_before_granting() {
    let root = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(root.path()).expect("canonical tempdir");
    let docs = base.join("docs");
    std::fs::create_dir_all(docs.as_path()).expect("docs dir");
    let messy = base.join("docs").join("..").join("docs");
    let denial = SandboxPolicyDenial {
        backend_id: "local".to_string(),
        isolation: "linux_bubblewrap".to_string(),
        operation: "file_read".to_string(),
        capability: SandboxPermissionCapability::Read,
        path: messy.display().to_string(),
    };

    let rule =
        BashSandboxApprovalRule::from_denial(format!("ls {}", messy.display()).as_str(), &denial)
            .expect("a directory denial should offer a rule");
    assert_eq!(
        rule.granted_root,
        std::fs::canonicalize(docs.as_path()).expect("canonical docs")
    );
}

#[test]
fn bash_rule_for_root_denial_is_not_offered() {
    let denial = SandboxPolicyDenial {
        backend_id: "local".to_string(),
        isolation: "linux_bubblewrap".to_string(),
        operation: "file_read".to_string(),
        capability: SandboxPermissionCapability::Read,
        path: "/".to_string(),
    };

    let rule = BashSandboxApprovalRule::from_denial("ls /", &denial);
    assert!(
        rule.is_none(),
        "a root-level denial must not offer a rule that covers every absolute path"
    );

    let rules = BashSandboxApprovalRules::default();
    assert_eq!(
        permission_options(&denial, rule.as_ref()),
        vec![
            ALLOW_ONCE.to_string(),
            ALLOW_SESSION.to_string(),
            DENY.to_string(),
        ]
    );
    let inside = SandboxPolicyDenial {
        path: "/etc".to_string(),
        ..denial.clone()
    };
    assert!(
        !rules.matches("ls /etc", &inside),
        "a root denial must not auto-approve other paths"
    );
}

#[test]
fn bash_rule_for_top_level_path_does_not_grant_root() {
    let denial = SandboxPolicyDenial {
        backend_id: "local".to_string(),
        isolation: "linux_bubblewrap".to_string(),
        operation: "bash".to_string(),
        capability: SandboxPermissionCapability::Write,
        path: "/xiaoo-top-level-grant-root.txt".to_string(),
    };

    let rule =
        BashSandboxApprovalRule::from_denial("touch /xiaoo-top-level-grant-root.txt", &denial)
            .expect("a top-level file denial should still offer a rule");
    assert_eq!(
        rule.granted_root,
        Path::new("/xiaoo-top-level-grant-root.txt")
    );
    assert_ne!(rule.granted_root, Path::new("/"));
}

#[test]
fn permission_options_and_prompt_disclose_granted_root() {
    let root = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(root.path()).expect("canonical tempdir");
    let docs = base.join("docs");
    std::fs::create_dir_all(docs.as_path()).expect("docs dir");
    let denial = SandboxPolicyDenial {
        backend_id: "local".to_string(),
        isolation: "linux_bubblewrap".to_string(),
        operation: "file_read".to_string(),
        capability: SandboxPermissionCapability::Read,
        path: docs.display().to_string(),
    };
    let command = format!("ls {}", docs.display());
    let context = PermissionRequestContext::Bash {
        command: command.clone(),
        rules: Arc::new(BashSandboxApprovalRules::default()),
    };
    let rule =
        BashSandboxApprovalRule::from_denial(command.as_str(), &denial).expect("directory rule");
    assert_eq!(rule.granted_root, docs);

    let label = similar_bash_option_label(&rule);
    assert_eq!(
        label,
        format!("Allow similar bash commands for {}", docs.display())
    );
    assert_eq!(
        permission_options(&denial, Some(&rule)),
        vec![
            ALLOW_ONCE.to_string(),
            ALLOW_SESSION.to_string(),
            label,
            DENY.to_string(),
        ]
    );
    let prompt = permission_prompt(&denial, Some(&context), None, Some(&rule));
    assert!(
        prompt.contains(&rule.granted_root.display().to_string()),
        "prompt should disclose the actual grant root, got: {prompt}"
    );
}

#[cfg(unix)]
#[test]
fn bash_rule_for_symlink_to_other_dir_is_not_offered() {
    let root = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(root.path()).expect("canonical tempdir");
    let other = base.join("other_dir");
    std::fs::create_dir_all(other.as_path()).expect("other dir");
    let secret = other.join("secret.txt");
    std::fs::write(secret.as_path(), b"secret").expect("secret");
    let link = base.join("innocent_link");
    std::os::unix::fs::symlink(other.as_path(), link.as_path()).expect("symlink");

    let command = format!("cat {}", link.display());
    let denial = SandboxPolicyDenial {
        backend_id: "local".to_string(),
        isolation: "linux_bubblewrap".to_string(),
        operation: "file_read".to_string(),
        capability: SandboxPermissionCapability::Read,
        path: link.display().to_string(),
    };
    let rule = BashSandboxApprovalRule::from_denial(command.as_str(), &denial);
    assert!(
        rule.is_none(),
        "a symlink jump must not turn the target subtree into the granted root"
    );
    let options = permission_options(&denial, rule.as_ref());
    assert!(
        !options
            .iter()
            .any(|option| option.starts_with(ALLOW_SIMILAR_BASH_SESSION_PREFIX)),
        "no similar-command option may be offered for a symlink jump, got: {options:?}"
    );

    let rules = BashSandboxApprovalRules::default();
    let evaluation = rules.evaluate(command.as_str(), &denial);
    assert!(!evaluation.auto_approved);
    assert!(evaluation.similar_rule.is_none());
    let target_denial = SandboxPolicyDenial {
        path: secret.display().to_string(),
        ..denial.clone()
    };
    assert!(!rules.matches(format!("cat {}", secret.display()).as_str(), &target_denial));
}

#[cfg(unix)]
#[test]
fn bash_rule_for_symlink_to_intended_dir_requires_direct_consent() {
    let root = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(root.path()).expect("canonical tempdir");
    let intended = base.join("intended_dir");
    std::fs::create_dir_all(intended.as_path()).expect("intended dir");
    let link = base.join("intended_link");
    std::os::unix::fs::symlink(intended.as_path(), link.as_path()).expect("symlink");

    let link_denial = SandboxPolicyDenial {
        backend_id: "local".to_string(),
        isolation: "linux_bubblewrap".to_string(),
        operation: "bash".to_string(),
        capability: SandboxPermissionCapability::Read,
        path: link.display().to_string(),
    };
    assert!(
        BashSandboxApprovalRule::from_denial(
            format!("ls {}", link.display()).as_str(),
            &link_denial
        )
        .is_none(),
        "even a symlink to the intended directory must not widen consent"
    );
    assert_eq!(
        permission_options(&link_denial, None),
        vec![
            ALLOW_ONCE.to_string(),
            ALLOW_SESSION.to_string(),
            DENY.to_string(),
        ]
    );

    let direct_denial = SandboxPolicyDenial {
        path: intended.display().to_string(),
        ..link_denial
    };
    let direct_rule = BashSandboxApprovalRule::from_denial(
        format!("ls {}", intended.display()).as_str(),
        &direct_denial,
    )
    .expect("the direct canonical path should offer a rule");
    assert_eq!(direct_rule.granted_root, intended);
    assert!(
        similar_bash_option_label(&direct_rule).contains(&intended.display().to_string()),
        "the offered label must name the resolved grant root"
    );
}

#[cfg(unix)]
#[test]
fn bash_rule_for_missing_path_under_symlinked_ancestor_is_not_offered() {
    let root = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(root.path()).expect("canonical tempdir");
    let other = base.join("other_dir");
    std::fs::create_dir_all(other.as_path()).expect("other dir");
    let link = base.join("linked_dir");
    std::os::unix::fs::symlink(other.as_path(), link.as_path()).expect("symlink");
    let missing = link.join("new.txt");
    assert!(!missing.exists());

    let missing_denial = SandboxPolicyDenial {
        backend_id: "local".to_string(),
        isolation: "linux_bubblewrap".to_string(),
        operation: "bash".to_string(),
        capability: SandboxPermissionCapability::Write,
        path: missing.display().to_string(),
    };
    assert!(
        BashSandboxApprovalRule::from_denial(
            format!("touch {}", missing.display()).as_str(),
            &missing_denial
        )
        .is_none(),
        "a missing path under a symlinked ancestor must fail safe"
    );

    let dangling = base.join("dangling_link");
    std::os::unix::fs::symlink(base.join("does-not-exist"), dangling.as_path()).expect("symlink");
    let dangling_missing = dangling.join("new.txt");
    let dangling_denial = SandboxPolicyDenial {
        path: dangling_missing.display().to_string(),
        ..missing_denial.clone()
    };
    assert!(
        BashSandboxApprovalRule::from_denial(
            format!("touch {}", dangling_missing.display()).as_str(),
            &dangling_denial
        )
        .is_none(),
        "a dangling symlink ancestor must fail safe"
    );

    let docs = base.join("docs");
    std::fs::create_dir_all(docs.as_path()).expect("docs dir");
    let ordinary_missing = docs.join("new.txt");
    let ordinary_denial = SandboxPolicyDenial {
        path: ordinary_missing.display().to_string(),
        ..missing_denial
    };
    let ordinary_rule = BashSandboxApprovalRule::from_denial(
        format!("touch {}", ordinary_missing.display()).as_str(),
        &ordinary_denial,
    )
    .expect("a missing file directly under a real directory still offers a rule");
    assert_eq!(ordinary_rule.granted_root, docs);
}

#[cfg(unix)]
struct MutatingBashInteraction {
    captured: std::sync::Mutex<Option<(String, Vec<String>)>>,
    docs: PathBuf,
    other: PathBuf,
}

#[cfg(unix)]
#[async_trait]
impl InteractionHandle for MutatingBashInteraction {
    async fn ask(&self, request: &InteractionRequest) -> InteractionResponse {
        let (prompt, options) = match request {
            InteractionRequest::Choice {
                prompt, options, ..
            } => (prompt.clone(), options.clone()),
            _ => panic!("expected a choice interaction"),
        };
        std::fs::remove_dir_all(self.docs.as_path()).expect("remove docs dir");
        std::os::unix::fs::symlink(self.other.as_path(), self.docs.as_path())
            .expect("replace docs with symlink");
        let similar = options
            .iter()
            .find(|option| option.starts_with(ALLOW_SIMILAR_BASH_SESSION_PREFIX))
            .cloned();
        *self.captured.lock().expect("capture lock") = Some((prompt, options));
        InteractionResponse::Choice { value: similar }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn permission_decision_reuses_precomputed_rule_after_filesystem_change() {
    let root = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(root.path()).expect("canonical tempdir");
    let docs = base.join("docs");
    std::fs::create_dir_all(docs.as_path()).expect("docs dir");
    let other = base.join("other");
    std::fs::create_dir_all(other.as_path()).expect("other dir");
    let command = format!("ls {}", docs.display());
    let denial = SandboxPolicyDenial {
        backend_id: "local".to_string(),
        isolation: "linux_bubblewrap".to_string(),
        operation: "bash".to_string(),
        capability: SandboxPermissionCapability::Read,
        path: docs.display().to_string(),
    };
    let rules = Arc::new(BashSandboxApprovalRules::default());
    let context = PermissionRequestContext::Bash {
        command: command.clone(),
        rules: Arc::clone(&rules),
    };

    let evaluation = evaluate_permission_context(Some(&context), &denial).await;
    assert!(!evaluation.auto_approved);
    let candidate = evaluation
        .similar_rule
        .expect("the directory denial should offer a candidate rule");
    assert_eq!(candidate.granted_root, docs);

    let mutating = Arc::new(MutatingBashInteraction {
        captured: std::sync::Mutex::new(None),
        docs: docs.clone(),
        other: other.clone(),
    });
    let interaction: Arc<dyn InteractionHandle> = mutating.clone();
    let decision = request_permission(&interaction, &denial, Some(&context), None, Some(candidate))
        .await
        .expect("the selected option must be accepted from the precomputed candidate");
    let PermissionDecision::AllowSimilarBashForSession(rule) = decision else {
        panic!("expected a similar-bash decision");
    };
    assert_eq!(rule.granted_root, docs);
    assert!(add_similar_bash_rule(Some(&context), rule));

    let (prompt, options) = mutating
        .captured
        .lock()
        .expect("capture lock")
        .take()
        .expect("captured interaction");
    assert!(prompt.contains(&docs.display().to_string()));
    assert!(options
        .iter()
        .any(|option| option == &format!("Allow similar bash commands for {}", docs.display())));

    std::fs::remove_file(docs.as_path()).expect("remove symlink");
    std::fs::create_dir_all(docs.as_path()).expect("recreate docs dir");
    let inside = SandboxPolicyDenial {
        path: docs.join("a.txt").display().to_string(),
        ..denial.clone()
    };
    let outside = SandboxPolicyDenial {
        path: other.join("secret.txt").display().to_string(),
        ..denial.clone()
    };
    assert!(rules.matches(format!("ls {}", inside.path).as_str(), &inside));
    assert!(!rules.matches(format!("ls {}", outside.path).as_str(), &outside));
}

#[test]
fn add_similar_bash_rule_reports_failure_when_rules_cannot_be_recorded() {
    let rules = Arc::new(BashSandboxApprovalRules::default());
    let poisoned = Arc::clone(&rules);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _guard = poisoned.rules.lock().expect("rules lock");
        panic!("poison rules lock on purpose");
    }));
    let context = PermissionRequestContext::Bash {
        command: "ls /tmp".to_string(),
        rules: Arc::clone(&rules),
    };
    let rule = BashSandboxApprovalRule {
        command_prefix: "ls ".to_string(),
        granted_root: PathBuf::from("/tmp"),
        capability: SandboxPermissionCapability::Read,
    };
    assert!(
        !add_similar_bash_rule(Some(&context), rule),
        "a poisoned rule store must report the rule was not recorded"
    );
    assert_eq!(
        similar_bash_rule_record_failure_notice(),
        "未能记录同类规则，仅本次放行"
    );
}

#[test]
fn does_not_treat_timeout_as_silent_denial() {
    let result = ExecResult {
        stdout: vec![],
        stderr: vec![],
        exit_code: None,
        timed_out: true,
        ..Default::default()
    };

    assert!(!is_silent_seatbelt_exec_denial(&result));
}

struct TestPermissionControl {
    expected_path: &'static str,
    expected_capability: SandboxPermissionCapability,
    denial: Option<SandboxPolicyDenial>,
}

impl OperationPermissionControl for TestPermissionControl {
    fn sandbox_denial_for_path(
        &self,
        path: &BackendPath,
        capability: SandboxPermissionCapability,
        operation: &str,
    ) -> Result<Option<SandboxPolicyDenial>, OperationError> {
        assert_eq!(path.native(), self.expected_path);
        assert_eq!(capability, self.expected_capability);
        assert_eq!(operation, "bash");
        Ok(self.denial.clone())
    }

    fn grant(
        &self,
        _request: SandboxPermissionGrantRequest,
    ) -> Result<SandboxPermissionGrantId, OperationError> {
        panic!("grant should not be called by runtime_bubblewrap_denial")
    }

    fn revoke(&self, _id: SandboxPermissionGrantId) -> Result<(), OperationError> {
        panic!("revoke should not be called by runtime_bubblewrap_denial")
    }
}

#[cfg(target_os = "linux")]
struct AllowSessionInteraction;

#[cfg(target_os = "linux")]
#[async_trait]
impl InteractionHandle for AllowSessionInteraction {
    async fn ask(&self, _request: &InteractionRequest) -> InteractionResponse {
        InteractionResponse::Choice {
            value: Some(ALLOW_SESSION.to_string()),
        }
    }
}

#[cfg(target_os = "linux")]
fn shell_quote(path: &Path) -> String {
    quote_shell_arg(path.to_string_lossy().as_ref())
}
