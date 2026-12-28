use super::*;
use agent_contracts::backend::{
    SandboxPermissionGrantRequest, SandboxPermissionScope, SandboxPolicyDenial,
};

fn policy() -> LocalBackendPolicy {
    LocalBackendPolicy::from_isolation_options(
        Some(LocalIsolationOptions::MacosSeatbelt {
            allow_network: false,
            readable_roots: vec!["/workspace".to_string()],
            writable_roots: vec!["/workspace/tmp".to_string()],
        }),
        Path::new("/workspace"),
        Path::new("/tmp"),
    )
    .unwrap_or_else(|_| LocalBackendPolicy {
        isolation: LocalIsolationConfig::MacosSeatbelt(PathIsolationConfig {
            allow_network: false,
            readable_roots: vec![PathBuf::from("/workspace"), PathBuf::from("/workspace/tmp")],
            writable_roots: vec![PathBuf::from("/workspace/tmp")],
        }),
        grants: Arc::new(Mutex::new(GrantStore::default())),
    })
}

#[test]
fn workspace_read_is_allowed() {
    assert!(policy()
        .check_read(Path::new("/workspace/src/lib.rs"), "file_read")
        .is_ok());
}

#[test]
fn outside_workspace_read_is_denied() {
    assert!(matches!(
        policy().check_read(Path::new("/etc/passwd"), "file_read"),
        Err(OperationError::SandboxPolicyDenied { .. })
    ));
}

#[test]
fn escaped_path_is_denied_after_normalization() {
    assert!(matches!(
        policy().check_read(Path::new("/workspace/../etc/passwd"), "file_read"),
        Err(OperationError::SandboxPolicyDenied { .. })
    ));
}

#[test]
fn writable_root_is_also_readable() {
    assert!(policy()
        .check_read(Path::new("/workspace/tmp/result.txt"), "file_read")
        .is_ok());
    assert!(policy()
        .check_write(Path::new("/workspace/tmp/result.txt"), "file_write")
        .is_ok());
}

#[test]
fn write_outside_writable_root_is_denied() {
    assert!(matches!(
        policy().check_write(Path::new("/workspace/src/lib.rs"), "file_write"),
        Err(OperationError::SandboxPolicyDenied { .. })
    ));
}

#[test]
fn sandbox_denial_for_read_path_requires_existing_host_path() {
    let root = std::env::temp_dir().join(format!(
        "xiaoo-local-policy-read-denial-{}",
        std::process::id()
    ));
    let outside = root.join("outside");
    std::fs::create_dir_all(outside.as_path()).unwrap();
    let file = outside.join("secret.txt");
    std::fs::write(file.as_path(), b"secret").unwrap();
    let policy = LocalBackendPolicy::test_isolated(
        "linux_bubblewrap",
        vec![root.join("workspace")],
        vec![root.join("workspace")],
        true,
    );

    let denial = policy
        .sandbox_denial_for_path(file.as_path(), SandboxPermissionCapability::Read, "bash")
        .unwrap()
        .expect("outside existing file should be denied");
    assert_eq!(denial.isolation, "linux_bubblewrap");
    assert_eq!(denial.capability, SandboxPermissionCapability::Read);

    assert!(policy
        .sandbox_denial_for_path(
            outside.join("missing.txt").as_path(),
            SandboxPermissionCapability::Read,
            "bash",
        )
        .unwrap()
        .is_none());
    let _ = std::fs::remove_dir_all(root.as_path());
}

#[test]
fn sandbox_denial_for_write_path_allows_missing_file_with_existing_parent() {
    let root = std::env::temp_dir().join(format!(
        "xiaoo-local-policy-write-denial-{}",
        std::process::id()
    ));
    let outside = root.join("outside");
    std::fs::create_dir_all(outside.as_path()).unwrap();
    let policy = LocalBackendPolicy::test_isolated(
        "linux_bubblewrap",
        vec![root.join("workspace")],
        vec![root.join("workspace")],
        true,
    );

    let denial = policy
        .sandbox_denial_for_path(
            outside.join("new.txt").as_path(),
            SandboxPermissionCapability::Write,
            "bash",
        )
        .unwrap()
        .expect("new file under existing outside directory should be denied");
    assert_eq!(denial.isolation, "linux_bubblewrap");
    assert_eq!(denial.capability, SandboxPermissionCapability::Write);

    assert!(policy
        .sandbox_denial_for_path(
            outside.join("missing-parent").join("new.txt").as_path(),
            SandboxPermissionCapability::Write,
            "bash",
        )
        .unwrap()
        .is_none());
    let _ = std::fs::remove_dir_all(root.as_path());
}

