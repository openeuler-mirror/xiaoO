use super::*;
use crate::backends::local::backend::LocalBackendState;
use crate::backends::local::policy::LocalBackendPolicy;
use agent_contracts::backend::BackendPath;

fn search(root: &Path) -> LocalSearch {
    let workspace = root.join("workspace");
    let temp = workspace.join("tmp");
    std::fs::create_dir_all(temp.as_path()).unwrap();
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
