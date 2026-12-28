use async_trait::async_trait;
use std::sync::Arc;

use agent_contracts::backend::capability::path::{ResolveBase, ResolvePathRequest};
use agent_contracts::backend::capability::search::GlobRequest;
use agent_contracts::backend::BackendPath;
use agent_contracts::runtime::runtime_view::RuntimeView;
use agent_contracts::tool::{ToolExecutor, ToolSpecView};
use agent_types::tool::call_types::FinalToolCall;
use agent_types::tool::execution_types::{RawToolOutcome, ToolExecutionError, ToolExecutorOutput};

use super::super::validation::backend as validation;
use super::constants::GLOB_LIMIT;
use super::input::GlobInput;
use super::output::GlobOutput;
use super::spec::GlobToolSpec;
use crate::r#impl::fs_timeout::timed_on_backend;

pub struct GlobToolExecutor {
    spec: Arc<GlobToolSpec>,
}

impl GlobToolExecutor {
    pub fn new(spec: Arc<GlobToolSpec>) -> Self {
        Self { spec }
    }

    async fn resolve_and_validate_base_dir(
        path: Option<&str>,
        backend: &dyn agent_contracts::backend::OperationBackend,
    ) -> Result<Option<BackendPath>, String> {
        let Some(path) = path else {
            return Ok(None);
        };

        let path_str = path.trim();

        let validation_result = validation::validate_path_shape(path_str);
        if !validation_result.result {
            return Err(validation_result
                .message
                .unwrap_or_else(|| "Validation failed".to_string()));
        }

        let resolved = timed_on_backend(
            backend,
            "glob resolve_path",
            backend.paths().resolve_path(ResolvePathRequest {
                raw_path: path_str.to_string(),
                base: ResolveBase::WorkspaceRoot,
            }),
        )
        .await
        .map_err(|e| format!("Failed to resolve path: {}", e))?;

        let stat = timed_on_backend(backend, "glob stat", backend.files().stat(&resolved))
            .await
            .map_err(|e| format!("Failed to stat path: {}", e))?;

        let validation_result = validation::validate_base_dir(path, &stat);
        if !validation_result.result {
            return Err(validation_result
                .message
                .unwrap_or_else(|| "Validation failed".to_string()));
        }

        Ok(Some(resolved))
    }

    fn format_output(
        paths: &[BackendPath],
        truncated: bool,
        duration_ms: u64,
        client: bool,
    ) -> Result<String, String> {
        let filenames: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
        let num_files = filenames.len() as u64;

        let truncation_note = truncated.then(|| {
            format!(
                "Results capped at {GLOB_LIMIT} matches; the glob backend does not page. \
                 Narrow the `pattern` or pass a more specific `path` to surface the rest."
            )
        });

        let output = GlobOutput {
            duration_ms,
            num_files,
            filenames,
            truncated,
            truncation_note,
        };

        super::super::super::result_json(&output, client)
            .map_err(|e| format!("Failed to serialize output: {}", e))
    }
}

#[async_trait]
impl ToolExecutor for GlobToolExecutor {
    fn spec(&self) -> &dyn ToolSpecView {
        self.spec.as_ref()
    }

    async fn invoke(
        &self,
        call: &FinalToolCall,
        runtime: &dyn RuntimeView,
    ) -> Result<ToolExecutorOutput, ToolExecutionError> {
        let input: GlobInput = serde_json::from_value(call.input.clone()).map_err(|e| {
            ToolExecutionError::ExecutionFailed {
                message: format!("Failed to parse input: {}", e),
            }
        })?;

        let backend = runtime.operation_backend();
        if backend.is_none() {
            return Ok(ToolExecutorOutput::Completed {
                raw_outcome: RawToolOutcome::Error {
                    message: "glob requires operation backend access, but none is configured"
                        .to_string(),
                },
            });
        }
        let backend = backend.unwrap();

        let base_dir = Self::resolve_and_validate_base_dir(input.path.as_deref(), &*backend)
            .await
            .map_err(|message| ToolExecutionError::ExecutionFailed { message })?;

        let start = std::time::Instant::now();

        let request = GlobRequest {
            pattern: input.pattern.clone(),
            base_dir,
            // Ask for one sentinel beyond the cap so an exact-limit result is
            // known to be complete instead of being reported as truncated.
            limit: Some(GLOB_LIMIT + 1),
        };

        let mut result = timed_on_backend(backend.as_ref(), "glob", backend.search().glob(request))
            .await
            .map_err(|e| ToolExecutionError::ExecutionFailed {
                message: format!("Backend glob failed: {}", e),
            })?;

        let duration_ms = start.elapsed().as_millis() as u64;

        let truncated = result.truncated || result.entries.len() > GLOB_LIMIT;
        if result.entries.len() > GLOB_LIMIT {
            result.entries.truncate(GLOB_LIMIT);
        }

        let output = Self::format_output(
            &result.entries,
            truncated,
            duration_ms,
            backend.requires_text_files(),
        )
        .map_err(|message| ToolExecutionError::ExecutionFailed { message })?;

        Ok(ToolExecutorOutput::Completed {
            raw_outcome: RawToolOutcome::Success { output },
        })
    }
}

#[cfg(test)]
#[path = "../../../../../../../tests/unit/tool/impl/builtin/glob/executor/backend_test.rs"]
mod tests;
