use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use similar::{ChangeTag, TextDiff};

use agent_contracts::backend::capability::filesystem::{ReadBytesRequest, WriteBytesRequest};
use agent_contracts::backend::capability::path::ResolveBase;
use agent_contracts::backend::BackendPath;
use agent_contracts::runtime::runtime_view::RuntimeView;
use agent_contracts::tool::executor::ToolExecutor;
use agent_contracts::tool::spec::ToolSpecView;
use agent_types::tool::call_types::FinalToolCall;
use agent_types::tool::execution_types::{RawToolOutcome, ToolExecutionError, ToolExecutorOutput};

use super::super::validation::backend as validation;
use super::input::FileWriteInput;
use super::output::{CreateOutput, FileWriteOutput, Hunk, StructuredPatch, UpdateOutput};
use super::spec::FileWriteToolSpec;
use crate::r#impl::builtin::file_read::dedup::{system_time_to_timestamp, DedupStateStore};
use crate::r#impl::builtin::preferred_overwrite_mode;
use crate::r#impl::fs_timeout::timed_on_backend;
use crate::r#impl::lsp_hooks::{fetch_diagnostics, spawn_touch_file};
use crate::r#impl::ToolRuntimeServices;

const LSP_DIAG_TIMEOUT_SECS: u64 = 15;

pub struct FileWriteExecutor {
    spec: Arc<FileWriteToolSpec>,
    services: ToolRuntimeServices,
    dedup_store: Arc<tokio::sync::Mutex<DedupStateStore>>,
}

impl FileWriteExecutor {
    pub(crate) fn new(
        spec: Arc<FileWriteToolSpec>,
        services: ToolRuntimeServices,
        dedup_store: Arc<tokio::sync::Mutex<DedupStateStore>>,
    ) -> Self {
        Self {
            spec,
            services,
            dedup_store,
        }
    }

    /// Refresh the recorded read state after this tool rewrote the file.
    ///
    /// The dedup store keeps the mtime seen at the last `file_read`; writing
    /// changes it, so a following `file_edit` would be rejected as
    /// `FILE_MODIFIED` although this tool was the only writer. Advancing an
    /// existing record keeps the guard for genuine external edits without
    /// upgrading a partial/no read into a complete one.
    async fn refresh_read_state_after_write(
        &self,
        backend: &Arc<dyn agent_contracts::backend::OperationBackend>,
        resolved: &BackendPath,
    ) {
        let restat = timed_on_backend(
            backend.as_ref(),
            "file_write restat",
            backend.files().stat(resolved),
        )
        .await;
        let mut store = self.dedup_store.lock().await;
        match restat {
            Ok(stat) => {
                store.refresh_read_timestamp(
                    &resolved.to_string(),
                    system_time_to_timestamp(stat.modified_at),
                );
            }
            // Could not re-stat the file we just wrote: keep the previous
            // entry (same behaviour as before this change).
            Err(_) => {}
        }
    }

    fn normalize_path(file_path: &str) -> String {
        file_path.trim().to_string()
    }

    fn generate_structured_patch(old_content: &str, new_content: &str) -> StructuredPatch {
        let diff = TextDiff::from_lines(old_content, new_content);

        let mut hunks = Vec::new();
        let mut changed_lines = Vec::new();
        let mut has_changes = false;

        for change in diff.iter_all_changes() {
            match change.tag() {
                ChangeTag::Delete | ChangeTag::Insert => {
                    has_changes = true;
                    let sign = if change.tag() == ChangeTag::Delete {
                        "-"
                    } else {
                        "+"
                    };
                    changed_lines.push(format!("{}{}", sign, change));
                }
                ChangeTag::Equal => {}
            }
        }

        if !has_changes {
            return StructuredPatch { hunks: None };
        }

        let old_lines_count = changed_lines.iter().filter(|l| l.starts_with('-')).count() as u32;
        let new_lines_count = changed_lines.iter().filter(|l| l.starts_with('+')).count() as u32;

        hunks.push(Hunk {
            old_start: 1,
            old_lines: old_lines_count,
            new_start: 1,
            new_lines: new_lines_count,
            lines: changed_lines,
        });

        StructuredPatch { hunks: Some(hunks) }
    }

    fn parent_backend_path(path: &BackendPath) -> Option<BackendPath> {
        Path::new(path.native())
            .parent()
            .and_then(|parent| parent.to_str())
            .map(|parent| BackendPath::from_raw(parent.to_string()))
    }
}

#[async_trait]
impl ToolExecutor for FileWriteExecutor {
    fn spec(&self) -> &dyn ToolSpecView {
        self.spec.as_ref()
    }

