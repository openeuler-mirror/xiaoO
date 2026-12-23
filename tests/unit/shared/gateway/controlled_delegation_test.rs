use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use xiaoo_api::runtime::NoopRuntimeView;

#[derive(Default)]
struct CancelledMcpClient {
    finished: AtomicBool,
}

#[async_trait]
impl ClientOperations for CancelledMcpClient {
    async fn read_text(&self, _: &str) -> Result<String, OperationError> {
        unreachable!()
    }

    async fn write_text(&self, _: &str, _: String) -> Result<(), OperationError> {
        unreachable!()
    }

    async fn run_terminal(&self, _: ClientCommand) -> Result<ExecResult, OperationError> {
        unreachable!()
    }
}

#[async_trait]
impl ControlledToolClient for CancelledMcpClient {
    async fn start_tool(&self, _: &str, _: &Value) -> Result<String, OperationError> {
        Ok("announced-tool".into())
    }

    fn finish_tool(&self, id: &str, name: &str, completed_input: Option<&Value>) {
        assert_eq!(id, "announced-tool");
        assert_eq!(name, "mcp__fixture__ping");
        assert!(completed_input.is_none());
        assert!(!self.finished.swap(true, Ordering::Relaxed));
    }

    async fn answer_question(&self, _: &Value) -> Result<String, OperationError> {
        unreachable!()
    }

    fn begin_mcp_call(&self) -> Result<(), OperationError> {
        Err(OperationError::Transport {
            message: "prompt cancelled".into(),
        })
    }

    fn finish_mcp_call(&self, _: bool) {
        panic!("an MCP call that never began cannot be finished");
    }
}

struct UncalledMcpTool;

#[async_trait]
impl ToolExecutor for UncalledMcpTool {
    fn spec(&self) -> &dyn ToolSpecView {
        unreachable!()
    }

    async fn invoke(
        &self,
        _: &FinalToolCall,
        _: &dyn RuntimeView,
    ) -> Result<ToolExecutorOutput, ToolExecutionError> {
        panic!("a rejected MCP call cannot reach the tool");
    }
}

#[tokio::test]
async fn cancelled_mcp_start_finishes_announced_tool() {
    let client = Arc::new(CancelledMcpClient::default());
    let executor = ControlledExecutor {
        inner: Arc::new(UncalledMcpTool),
        client: client.clone(),
        external: Some(Default::default()),
        admission: None,
    };
    let call = FinalToolCall {
        tool_name: "mcp__fixture__ping".into(),
        ..Default::default()
    };
    let result = executor.invoke(&call, &NoopRuntimeView::new()).await;
    assert!(matches!(result, Err(ToolExecutionError::Cancelled { .. })));
    assert!(client.finished.load(Ordering::Relaxed));
}