#[test]
fn sandbox_denial_for_path_skips_already_allowed_roots() {
    let root = std::env::temp_dir().join(format!(
        "xiaoo-local-policy-allowed-denial-{}",
        std::process::id()
    ));
    let workspace = root.join("workspace");
    std::fs::create_dir_all(workspace.as_path()).unwrap();
    let workspace = std::fs::canonicalize(workspace.as_path()).unwrap();
    let file = workspace.join("visible.txt");
    std::fs::write(file.as_path(), b"visible").unwrap();
    let policy = LocalBackendPolicy::test_isolated(
        "linux_bubblewrap",
        vec![workspace.clone()],
        vec![workspace],
        true,
    );

    assert!(policy
        .sandbox_denial_for_path(file.as_path(), SandboxPermissionCapability::Read, "bash")
        .unwrap()
        .is_none());
    let _ = std::fs::remove_dir_all(root.as_path());
}

#[test]
fn granted_read_root_is_allowed() {
    let granted_policy = policy();
    let request = grant_request(
        SandboxPermissionCapability::Read,
        "/outside",
        SandboxPermissionScope::Session,
    );

    granted_policy.grant(request).unwrap();

    assert!(policy()
        .check_read(Path::new("/outside/secret.txt"), "file_read")
        .is_err());
    assert!(granted_policy
        .check_read(Path::new("/outside/secret.txt"), "file_read")
        .is_ok());
}

#[test]
fn granted_write_root_is_also_readable_and_revocable() {
    let policy = policy();
    let id = policy
        .grant(grant_request(
            SandboxPermissionCapability::Write,
            "/outside/result.txt",
            SandboxPermissionScope::Once,
        ))
        .unwrap();

    assert!(policy
        .check_write(Path::new("/outside/result.txt"), "file_write")
        .is_ok());
    assert!(policy
        .check_read(Path::new("/outside/result.txt"), "file_read")
        .is_ok());

    policy.revoke(id).unwrap();

    assert!(matches!(
        policy.check_write(Path::new("/outside/result.txt"), "file_write"),
        Err(OperationError::SandboxPolicyDenied { .. })
    ));
}