    async fn invoke(
        &self,
        call: &FinalToolCall,
        runtime: &dyn RuntimeView,
    ) -> Result<ToolExecutorOutput, ToolExecutionError> {
        let input: FileWriteInput = serde_json::from_value(call.input.clone()).map_err(|e| {
            ToolExecutionError::ExecutionFailed {
                message: format!("Failed to parse input: {}", e),
            }
        })?;

        let backend = runtime.operation_backend();
        if backend.is_none() {
            return Ok(ToolExecutorOutput::Completed {
                raw_outcome: RawToolOutcome::Error {
                    message: "file_write requires operation backend access, but none is configured"
                        .to_string(),
                },
            });
        }
        let backend = backend.unwrap();
        let lsp = self
            .services
            .lsp_registry
            .as_ref()
            .and_then(|reg| reg.get_or_create(Arc::clone(&backend)));

        let file_path = Self::normalize_path(&input.file_path);

        let validation_result = validation::validate_input_with_base_from_bytes(&input);
        if !validation_result.result {
            let error_message = validation_result
                .message
                .unwrap_or_else(|| "Validation failed".to_string());
            let error_code = validation_result.error_code.unwrap_or(0);

            return Ok(ToolExecutorOutput::Completed {
                raw_outcome: RawToolOutcome::Error {
                    message: format!("[error_code={}] {}", error_code, error_message),
                },
            });
        }

        let resolved = timed_on_backend(
            backend.as_ref(),
            "file_write resolve_path",
            backend.paths().resolve_path(
                agent_contracts::backend::capability::path::ResolvePathRequest {
                    raw_path: file_path.clone(),
                    base: ResolveBase::WorkspaceRoot,
                },
            ),
        )
        .await
        .map_err(|e| ToolExecutionError::ExecutionFailed {
            message: format!("Failed to resolve path: {}", e),
        })?;

        let stat = timed_on_backend(
            backend.as_ref(),
            "file_write stat",
            backend.files().stat(&resolved),
        )
        .await
        .map_err(|e| ToolExecutionError::ExecutionFailed {
            message: format!("Failed to stat file: {}", e),
        })?;

        let original_content = if stat.exists {
            let bytes = timed_on_backend(
                backend.as_ref(),
                "file_write read_bytes",
                backend.files().read_bytes(ReadBytesRequest {
                    path: resolved.clone(),
                }),
            )
            .await
            .map_err(|e| ToolExecutionError::ExecutionFailed {
                message: format!("Failed to read existing file: {}", e),
            })?;
            Some(String::from_utf8_lossy(&bytes).into_owned())
        } else {
            None
        };

        let structured_patch = match &original_content {
            Some(old) => Self::generate_structured_patch(old, &input.content),
            None => StructuredPatch { hunks: None },
        };

        let capabilities = backend.capabilities();
        let write_mode = preferred_overwrite_mode(capabilities.supports_atomic_write);

        if original_content.is_none() {
            if let Some(parent) = Self::parent_backend_path(&resolved) {
                timed_on_backend(
                    backend.as_ref(),
                    "file_write create_dir_all",
                    backend
                        .files()
                        .create_dir_all_with_extra(&parent, call.extra.as_ref()),
                )
                .await
                .map_err(|e| ToolExecutionError::ExecutionFailed {
                    message: format!("Failed to create parent directory: {}", e),
                })?;
            }
        }

        timed_on_backend(
            backend.as_ref(),
            "file_write write_bytes",
            backend.files().write_bytes(WriteBytesRequest {
                path: resolved.clone(),
                content: input.content.as_bytes().to_vec(),
                mode: write_mode,
                extra: call.extra.clone(),
            }),
        )
        .await
        .map_err(|e| ToolExecutionError::ExecutionFailed {
            message: format!("Failed to write file: {}", e),
        })?;

        self.refresh_read_state_after_write(&backend, &resolved)
            .await;

        let resolved_path = Path::new(resolved.native());
        if let Some(ref lsp) = lsp {
            spawn_touch_file(lsp, resolved_path);
        }

        let lsp_diagnostics = if let Some(ref lsp) = lsp {
            fetch_diagnostics(lsp, resolved_path, LSP_DIAG_TIMEOUT_SECS).await
        } else {
            None
        };

        let new_lines = input.content.lines().count() as u32;
        let output: FileWriteOutput = match original_content {
            Some(_old_content) => FileWriteOutput::Update(UpdateOutput {
                file_path: input.file_path.clone(),
                new_lines,
                structured_patch,
                lsp_diagnostics: lsp_diagnostics.clone(),
            }),
            None => FileWriteOutput::Create(CreateOutput {
                file_path: input.file_path.clone(),
                new_lines,
                structured_patch,
                lsp_diagnostics,
            }),
        };

        let json_output = super::super::super::result_json(&output, backend.requires_text_files())
            .map_err(|e| ToolExecutionError::ExecutionFailed {
                message: format!("Failed to serialize output: {}", e),
            })?;

        Ok(ToolExecutorOutput::Completed {
            raw_outcome: RawToolOutcome::Success {
                output: json_output,
            },
        })
    }
}

#[cfg(test)]
#[path = "../../../../../../../tests/unit/tool/impl/builtin/file_write/executor/backend_test.rs"]
mod tests;
