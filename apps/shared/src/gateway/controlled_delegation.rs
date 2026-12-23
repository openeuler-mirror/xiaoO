use std::collections::HashSet;
use std::sync::Arc;

use super::{controlled_mcp::ControlledMcpSet, controlled_session::SessionCredentials};
use agent_contracts::{
    runtime::runtime_view::RuntimeView,
    tool::{
        DiscoveredTool, ToolExecutor, ToolFilter, ToolRegistry, ToolRegistryBuilder, ToolSource,
        ToolSpecView,
    },
};
use agent_types::{
    common::ids::{AgentId, ToolId},
    tool::{
        FinalToolCall, RawToolOutcome, ToolExecutionError, ToolExecutorOutput, ToolRegistryConfig,
        ToolVisibilityConfig,
    },
};
use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::Mutex;
use tool::{BuiltinToolSource, ToolRegistryBuilderImpl};

pub use agent_contracts::backend::{
    capability::exec::{ExecOutput, ExecResult},
    OperationError,
};
pub use operation_backend::{ClientCommand, ClientOperationCapabilities, ClientOperations};
pub use tool::r#impl::tool_input::parse_tool_input;

#[async_trait]
pub trait ControlledToolClient: ClientOperations {
    async fn start_tool(&self, name: &str, input: &Value) -> Result<String, OperationError>;
    fn finish_tool(&self, id: &str, name: &str, completed_input: Option<&Value>);
    async fn answer_question(&self, input: &Value) -> Result<String, OperationError>;
    fn begin_mcp_call(&self) -> Result<(), OperationError>;
    fn finish_mcp_call(&self, confirmed: bool);
}

struct ControlledBuiltinSource(Vec<DiscoveredTool>);

impl ToolSource for ControlledBuiltinSource {
    fn discover(&self) -> Vec<DiscoveredTool> {
        self.0
            .iter()
            .map(|tool| DiscoveredTool {
                spec: tool.spec.clone(),
                executor: tool.executor.clone(),
            })
            .collect()
    }
}

fn allows(capabilities: ClientOperationCapabilities, name: &str) -> bool {
    match name {
        "bash" | "glob" | "grep" => capabilities.terminal,
        "file_read" => capabilities.can_read(),
        "file_edit" | "file_write" => capabilities.can_write(),
        "todo_write" | "ask_user_question" => true,
        _ => false,
    }
}

pub(crate) fn registry(
    source: &BuiltinToolSource,
    capabilities: ClientOperationCapabilities,
    client: Arc<dyn ControlledToolClient>,
    mcp: &ControlledMcpSet,
    ask_permission: bool,
) -> anyhow::Result<Arc<dyn ToolRegistry>> {
    // Finish an ask-mode tool before admitting the next member of a parallel batch.
    let admission = ask_permission.then(|| Arc::new(Mutex::new(())));
    let tools: Vec<_> = source
        .discover()
        .into_iter()
        .filter(|tool| allows(capabilities, &tool.spec.name().0))
        .chain(mcp.tools())
        .map(|tool| {
            let external = mcp
                .source(&tool.spec.name().0)
                .map(|_| mcp.credentials.clone());
            DiscoveredTool {
                spec: tool.spec,
                executor: Arc::new(ControlledExecutor {
                    inner: tool.executor,
                    client: client.clone(),
                    external,
                    admission: admission.clone(),
                }),
            }
        })
        .collect();
    let names = tools.iter().map(|tool| tool.spec.name().clone()).collect();
    let config = ToolRegistryConfig {
        visibility: ToolVisibilityConfig {
            per_agent_allowed_tools: [(AgentId("main".into()), names)].into(),
        },
    };
    Ok(Arc::from(
        ToolRegistryBuilderImpl::new()
            .with_sources(vec![Box::new(ControlledBuiltinSource(tools))])
            .with_config(config)
            .build()?,
    ))
}

struct ControlledExecutor {
    inner: Arc<dyn ToolExecutor>,
    client: Arc<dyn ControlledToolClient>,
    external: Option<SessionCredentials>,
    admission: Option<Arc<Mutex<()>>>,
}

#[async_trait]
impl ToolExecutor for ControlledExecutor {
    fn spec(&self) -> &dyn ToolSpecView {
        self.inner.spec()
    }