#[test]
fn granted_write_path_allows_read_write_and_atomic_temp() {
    let root = std::env::temp_dir().join(format!("xiaoo-local-policy-rw-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(root.as_path());
    std::fs::create_dir_all(root.as_path()).unwrap();
    let root = root.canonicalize().unwrap();
    let file = root.join("runtime.txt");
    std::fs::write(file.as_path(), b"runtime").unwrap();
    let policy = policy();
    let id = policy
        .grant(grant_request(
            SandboxPermissionCapability::Write,
            file.to_string_lossy().as_ref(),
            SandboxPermissionScope::Once,
        ))
        .unwrap();

    assert!(policy.check_read(file.as_path(), "bash").is_ok());
    assert!(policy.check_write(file.as_path(), "bash").is_ok());
    assert!(policy
        .check_write(root.join(".runtime.txt.tmp").as_path(), "file_write")
        .is_ok());

    policy.revoke(id).unwrap();
    let _ = std::fs::remove_dir_all(root.as_path());
}

#[test]
fn profile_includes_granted_roots() {
    let policy = policy();
    policy
        .grant(grant_request(
            SandboxPermissionCapability::Read,
            "/granted",
            SandboxPermissionScope::Session,
        ))
        .unwrap();

    let text = policy.seatbelt_profile().unwrap().to_profile_text();

    assert!(text.contains("\"/granted\""));
}

#[test]
fn exec_runtime_grant_disables_seatbelt_profile_for_exec() {
    let policy = policy();
    assert!(policy.seatbelt_profile().is_some());

    policy
        .grant(grant_request(
            SandboxPermissionCapability::ExecRuntime,
            "<runtime path not reported by macOS Seatbelt>",
            SandboxPermissionScope::Once,
        ))
        .unwrap();

    assert!(policy.seatbelt_profile().is_none());
}

#[test]
fn exec_runtime_session_grant_is_rejected() {
    let policy = policy();

    let result = policy.grant(grant_request(
        SandboxPermissionCapability::ExecRuntime,
        "<runtime path not reported by macOS Seatbelt>",
        SandboxPermissionScope::Session,
    ));

    assert!(matches!(result, Err(OperationError::Unsupported { .. })));
    assert!(policy.seatbelt_profile().is_some());
}

#[test]
fn profile_includes_roots_and_omits_network_when_disabled() {
    let text = policy().seatbelt_profile().unwrap().to_profile_text();
    assert!(text.contains("\"/workspace\""));
    assert!(text.contains("\"/workspace/tmp\""));
    assert!(!text.contains("(allow network*)"));
}

#[test]
fn isolation_options_default_to_allowing_network() {
    for kind in ["macos_seatbelt", "linux_bubblewrap"] {
        let options: LocalIsolationOptions =
            serde_json::from_value(serde_json::json!({ "kind": kind })).unwrap();
        match options {
            LocalIsolationOptions::MacosSeatbelt { allow_network, .. }
            | LocalIsolationOptions::LinuxBubblewrap { allow_network, .. } => {
                assert!(allow_network, "{kind} should default to allowing network");
            }
            _ => panic!("unexpected variant for {kind}"),
        }
    }
}

#[test]
fn bubblewrap_args_bind_configured_roots_and_disable_network() {
    let policy = LocalBackendPolicy::test_isolated(
        "linux_bubblewrap",
        vec![
            PathBuf::from("/workspace"),
            PathBuf::from("/workspace/.tmp"),
        ],
        vec![PathBuf::from("/workspace/.tmp")],
        false,
    );

    let args = policy.bubblewrap_args(Path::new("/workspace")).unwrap();

    assert!(args.iter().any(|arg| arg == "--unshare-net"));
    assert!(args
        .windows(3)
        .any(|window| window == ["--ro-bind", "/workspace", "/workspace"]));
    assert!(args
        .windows(3)
        .any(|window| window == ["--bind", "/workspace/.tmp", "/workspace/.tmp"]));
    assert!(args
        .windows(2)
        .any(|window| window == ["--chdir", "/workspace"]));
}

#[test]
fn exec_runtime_grant_disables_bubblewrap_args_for_exec() {
    let policy = LocalBackendPolicy::test_isolated(
        "linux_bubblewrap",
        vec![PathBuf::from("/workspace")],
        vec![PathBuf::from("/workspace")],
        true,
    );
    assert!(policy.bubblewrap_args(Path::new("/workspace")).is_some());

    policy
        .grant(grant_request(
            SandboxPermissionCapability::ExecRuntime,
            "<runtime path not reported by local sandbox>",
            SandboxPermissionScope::Once,
        ))
        .unwrap();

    assert!(policy.bubblewrap_args(Path::new("/workspace")).is_none());
}

#[test]
fn bubblewrap_denial_reports_linux_isolation() {
    let policy = LocalBackendPolicy::test_isolated(
        "linux_bubblewrap",
        vec![PathBuf::from("/workspace")],
        vec![PathBuf::from("/workspace/tmp")],
        true,
    );

    let error = policy
        .check_write(Path::new("/workspace/src/lib.rs"), "file_write")
        .unwrap_err();

    let OperationError::SandboxPolicyDenied { denial } = error else {
        panic!("expected sandbox denial");
    };
    assert_eq!(denial.isolation, "linux_bubblewrap");
}

fn grant_request(
    capability: SandboxPermissionCapability,
    path: &str,
    scope: SandboxPermissionScope,
) -> SandboxPermissionGrantRequest {
    SandboxPermissionGrantRequest {
        denial: SandboxPolicyDenial {
            backend_id: "local".to_string(),
            isolation: "macos_seatbelt".to_string(),
            operation: "test".to_string(),
            capability,
            path: path.to_string(),
        },
        scope,
    }
}

#[cfg(not(target_os = "macos"))]
#[test]
fn macos_seatbelt_is_unsupported_on_non_macos() {
    let error = LocalBackendPolicy::from_isolation_options(
        Some(LocalIsolationOptions::MacosSeatbelt {
            allow_network: false,
            readable_roots: vec![],
            writable_roots: vec![],
        }),
        Path::new("/workspace"),
        Path::new("/tmp"),
    )
    .unwrap_err();

    assert!(matches!(
        error,
        OperationBackendBuildError::Unsupported { .. }
    ));
}

#[cfg(not(target_os = "linux"))]
#[test]
fn linux_bubblewrap_is_unsupported_on_non_linux() {
    let error = LocalBackendPolicy::from_isolation_options(
        Some(LocalIsolationOptions::LinuxBubblewrap {
            allow_network: false,
            readable_roots: vec![],
            writable_roots: vec![],
        }),
        Path::new("/workspace"),
        Path::new("/tmp"),
    )
    .unwrap_err();

    assert!(matches!(
        error,
        OperationBackendBuildError::Unsupported { .. }
    ));
}

#[test]
fn linux_dynsandbox_config_deserializes_new_format() {
    // Same serde path as config.toml `[operation_backend.options.isolation]`.
    let options: LocalIsolationOptions =
        serde_json::from_value(serde_json::json!({"kind": "linux_dynsandbox"})).unwrap();
    let LocalIsolationOptions::LinuxDynsandbox {
        allow_network,
        no_landlock,
        readable_roots,
        writable_roots,
    } = options
    else {
        panic!("expected dyn sandbox options");
    };

    assert!(allow_network);
    // no_landlock defaults to true (landlock disabled) at this stage.
    assert!(no_landlock);
    assert!(readable_roots.is_empty());
    assert!(writable_roots.is_empty());
}

#[test]
fn linux_dynsandbox_args_bind_configured_roots() {
    let policy = LocalBackendPolicy::test_isolated(
        "linux_dynsandbox",
        vec![
            PathBuf::from("/workspace"),
            PathBuf::from("/workspace/.tmp"),
        ],
        vec![PathBuf::from("/workspace/.tmp")],
        false,
    );

    let args = policy
        .linux_dynsandbox_args(Path::new("/workspace"), None)
        .unwrap();

    assert!(args
        .windows(2)
        .any(|window| window == ["--mount", "/workspace:ro"]));
    assert!(args
        .windows(2)
        .any(|window| window == ["--mount", "/workspace/.tmp:rw"]));
    assert!(args.windows(2).any(|window| window == ["-c", "/workspace"]));
    // test_isolated constructs LinuxDynsandbox with no_landlock=false.
    assert!(!args.iter().any(|arg| arg == "--no-landlock"));
}

#[test]
fn linux_dynsandbox_checks_enforce_configured_roots() {
    let policy = LocalBackendPolicy::test_isolated(
        "linux_dynsandbox",
        vec![PathBuf::from("/workspace")],
        vec![PathBuf::from("/workspace/.tmp")],
        false,
    );

    // Within configured roots -> allowed.
    assert!(policy
        .check_write(Path::new("/workspace/.tmp/out.txt"), "file_write")
        .is_ok());
    assert!(policy
        .check_read(Path::new("/workspace/src/lib.rs"), "file_read")
        .is_ok());
    // Outside configured roots -> denied (reuses bwrap's path checks).
    let error = policy
        .check_read(Path::new("/etc/passwd"), "file_read")
        .unwrap_err();
    let OperationError::SandboxPolicyDenied { denial } = error else {
        panic!("expected sandbox denial");
    };
    assert_eq!(denial.isolation, "linux_dynsandbox");
}

#[test]
fn filesystem_root_detection_covers_unix_roots() {
    assert!(is_filesystem_root(Path::new("/")));
    assert!(is_filesystem_root(Path::new("//")));
    assert!(!is_filesystem_root(Path::new("/tmp")));
    assert_eq!(
        write_grant_root(Path::new("/top-level.txt")),
        PathBuf::from("/top-level.txt")
    );
    assert!(!is_authorizable_write_target(Path::new("/")));

    let denial = SandboxPolicyDenial {
        backend_id: "local".to_string(),
        isolation: "linux_bubblewrap".to_string(),
        operation: "bash".to_string(),
        capability: SandboxPermissionCapability::Write,
        path: "/".to_string(),
    };
    let error = policy()
        .grant(SandboxPermissionGrantRequest {
            denial,
            scope: SandboxPermissionScope::Once,
        })
        .expect_err("a root write grant must be rejected");
    assert!(matches!(error, OperationError::InvalidPath { .. }));
}

#[cfg(windows)]
#[test]
fn filesystem_root_detection_covers_windows_drive_and_unc_roots() {
    assert!(is_filesystem_root(Path::new("C:\\")));
    assert!(is_filesystem_root(Path::new("\\\\server\\share")));
    assert!(is_filesystem_root(Path::new("\\\\server\\share\\")));
    assert!(!is_filesystem_root(Path::new("C:\\dir")));
    assert_eq!(
        write_grant_root(Path::new("C:\\top-level.txt")),
        PathBuf::from("C:\\top-level.txt")
    );
    assert!(!is_authorizable_write_target(Path::new("C:\\")));
}

impl super::LocalBackendPolicy {
    pub(crate) fn test_isolated(
        isolation_name: &str,
        readable_roots: Vec<PathBuf>,
        writable_roots: Vec<PathBuf>,
        allow_network: bool,
    ) -> Self {
        let config = PathIsolationConfig {
            allow_network,
            readable_roots,
            writable_roots,
        };
        let isolation = match isolation_name {
            "linux_bubblewrap" => LocalIsolationConfig::LinuxBubblewrap(config),
            "linux_dynsandbox" => LocalIsolationConfig::LinuxDynsandbox(LinuxDynsandboxOptions {
                roots: config.clone(),
            }),
            _ => LocalIsolationConfig::MacosSeatbelt(config),
        };
        Self {
            isolation,
            grants: Arc::new(Mutex::new(GrantStore::default())),
        }
    }
}

impl super::LocalBackendPolicy {
    pub(crate) fn test_macos_seatbelt(
        readable_roots: Vec<PathBuf>,
        writable_roots: Vec<PathBuf>,
        allow_network: bool,
    ) -> Self {
        Self::test_isolated(
            "macos_seatbelt",
            readable_roots,
            writable_roots,
            allow_network,
        )
    }
}

#[test]
fn check_write_returns_the_normalized_path() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let policy = LocalBackendPolicy::test_isolated(
        "linux_dynsandbox",
        vec![root.clone()],
        vec![root.clone()],
        false,
    );

    let requested = root.join("out.txt");
    let resolved = policy
        .check_write(requested.as_path(), "file_write")
        .unwrap();

    assert_eq!(resolved, requested);
}

#[test]
fn check_read_and_exec_cwd_return_the_normalized_path() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let file = root.join("in.txt");
    std::fs::write(file.as_path(), b"input").unwrap();
    let policy = LocalBackendPolicy::test_isolated(
        "linux_dynsandbox",
        vec![root.clone()],
        vec![root.clone()],
        false,
    );

    assert_eq!(
        policy.check_read(file.as_path(), "file_read").unwrap(),
        file
    );
    assert_eq!(policy.check_exec_cwd(root.as_path()).unwrap(), root);
}

