use agent_contracts::backend::capability::search::{
    GlobRequest, GlobResult, GrepRequest, GrepResult, OperationSearch,
};
use agent_contracts::backend::capability::{
    OperationExec, OperationExport, OperationFileSystem, OperationPathResolver,
};
use agent_contracts::backend::{
    OperationBackend, OperationBackendCapabilities, OperationError, OperationPermissionControl,
};
use agent_contracts::tool::source::DiscoveredTool;
use agent_contracts::InteractionHandle;
use agent_contracts::ToolSource;
use agent_types::tool::call_types::FinalToolCall;
use agent_types::tool::execution_types::{RawToolOutcome, ToolExecutorOutput};
use serde_json::json;
use std::sync::Arc;

use crate::r#impl::builtin::test_support::BackendTestRuntime;
use crate::r#impl::ToolRuntimeServices;

fn glob_tool() -> DiscoveredTool {
    let discovered =
        crate::r#impl::builtin::BuiltinToolSource::new(ToolRuntimeServices::default()).discover();
    discovered
        .into_iter()
        .find(|tool| tool.spec.name().0 == "glob")
        .expect("glob tool")
}

async fn invoke_glob(dir: &std::path::Path) -> serde_json::Value {
    let local = operation_backend::local_backend(dir.to_path_buf(), None, None, None)
        .expect("local backend");
    invoke_glob_with_backend(local).await
}

async fn invoke_glob_with_backend(backend: Arc<dyn OperationBackend>) -> serde_json::Value {
    let runtime = BackendTestRuntime::new(backend);
    let tool = glob_tool();
    let output = tool
        .executor
        .invoke(
            &FinalToolCall {
                call_id: "glob-call".to_string(),
                tool_name: "glob".to_string(),
                input: json!({ "pattern": "*.txt" }),
                extra: None,
            },
            &runtime,
        )
        .await
        .expect("glob execution");
    match output {
        ToolExecutorOutput::Completed {
            raw_outcome: RawToolOutcome::Success { output },
        } => serde_json::from_str(&output).expect("glob JSON output"),
        other => panic!("unexpected glob outcome: {other:?}"),
    }
}

struct PartialGlobBackend {
    inner: Arc<dyn OperationBackend>,
    search: PartialGlobSearch,
}

impl PartialGlobBackend {
    fn new(inner: Arc<dyn OperationBackend>) -> Self {
        Self {
            search: PartialGlobSearch {
                inner: Arc::clone(&inner),
            },
            inner,
        }
    }
}

struct PartialGlobSearch {
    inner: Arc<dyn OperationBackend>,
}

#[async_trait::async_trait]
impl OperationSearch for PartialGlobSearch {
    async fn glob(&self, request: GlobRequest) -> Result<GlobResult, OperationError> {
        let mut result = self.inner.search().glob(request).await?;
        result.truncated = true;
        Ok(result)
    }

    async fn grep(&self, request: GrepRequest) -> Result<GrepResult, OperationError> {
        self.inner.search().grep(request).await
    }
}

#[async_trait::async_trait]
impl OperationBackend for PartialGlobBackend {
    fn backend_id(&self) -> &str {
        self.inner.backend_id()
    }

    fn capabilities(&self) -> OperationBackendCapabilities {
        self.inner.capabilities()
    }

    fn paths(&self) -> &dyn OperationPathResolver {
        self.inner.paths()
    }

    fn files(&self) -> &dyn OperationFileSystem {
        self.inner.files()
    }

    fn search(&self) -> &dyn OperationSearch {
        &self.search
    }

    fn exec(&self) -> &dyn OperationExec {
        self.inner.exec()
    }

    fn export(&self) -> &dyn OperationExport {
        self.inner.export()
    }

    fn attach_interaction(&self, interaction: Arc<dyn InteractionHandle>) {
        self.inner.attach_interaction(interaction);
    }

    fn permission_control(&self) -> Option<&dyn OperationPermissionControl> {
        self.inner.permission_control()
    }

    async fn shutdown(&self) -> Result<(), OperationError> {
        self.inner.shutdown().await
    }
}

fn write_files(dir: &std::path::Path, count: usize) {
    for index in 0..count {
        std::fs::write(dir.join(format!("file-{index:03}.txt")), b"x").expect("write file");
    }
}

#[tokio::test]
async fn exactly_limit_matches_are_not_marked_truncated() {
    let temp = tempfile::tempdir().expect("tempdir");
    write_files(temp.path(), 100);

    let output = invoke_glob(temp.path()).await;

    assert_eq!(output["numFiles"], json!(100));
    assert_eq!(
        output["truncated"],
        json!(false),
        "exactly 100 matches are complete, not capped"
    );
    assert!(output.get("truncationNote").is_none());
}

#[tokio::test]
async fn more_than_limit_matches_are_truncated_to_limit() {
    let temp = tempfile::tempdir().expect("tempdir");
    write_files(temp.path(), 101);

    let output = invoke_glob(temp.path()).await;

    assert_eq!(output["numFiles"], json!(100));
    assert_eq!(
        output["filenames"].as_array().map(Vec::len),
        Some(100),
        "truncated output must still contain at most the cap"
    );
    assert_eq!(output["truncated"], json!(true));
    assert!(output.get("truncationNote").is_some());
}

#[tokio::test]
async fn backend_budget_truncation_is_preserved_below_limit() {
    let temp = tempfile::tempdir().expect("tempdir");
    write_files(temp.path(), 2);
    let local = operation_backend::local_backend(temp.path().to_path_buf(), None, None, None)
        .expect("local backend");
    let output = invoke_glob_with_backend(Arc::new(PartialGlobBackend::new(local))).await;

    assert_eq!(output["numFiles"], json!(2));
    assert_eq!(
        output["truncated"],
        json!(true),
        "backend walk truncation must be preserved even when below the result cap"
    );
    assert!(output.get("truncationNote").is_some());
}
