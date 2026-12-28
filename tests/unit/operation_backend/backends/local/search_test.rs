use super::*;
use crate::backends::local::backend::LocalBackendState;
use crate::backends::local::policy::LocalBackendPolicy;
use agent_contracts::backend::BackendPath;

fn search(root: &Path) -> LocalSearch {
    let workspace = root.join("workspace");
    let temp = workspace.join("tmp");
    std::fs::create_dir_all(temp.as_path()).unwrap();
    let workspace = workspace.canonicalize().unwrap();
    let temp = temp.canonicalize().unwrap();
    LocalSearch::new(Arc::new(LocalBackendState {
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
fn grep_outside_policy_root_is_denied() {
    let root =
        std::env::temp_dir().join(format!("xiaoo-local-search-policy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(root.as_path());
    std::fs::create_dir_all(root.join("workspace")).unwrap();
    std::fs::create_dir_all(root.join("outside")).unwrap();
    let search = search(root.as_path());

    let result = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(search.grep(GrepRequest {
            base_dir: BackendPath::from_raw(root.join("outside").display().to_string()),
            query: "secret".to_string(),
            mode: GrepMode::Content,
            include: None,
            head_limit: None,
        }));

    assert!(matches!(
        result,
        Err(OperationError::SandboxPolicyDenied { .. })
    ));
    let _ = std::fs::remove_dir_all(root.as_path());
}

#[test]
fn search_budget_stops_after_entry_limit() {
    let mut budget = SearchBudget::with_limits(2, Duration::from_secs(60));
    assert!(budget.visit());
    assert!(budget.visit());
    assert!(!budget.visit(), "third visit must exceed the entry budget");
    assert!(budget.exhausted, "exhausted flag must be set");
}

#[test]
fn search_budget_stops_after_deadline() {
    let mut budget = SearchBudget::with_limits(1_000, Duration::from_millis(0));
    assert!(!budget.visit(), "expired budget must stop the walk");
    assert!(budget.exhausted, "exhausted flag must be set");
}

#[test]
fn collect_files_stops_flat_directory_at_budget_and_reports_truncated() {
    let root = std::env::temp_dir().join(format!("xiaoo-flat-budget-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(root.as_path());
    let workspace = root.join("workspace");
    std::fs::create_dir_all(workspace.join("tmp")).unwrap();
    let flat = workspace.join("flat");
    std::fs::create_dir_all(&flat).unwrap();
    for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        std::fs::write(flat.join(name), b"x").unwrap();
    }
    let search = search(root.as_path());
    let state = Arc::clone(&search._state);
    let mut budget = SearchBudget::with_limits(2, Duration::from_secs(60));
    let mut entries = Vec::new();
    let mut truncated = false;

    collect_files(
        state.as_ref(),
        flat.as_path(),
        flat.as_path(),
        &mut budget,
        &mut entries,
        &mut truncated,
    )
    .unwrap();

    assert!(truncated, "flat directory must stop at the entry budget");
    assert_eq!(entries.len(), 2, "only the first two entries are visited");
    let _ = std::fs::remove_dir_all(root.as_path());
}

#[test]
fn collect_paths_stops_recursion_at_budget_and_reports_truncated() {
    let root = std::env::temp_dir().join(format!("xiaoo-walk-budget-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(root.as_path());
    let workspace = root.join("workspace");
    std::fs::create_dir_all(workspace.join("tmp")).unwrap();
    std::fs::create_dir_all(workspace.join("a/b/c")).unwrap();
    std::fs::create_dir_all(workspace.join("d/e/f")).unwrap();
    let search = search(root.as_path());
    let state = Arc::clone(&search._state);
    let pattern = Pattern::new("*").unwrap();
    let mut budget = SearchBudget::with_limits(2, Duration::from_secs(60));
    let mut entries = Vec::new();
    let mut truncated = false;

    collect_paths(
        state.as_ref(),
        workspace.as_path(),
        workspace.as_path(),
        &pattern,
        None,
        &mut budget,
        &mut entries,
        &mut truncated,
    )
    .unwrap();

    assert!(truncated, "recursive walk must stop at the entry budget");
    let _ = std::fs::remove_dir_all(root.as_path());
}

#[cfg(unix)]
#[test]
fn glob_matches_symlink_by_its_visible_name() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let logs = root.join("workspace").join("logs");
    let archive = logs.join("archive");
    std::fs::create_dir_all(archive.as_path()).unwrap();
    std::fs::write(archive.join("app.gz").as_path(), b"archive").unwrap();
    let link = logs.join("current.log");
    std::os::unix::fs::symlink(archive.join("app.gz").as_path(), link.as_path()).unwrap();
    let search = search(root.as_path());

    let result = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(search.glob(GlobRequest {
            pattern: "current.log".to_string(),
            base_dir: Some(BackendPath::from_raw(logs.display().to_string())),
            limit: None,
        }))
        .unwrap();

    assert!(!result.truncated);
    assert_eq!(
        result
            .entries
            .iter()
            .map(|path| path.native().to_string())
            .collect::<Vec<_>>(),
        vec![link.display().to_string()],
        "glob must report the symlink entry under its visible name"
    );
}

#[cfg(unix)]
#[test]
fn grep_reports_and_filters_symlink_by_its_visible_name() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let logs = root.join("workspace").join("logs");
    let archive = logs.join("archive");
    std::fs::create_dir_all(archive.as_path()).unwrap();
    std::fs::write(archive.join("app.gz").as_path(), b"needle").unwrap();
    let link = logs.join("current.log");
    std::os::unix::fs::symlink(archive.join("app.gz").as_path(), link.as_path()).unwrap();
    let search = search(root.as_path());

    let result = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(search.grep(GrepRequest {
            base_dir: BackendPath::from_raw(logs.display().to_string()),
            query: "needle".to_string(),
            mode: GrepMode::FilesWithMatches,
            include: Some("*.log".to_string()),
            head_limit: None,
        }))
        .unwrap();

    assert!(!result.truncated);
    assert_eq!(result.entries, vec![link.display().to_string()]);
}

#[cfg(unix)]
#[test]
fn walk_skips_unresolvable_entries_instead_of_aborting() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(workspace.join("tmp")).unwrap();
    let file = workspace.join("ok.txt");
    std::fs::write(file.as_path(), b"needle").unwrap();
    std::os::unix::fs::symlink("loop", workspace.join("loop").as_path()).unwrap();
    let search = search(root.as_path());

    let glob = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(search.glob(GlobRequest {
            pattern: "*.txt".to_string(),
            base_dir: Some(BackendPath::from_raw(workspace.display().to_string())),
            limit: None,
        }))
        .unwrap();
    assert_eq!(
        glob.entries
            .iter()
            .map(|path| path.native().to_string())
            .collect::<Vec<_>>(),
        vec![file.display().to_string()],
        "a symlink loop entry must be skipped, not abort the walk"
    );
    assert!(glob.truncated, "skipped entries make the result partial");

    let grep = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(search.grep(GrepRequest {
            base_dir: BackendPath::from_raw(workspace.display().to_string()),
            query: "needle".to_string(),
            mode: GrepMode::FilesWithMatches,
            include: Some("*.txt".to_string()),
            head_limit: None,
        }))
        .unwrap();
    assert_eq!(grep.entries, vec![file.display().to_string()]);
    assert!(grep.truncated, "skipped entries make the result partial");
}

#[cfg(unix)]
#[test]
fn walk_marks_truncated_when_skipping_unreadable_directory() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(workspace.join("locked").as_path()).unwrap();
    let ok = workspace.join("ok.txt");
    std::fs::write(ok.as_path(), b"needle").unwrap();
    let locked = workspace.join("locked");
    std::fs::set_permissions(locked.as_path(), std::fs::Permissions::from_mode(0o000)).unwrap();
    let blocked = std::fs::read_dir(&locked).is_err();
    let search = search(root.as_path());

    let glob = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(search.glob(GlobRequest {
            pattern: "*.txt".to_string(),
            base_dir: Some(BackendPath::from_raw(workspace.display().to_string())),
            limit: None,
        }))
        .unwrap();
    let grep = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(search.grep(GrepRequest {
            base_dir: BackendPath::from_raw(workspace.display().to_string()),
            query: "needle".to_string(),
            mode: GrepMode::FilesWithMatches,
            include: Some("*.txt".to_string()),
            head_limit: None,
        }))
        .unwrap();

    if blocked {
        assert!(
            glob.truncated,
            "an unreadable directory must mark glob results as partial"
        );
        assert_eq!(
            glob.entries
                .iter()
                .map(|path| path.native().to_string())
                .collect::<Vec<_>>(),
            vec![ok.display().to_string()]
        );
        assert!(
            grep.truncated,
            "an unreadable directory must mark grep results as partial"
        );
        assert_eq!(grep.entries, vec![ok.display().to_string()]);
    }
    std::fs::set_permissions(locked.as_path(), std::fs::Permissions::from_mode(0o755)).unwrap();
}