#[cfg(unix)]
#[test]
fn check_read_returns_the_resolved_symlink_target() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let target = root.join("target.txt");
    std::fs::write(target.as_path(), b"input").unwrap();
    let link = root.join("link.txt");
    std::os::unix::fs::symlink(target.as_path(), link.as_path()).unwrap();
    let policy = LocalBackendPolicy::test_isolated(
        "linux_dynsandbox",
        vec![root.clone()],
        vec![root],
        false,
    );

    assert_eq!(
        policy.check_read(link.as_path(), "file_read").unwrap(),
        target
    );
}

#[cfg(unix)]
#[test]
fn grant_does_not_follow_a_symlink_swapped_after_denial() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    let docs = workspace.join("docs");
    let outside = root.join("outside");
    std::fs::create_dir_all(docs.as_path()).unwrap();
    std::fs::create_dir_all(outside.as_path()).unwrap();
    std::fs::write(outside.join("secret.txt").as_path(), b"secret").unwrap();
    let policy = LocalBackendPolicy::test_isolated(
        "linux_dynsandbox",
        vec![workspace.clone()],
        vec![workspace],
        false,
    );
    let request = grant_request(
        SandboxPermissionCapability::Read,
        docs.to_string_lossy().as_ref(),
        SandboxPermissionScope::Once,
    );

    std::fs::remove_dir_all(docs.as_path()).unwrap();
    std::os::unix::fs::symlink(outside.as_path(), docs.as_path()).unwrap();
    assert!(
        matches!(
            policy.grant(request),
            Err(OperationError::InvalidPath { .. })
        ),
        "a grant must reject a path that was replaced after the denial"
    );

    let target = outside.join("secret.txt");
    assert!(
        policy.check_read(target.as_path(), "file_read").is_err(),
        "a grant must not follow a symlink swapped in after the denial"
    );
    assert!(policy
        .check_read(docs.join("secret.txt").as_path(), "file_read")
        .is_err());
}