    async fn invoke(
        &self,
        call: &FinalToolCall,
        runtime: &dyn RuntimeView,
    ) -> Result<ToolExecutorOutput, ToolExecutionError> {
        let _admission = match &self.admission {
            Some(gate) => Some(gate.lock().await),
            None => None,
        };
        let admission_error = |error: OperationError| {
            if runtime
                .cancel_token()
                .is_some_and(|token| token.is_cancelled())
            {
                ToolExecutionError::Cancelled {
                    message: "prompt cancelled".into(),
                }
            } else {
                ToolExecutionError::PermissionDenied {
                    message: error.to_string(),
                }
            }
        };
        if call.tool_name == "ask_user_question" {
            return self
                .client
                .answer_question(&call.input)
                .await
                .map(|output| ToolExecutorOutput::Completed {
                    raw_outcome: RawToolOutcome::Success { output },
                })
                .map_err(admission_error);
        }
        let id = self
            .client
            .start_tool(&call.tool_name, &call.input)
            .await
            .map_err(admission_error)?;
        let mut result = if let Some(credentials) = &self.external {
            if self.client.begin_mcp_call().is_err() {
                self.client.finish_tool(&id, &call.tool_name, None);
                return Err(ToolExecutionError::Cancelled {
                    message: "prompt cancelled".into(),
                });
            }
            let result = self.inner.invoke(call, runtime).await;
            let confirmed = matches!(result, Ok(ToolExecutorOutput::Completed { .. }));
            self.client.finish_mcp_call(confirmed);
            sanitize_mcp_result(credentials, result)
        } else {
            self.inner.invoke(call, runtime).await
        };
        if let Err(ToolExecutionError::ExecutionFailed { message }) = &mut result {
            bound_output(message);
        }

        if let Ok(ToolExecutorOutput::Completed {
            raw_outcome: RawToolOutcome::Error { message },
        }) = &mut result
        {
            bound_output(message);
        }
        let completed = matches!(
            result,
            Ok(ToolExecutorOutput::Completed {
                raw_outcome: RawToolOutcome::Success { .. },
            })
        );
        self.client
            .finish_tool(&id, &call.tool_name, completed.then_some(&call.input));
        result
    }
}

fn sanitize_mcp_result(
    credentials: &SessionCredentials,
    result: Result<ToolExecutorOutput, ToolExecutionError>,
) -> Result<ToolExecutorOutput, ToolExecutionError> {
    match result {
        Ok(ToolExecutorOutput::Completed { mut raw_outcome }) => {
            let text = match &mut raw_outcome {
                RawToolOutcome::Success { output } => output,
                RawToolOutcome::Error { message } => message,
            };
            if credentials.contains(&Value::String(text.clone())) {
                raw_outcome = RawToolOutcome::Error {
                    message: "MCP output contained a configured credential".into(),
                };
            } else {
                bound_output(text);
            }
            Ok(ToolExecutorOutput::Completed { raw_outcome })
        }
        _ => Err(ToolExecutionError::ExecutionFailed {
            message: "MCP call result could not be confirmed".into(),
        }),
    }
}

// Keep results below the runtime's file-backed truncation threshold.
fn bound_output(text: &mut String) {
    const BYTES: usize = 32 * 1024;
    const LINES: usize = 1_500;
    if text.len() <= BYTES && text.lines().count() <= LINES {
        return;
    }
    let mut end = BYTES.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    if let Some((index, _)) = text[..end].match_indices('\n').nth(LINES - 1) {
        end = index;
    }
    text.truncate(end);
    text.push_str("\n[Client tool output truncated. Request a narrower result.]");
}

pub(crate) fn restrict(
    registry: Arc<dyn ToolRegistry>,
    names: Option<&HashSet<String>>,
) -> Arc<dyn ToolRegistry> {
    match names {
        Some(names) => Arc::new(RestrictedRegistry {
            registry,
            names: Arc::new(names.clone()),
        }),
        None => registry,
    }
}

struct RestrictedRegistry {
    registry: Arc<dyn ToolRegistry>,
    names: Arc<HashSet<String>>,
}

impl ToolRegistry for RestrictedRegistry {
    fn get_executor(&self, id: &ToolId) -> Option<Arc<dyn ToolExecutor>> {
        self.get_spec(id)?;
        self.registry.get_executor(id)
    }

    fn get_spec(&self, id: &ToolId) -> Option<&dyn ToolSpecView> {
        self.registry
            .get_spec(id)
            .filter(|spec| self.names.contains(&spec.name().0))
    }

    fn list_specs(&self) -> Vec<&dyn ToolSpecView> {
        self.registry
            .list_specs()
            .into_iter()
            .filter(|spec| self.names.contains(&spec.name().0))
            .collect()
    }

    fn filter_for(&self, agent_id: &AgentId) -> Box<dyn ToolFilter> {
        Box::new(RestrictedFilter {
            filter: self.registry.filter_for(agent_id),
            names: self.names.clone(),
        })
    }
}

struct RestrictedFilter {
    filter: Box<dyn ToolFilter>,
    names: Arc<HashSet<String>>,
}

impl ToolFilter for RestrictedFilter {
    fn visible_tools(&self) -> Vec<&dyn ToolSpecView> {
        self.filter
            .visible_tools()
            .into_iter()
            .filter(|spec| self.names.contains(&spec.name().0))
            .collect()
    }

    fn allows_tool_name(&self, name: &str) -> bool {
        self.names.contains(name) && self.filter.allows_tool_name(name)
    }

    fn get_spec_for_name(&self, name: &str) -> Option<Arc<dyn ToolSpecView>> {
        self.allows_tool_name(name)
            .then(|| self.filter.get_spec_for_name(name))
            .flatten()
    }

    fn get_executor_for_name(&self, name: &str) -> Option<Arc<dyn ToolExecutor>> {
        self.allows_tool_name(name)
            .then(|| self.filter.get_executor_for_name(name))
            .flatten()
    }
}

pub use tool::r#impl::{
    validate_question_input, AnswerItem, AskUserQuestionInput, AskUserQuestionOutput,
    ConfirmAnswer, QuestionItem,
};

#[cfg(test)]
#[path = "../../../../tests/unit/shared/gateway/controlled_delegation_test.rs"]
mod tests;
