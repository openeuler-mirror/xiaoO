use agent_contracts::runtime::runtime_view::RuntimeView;
use agent_contracts::tool::{ToolExecutor, ToolSpecView};
use agent_types::tool::call_types::FinalToolCall;
use agent_types::tool::execution_types::{RawToolOutcome, ToolExecutionError, ToolExecutorOutput};
use async_trait::async_trait;
use std::sync::Arc;

use super::spec::McpToolSpec;

pub struct McpToolExecutor {
    spec: Arc<McpToolSpec>,
    client: Arc<mcp::McpClient>,
    tool_name: String,
    confirm_server_errors: bool,
}

impl McpToolExecutor {
    pub fn new(
        spec: Arc<McpToolSpec>,
        client: Arc<mcp::McpClient>,
        tool_name: String,
        confirm_server_errors: bool,
    ) -> Self {
        Self {
            spec,
            client,
            tool_name,
            confirm_server_errors,
        }
    }
}

#[async_trait]
impl ToolExecutor for McpToolExecutor {
    fn spec(&self) -> &dyn ToolSpecView {
        self.spec.as_ref()
    }

    async fn invoke(
        &self,
        call: &FinalToolCall,
        runtime: &dyn RuntimeView,
    ) -> Result<ToolExecutorOutput, ToolExecutionError> {
        // The runtime only carries a token when the turn is cancellable.
        // Passing it down stops this call from waiting for a slow MCP tool
        // after the user cancels, and lets the transport tell the server.
        let cancel = runtime.cancel_token();
        let result = match self
            .client
            .call_tool_with_progress(
                &self.tool_name,
                call.input.clone(),
                cancel.as_ref(),
                &|message| {
                    runtime.tool_events().progress(&call.call_id, message);
                },
            )
            .await
        {
            Ok(result) => result,
            Err(mcp::McpError::ServerError { .. }) if self.confirm_server_errors => {
                return Ok(ToolExecutorOutput::Completed {
                    raw_outcome: RawToolOutcome::Error {
                        message: "MCP server rejected the tool call".into(),
                    },
                });
            }
            // Cancellation is a turn-level outcome, not a tool failure:
            // tool_exec drops it from the transcript and the event stream.
            Err(mcp::McpError::Cancelled) => {
                return Err(ToolExecutionError::Cancelled {
                    message: format!(
                        "mcp tool '{}' on server '{}' cancelled",
                        self.tool_name,
                        self.client.server_name(),
                    ),
                });
            }
            Err(error) => {
                return Err(ToolExecutionError::ExecutionFailed {
                    message: format!(
                        "mcp tool '{}' on server '{}' failed: {error}",
                        self.tool_name,
                        self.client.server_name(),
                    ),
                });
            }
        };

        let output = result.flatten_text();
        let raw_outcome = if result.is_error {
            RawToolOutcome::Error { message: output }
        } else {
            RawToolOutcome::Success { output }
        };

        Ok(ToolExecutorOutput::Completed { raw_outcome })
    }
}