#[cfg(unix)]
#[test]
fn grant_rejects_noncanonical_denial_paths() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let real = root.join("real");
    std::fs::create_dir_all(real.as_path()).unwrap();
    let file = real.join("secret.txt");
    std::fs::write(file.as_path(), b"secret").unwrap();
    let link = root.join("link");
    std::os::unix::fs::symlink(real.as_path(), link.as_path()).unwrap();
    let policy = policy();

    let read_request = grant_request(
        SandboxPermissionCapability::Read,
        link.join("secret.txt").to_string_lossy().as_ref(),
        SandboxPermissionScope::Once,
    );
    assert!(
        matches!(
            policy.grant(read_request),
            Err(OperationError::InvalidPath { .. })
        ),
        "a grant must not store a lexical path that check_* can never match"
    );

    let write_request = grant_request(
        SandboxPermissionCapability::Write,
        link.join("new.txt").to_string_lossy().as_ref(),
        SandboxPermissionScope::Once,
    );
    assert!(matches!(
        policy.grant(write_request),
        Err(OperationError::InvalidPath { .. })
    ));
    assert!(policy.check_read(file.as_path(), "file_read").is_err());
}

#[cfg(unix)]
fn grant_then_swap_view(
    isolation_name: &str,
    render: impl Fn(&LocalBackendPolicy, &Path) -> String,
) -> (String, String, String) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    let docs = workspace.join("docs");
    let outside = root.join("outside");
    std::fs::create_dir_all(docs.as_path()).unwrap();
    std::fs::create_dir_all(outside.as_path()).unwrap();
    let policy = LocalBackendPolicy::test_isolated(
        isolation_name,
        vec![workspace.clone()],
        vec![workspace.clone()],
        false,
    );
    policy
        .grant(grant_request(
            SandboxPermissionCapability::Read,
            docs.to_string_lossy().as_ref(),
            SandboxPermissionScope::Once,
        ))
        .unwrap();
    let before = render(&policy, workspace.as_path());

    std::fs::remove_dir_all(docs.as_path()).unwrap();
    std::os::unix::fs::symlink(outside.as_path(), docs.as_path()).unwrap();
    let after = render(&policy, workspace.as_path());
    (before, after, docs.display().to_string())
}

#[cfg(unix)]
#[test]
fn sandbox_outputs_drop_grants_after_approved_path_is_swapped() {
    for (label, (before, after, docs)) in [
        (
            "bubblewrap",
            grant_then_swap_view("linux_bubblewrap", |policy, cwd| {
                policy.bubblewrap_args(cwd).unwrap().join("\n")
            }),
        ),
        (
            "dynsandbox",
            grant_then_swap_view("linux_dynsandbox", |policy, cwd| {
                policy.linux_dynsandbox_args(cwd, None).unwrap().join("\n")
            }),
        ),
        (
            "seatbelt",
            grant_then_swap_view("macos_seatbelt", |policy, _| {
                policy.seatbelt_profile().unwrap().to_profile_text()
            }),
        ),
    ] {
        assert!(
            before.contains(&docs),
            "{label} should include the grant before the swap: {before}"
        );
        assert!(
            !after.contains(&docs),
            "{label} must drop the grant after the swap: {after}"
        );
    }
}

#[cfg(unix)]
#[test]
fn unresolvable_paths_skip_denial_probe_but_stay_fail_closed_for_io() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(workspace.join("tmp").as_path()).unwrap();
    let loop_path = workspace.join("loop");
    std::os::unix::fs::symlink("loop", loop_path.as_path()).unwrap();
    let policy = LocalBackendPolicy::test_isolated(
        "linux_dynsandbox",
        vec![workspace.clone()],
        vec![workspace.clone()],
        false,
    );

    assert!(
        matches!(
            policy.sandbox_denial_for_path(&loop_path, SandboxPermissionCapability::Read, "bash"),
            Ok(None)
        ),
        "an unresolvable path must not surface InvalidPath from the denial probe"
    );
    assert!(matches!(
        policy.check_read(loop_path.as_path(), "file_read"),
        Err(OperationError::InvalidPath { .. })
    ));
    assert!(matches!(
        policy.sandbox_denial_for_path(&loop_path, SandboxPermissionCapability::Write, "bash"),
        Ok(None)
    ));
    assert!(matches!(
        policy.check_write(loop_path.as_path(), "file_write"),
        Err(OperationError::InvalidPath { .. })
    ));
}

#[cfg(unix)]
#[test]
fn permission_denied_paths_skip_denial_probe() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    let locked = workspace.join("locked");
    std::fs::create_dir_all(locked.as_path()).unwrap();
    let secret = locked.join("secret.txt");
    std::fs::write(secret.as_path(), b"secret").unwrap();
    std::fs::set_permissions(locked.as_path(), std::fs::Permissions::from_mode(0o000)).unwrap();

    // Root ignores directory permission bits; only assert when the platform
    // actually reports EACCES for this user.
    if std::fs::canonicalize(secret.as_path()).is_err() {
        let policy = LocalBackendPolicy::test_isolated(
            "linux_dynsandbox",
            vec![workspace.clone()],
            vec![workspace.clone()],
            false,
        );
        assert!(matches!(
            policy.sandbox_denial_for_path(
                secret.as_path(),
                SandboxPermissionCapability::Read,
                "bash"
            ),
            Ok(None)
        ));
        assert!(matches!(
            policy.check_read(secret.as_path(), "file_read"),
            Err(OperationError::InvalidPath { .. })
        ));
    }

    std::fs::set_permissions(locked.as_path(), std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[test]
fn check_read_resolves_missing_leaf_through_symlinked_ancestor() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    let outside = root.join("outside");
    std::fs::create_dir_all(workspace.as_path()).unwrap();
    std::fs::create_dir_all(outside.as_path()).unwrap();
    let link = workspace.join("link");
    std::os::unix::fs::symlink(outside.as_path(), link.as_path()).unwrap();
    let policy = LocalBackendPolicy::test_isolated(
        "linux_dynsandbox",
        vec![workspace.clone()],
        vec![workspace.clone()],
        false,
    );

    let escaped = link.join("missing.txt");
    assert!(matches!(
        policy.check_read(escaped.as_path(), "file_read"),
        Err(OperationError::SandboxPolicyDenied { .. })
    ));
    assert!(matches!(
        policy.check_stat(escaped.as_path(), "stat"),
        Err(OperationError::SandboxPolicyDenied { .. })
    ));

    let dangling = workspace.join("dangling");
    std::os::unix::fs::symlink(outside.join("missing.txt"), dangling.as_path()).unwrap();
    assert_eq!(
        policy.check_stat(dangling.as_path(), "stat").unwrap(),
        dangling
    );
    assert!(matches!(
        policy.check_read(dangling.as_path(), "file_read"),
        Err(OperationError::InvalidPath { .. })
    ));

    let notdir = workspace.join("notdir");
    std::fs::write(notdir.as_path(), b"file").unwrap();
    let through_file = notdir.join("child");
    assert!(matches!(
        policy.check_read(through_file.as_path(), "file_read"),
        Err(OperationError::InvalidPath { .. })
    ));
    assert!(matches!(
        policy.sandbox_denial_for_path(
            through_file.as_path(),
            SandboxPermissionCapability::Read,
            "bash"
        ),
        Ok(None)
    ));
}

#[cfg(unix)]
#[test]
fn stat_denial_for_outside_symlink_is_grantable() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    let outside = root.join("outside");
    std::fs::create_dir_all(workspace.as_path()).unwrap();
    std::fs::create_dir_all(outside.as_path()).unwrap();
    let target = outside.join("real.txt");
    std::fs::write(target.as_path(), b"secret").unwrap();
    let link = outside.join("link.txt");
    std::os::unix::fs::symlink(target.as_path(), link.as_path()).unwrap();
    let policy = LocalBackendPolicy::test_isolated(
        "linux_bubblewrap",
        vec![workspace.clone()],
        vec![workspace],
        false,
    );

    let OperationError::SandboxPolicyDenied { denial } =
        policy.check_stat(link.as_path(), "stat").unwrap_err()
    else {
        panic!("expected a sandbox denial for an outside symlink");
    };
    assert_eq!(denial.path, target.display().to_string());

    let id = policy
        .grant(grant_request(
            SandboxPermissionCapability::Read,
            denial.path.as_str(),
            SandboxPermissionScope::Once,
        ))
        .expect("the canonical target denial must be grantable");
    policy
        .check_stat(link.as_path(), "stat")
        .expect("stat retry must succeed after approving the target");
    policy
        .check_read(link.as_path(), "file_read")
        .expect("read retry must succeed after approving the target");
    policy.revoke(id).unwrap();
}
