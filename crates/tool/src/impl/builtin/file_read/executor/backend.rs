use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::Mutex;

use agent_contracts::backend::capability::filesystem::{
    OperationFileSystem, ReadBytesRequest, TempPathKind, TempPathRequest, WriteBytesRequest,
    WriteMode,
};
use agent_contracts::backend::capability::path::ResolveBase;
use agent_contracts::backend::BackendPath;
use agent_contracts::runtime::runtime_view::RuntimeView;
use agent_contracts::tool::executor::ToolExecutor;
use agent_contracts::tool::spec::ToolSpecView;
use agent_types::tool::call_types::FinalToolCall;
use agent_types::tool::execution_types::{RawToolOutcome, ToolExecutionError, ToolExecutorOutput};

use super::super::validation::backend as validation;
use super::constants::{
    DEFAULT_MAX_SIZE_BYTES, DEFAULT_MAX_TOKENS, IMAGE_EXTENSIONS, NOTEBOOK_EXTENSION, PDF_EXTENSION,
};
use super::dedup::{system_time_to_timestamp, DedupStateStore, FileReadState};
use super::input::FileReadInput;
use super::output::{FileReadOutput, TextOutput};
use super::readers;
use super::spec::FileReadToolSpec;
use crate::r#impl::fs_timeout::{timed, DEFAULT_FS_TIMEOUT_MS};
use crate::r#impl::lsp_hooks::spawn_touch_file;
use crate::r#impl::ToolRuntimeServices;

pub struct FileReadExecutor {
    spec: Arc<FileReadToolSpec>,
    dedup_store: Arc<Mutex<DedupStateStore>>,
    services: ToolRuntimeServices,
}

impl FileReadExecutor {
    pub fn new(spec: Arc<FileReadToolSpec>, services: ToolRuntimeServices) -> Self {
        Self::new_with_state(spec, services, Arc::new(Mutex::new(DedupStateStore::new())))
    }

    pub(crate) fn new_with_state(
        spec: Arc<FileReadToolSpec>,
        services: ToolRuntimeServices,
        dedup_store: Arc<Mutex<DedupStateStore>>,
    ) -> Self {
        Self {
            spec,
            dedup_store,
            services,
        }
    }

    fn normalize_path(file_path: &str) -> String {
        file_path.trim().to_string()
    }

    fn get_extension(file_path: &str) -> Option<String> {
        Path::new(file_path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_lowercase())
    }

    fn is_pdf_extension(ext: &str) -> bool {
        ext.eq_ignore_ascii_case(PDF_EXTENSION)
    }

    fn is_image_extension(ext: &str) -> bool {
        IMAGE_EXTENSIONS
            .iter()
            .any(|&e| e.eq_ignore_ascii_case(ext))
    }

    fn is_notebook_extension(ext: &str) -> bool {
        ext.eq_ignore_ascii_case(NOTEBOOK_EXTENSION)
    }

    fn dedup_applies(ext: &str) -> bool {
        !Self::is_image_extension(ext) && !Self::is_pdf_extension(ext)
    }

    async fn get_dedup_store(&self) -> tokio::sync::MutexGuard<'_, DedupStateStore> {
        self.dedup_store.lock().await
    }

    fn process_notebook(
        file_path: &str,
        bytes: &[u8],
        max_size_bytes: u64,
        max_tokens: usize,
    ) -> Result<FileReadOutput, String> {
        let cells =
            readers::notebook::read_notebook_from_bytes(file_path, bytes, Some(max_size_bytes))
                .map_err(|e| e.to_string())?;

        let cells_json = serde_json::to_string(&cells.cells).map_err(|e| e.to_string())?;
        let cells_json_bytes = cells_json.len() as u64;

        if cells_json_bytes > max_size_bytes {
            return Err(format!(
                "Notebook content ({} bytes) exceeds maximum allowed size ({} bytes).",
                cells_json_bytes, max_size_bytes
            ));
        }

        let estimated_tokens = super::tokenizer::estimate_tokens(file_path, &cells_json);
        if estimated_tokens > max_tokens {
            return Err(format!(
                "Notebook content token count ({}) exceeds maximum ({})",
                estimated_tokens, max_tokens
            ));
        }

        Ok(FileReadOutput::Notebook(cells))
    }

    fn process_image(
        _file_path: &str,
        ext: &str,
        bytes: &[u8],
        max_tokens: usize,
    ) -> Result<FileReadOutput, String> {
        let image_output = readers::image::read_image_from_bytes(ext, bytes, Some(max_tokens))
            .map_err(|e| e.to_string())?;

        Ok(FileReadOutput::Image(image_output))
    }

    async fn process_pdf(
        &self,
        file_path: &str,
        _ext: &str,
        bytes: &[u8],
        input: &FileReadInput,
        backend: &dyn agent_contracts::backend::OperationBackend,
    ) -> Result<FileReadOutput, String> {
        if let Some(ref pages) = input.pages {
            let temp_path = timed(
                "file_read temp_path",
                DEFAULT_FS_TIMEOUT_MS,
                backend.files().temp_path(TempPathRequest {
                    kind: TempPathKind::Directory,
                    preferred_parent: None,
                    prefix: Some("pdf_pages".to_string()),
                    suffix: None,
                }),
            )
            .await
            .map_err(|e| format!("Failed to create temp directory: {}", e))?;

            let output_dir_str = temp_path.to_string();
            let (parts, files) =
                readers::pdf::plan_pdf_parts_from_bytes(file_path, bytes, pages, &output_dir_str)
                    .map_err(|e| e.to_string())?;

            for (output_path, content) in files {
                timed(
                    "file_read write_pdf_part",
                    DEFAULT_FS_TIMEOUT_MS,
                    backend.files().write_bytes(WriteBytesRequest {
                        path: BackendPath::from_raw(output_path),
                        content,
                        mode: WriteMode::Create,
                        extra: None,
                    }),
                )
                .await
                .map_err(|e| format!("Failed to write PDF part: {}", e))?;
            }

            return Ok(FileReadOutput::Parts(parts));
        }

        let pdf_output = readers::pdf::read_pdf_from_bytes(file_path, bytes);
        Ok(FileReadOutput::Pdf(pdf_output))
    }

    /// opencode-style text read: page through byte ranges, never materialising the
    /// file. A page is bounded to 2000 lines / 50 KiB; an oversized line becomes a
    /// 2000-character excerpt with the page pointing past it.
    async fn process_text_page(
        fs: &dyn OperationFileSystem,
        backend_path: &BackendPath,
        file_path: &str,
        input: &FileReadInput,
        max_tokens: usize,
        client: bool,
    ) -> Result<FileReadOutput, String> {
        let page =
            readers::page::read_text_page(fs, backend_path, file_path, input.offset, input.limit)
                .await
                .map_err(|e| format!("Failed to read file: {}", e))?;

        if page.binary {
            return Err(format!("Cannot read binary file: {}", file_path));
        }
        let text_output = page.output;

        if client {
            // The escaped JSON display budget also bounds the token count.
            return Ok(FileReadOutput::Text(text_output));
        }
        let estimated_tokens = super::tokenizer::estimate_tokens(file_path, &text_output.content);
        if estimated_tokens > max_tokens {
            return Ok(FileReadOutput::Text(window_text_output(
                text_output,
                max_tokens,
                estimated_tokens,
            )));
        }

        Ok(FileReadOutput::Text(text_output))
    }

    async fn check_dedup_unchanged(
        &self,
        file_path: &str,
        input: &FileReadInput,
        mtime: i64,
    ) -> Option<FileReadOutput> {
        let dedup_store = self.get_dedup_store().await;

        // Suppressed for both paged and full reads — without it, repeated
        // identical reads of an unchanged file re-slurp, re-tokenize, and
        // re-serialize the content every time.
        let is_partial_view = input.is_partial_view();

        let is_unchanged = dedup_store.is_file_unchanged(
            file_path,
            mtime,
            input.offset,
            input.limit,
            is_partial_view,
        );

        if is_unchanged {
            let note = if is_partial_view {
                "File is unchanged since your previous identical paged read \
                    this session; that page is already in your context above. \
                    Pass a different `offset`/`limit` to view other lines, or \
                    re-read after the file changes."
            } else {
                "File is unchanged since your previous full read this session; \
                    its content is already in your context above. \
                    Re-read after the file changes, or use grep to jump to a pattern."
            };
            return Some(FileReadOutput::FileUnchanged(
                super::output::FileUnchangedOutput {
                    file_path: input.file_path.clone(),
                    note: note.to_string(),
                },
            ));
        }
        None
    }
}

struct ReadDelivery {
    json: String,
    // Preview bounds are used for freshness tracking and never suppress a reread.
    preview: Option<(u64, u64)>,
}

fn serialize_read(
    output: FileReadOutput,
    client: bool,
    bytes: &[u8],
) -> Result<ReadDelivery, ToolExecutionError> {
    use super::super::super::{client_result_json, json_string_prefix, CLIENT_RESULT_LIMIT};

    let serialization_error = |error| ToolExecutionError::ExecutionFailed {
        message: format!("Failed to serialize file read output: {error}"),
    };
    if !client {
        return Ok(ReadDelivery {
            json: serde_json::to_string(&output).map_err(serialization_error)?,
            preview: None,
        });
    }
    if let Some(json) = client_result_json(&output).map_err(serialization_error)? {
        return Ok(ReadDelivery {
            json,
            preview: None,
        });
    }

    let mut text = match output {
        FileReadOutput::Text(text) => text,
        FileReadOutput::Notebook(notebook) => {
            readers::text::read_text_from_bytes(&notebook.file_path, bytes, None, None).map_err(
                |error| ToolExecutionError::ExecutionFailed {
                    message: error.to_string(),
                },
            )?
        }
        _ => {
            return Err(ToolExecutionError::ExecutionFailed {
                message: "client file read result exceeds the display limit".into(),
            })
        }
    };
    const MARKER: &str =
        "\n\n[file_read preview truncated. Narrow the line range or use grep to locate text.]";
    let mut body = std::mem::take(&mut text.content);
    text.content = MARKER.into();
    let overhead = serde_json::to_string(&FileReadOutput::Text(text.clone()))
        .map_err(serialization_error)?
        .len();
    let budget = CLIENT_RESULT_LIMIT
        .checked_sub(overhead)
        .filter(|&budget| budget > 0)
        .ok_or_else(|| ToolExecutionError::ExecutionFailed {
            message: "client file read metadata exceeds the display limit".into(),
        })?;
    body.truncate(json_string_prefix(&body, budget));
    text.num_lines = body.lines().count() as u64;
    let preview = Some((text.start_line, text.num_lines));
    body.push_str(MARKER);
    text.content = body;
    Ok(ReadDelivery {
        json: serde_json::to_string(&FileReadOutput::Text(text)).map_err(serialization_error)?,
        preview,
    })
}

fn window_text_output(
    output: TextOutput,
    max_tokens: usize,
    estimated_tokens: usize,
) -> TextOutput {
    // `read_text_page` already bounds a page to 2000 lines / 50 KiB; this only adds
    // the (much larger) token budget as a second ceiling.
    let lines: Vec<&str> = output.content.lines().collect();
    let total_shown = lines.len();
    let fraction = (max_tokens as f64 / estimated_tokens.max(1) as f64).min(1.0) * 0.9;
    let keep = ((total_shown as f64 * fraction) as usize).clamp(1, total_shown.max(1));
    let last_line = output.start_line + keep.saturating_sub(1) as u64;
    let next_offset = output.start_line + keep as u64;
    let head = lines[..keep.min(lines.len())].join("\n");
    let marker = format!(
        "\n\n…[file_read truncated to fit the {max_tokens}-token budget: showing lines {}–{} of {} total. \
         Re-read with offset={} (optionally a `limit`) to continue, or use grep to jump to a pattern.]…",
        output.start_line, last_line, output.total_lines, next_offset,
    );
    TextOutput {
        file_path: output.file_path,
        content: format!("{head}{marker}"),
        num_lines: keep as u64,
        start_line: output.start_line,
        total_lines: output.total_lines,
        next: Some(next_offset),
        oversized: None,
    }
}

impl Default for FileReadExecutor {
    fn default() -> Self {
        Self::new(
            Arc::new(FileReadToolSpec::new()),
            ToolRuntimeServices::default(),
        )
    }
}

#[async_trait]
impl ToolExecutor for FileReadExecutor {
    fn spec(&self) -> &dyn ToolSpecView {
        self.spec.as_ref()
    }

    async fn invoke(
        &self,
        call: &FinalToolCall,
        runtime: &dyn RuntimeView,
    ) -> Result<ToolExecutorOutput, ToolExecutionError> {
        let input: FileReadInput = serde_json::from_value(call.input.clone()).map_err(|e| {
            ToolExecutionError::ExecutionFailed {
                message: format!("Failed to parse input: {}", e),
            }
        })?;

        let backend = runtime.operation_backend();
        if backend.is_none() {
            return Ok(ToolExecutorOutput::Completed {
                raw_outcome: RawToolOutcome::Error {
                    message: "file_read requires operation backend access, but none is configured"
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

        let resolved = timed(
            "file_read resolve_path",
            DEFAULT_FS_TIMEOUT_MS,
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

        let resolved_str = resolved.to_string();

        let validation_result =
            validation::validate_input_with_base_from_bytes(&input, &resolved_str);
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

        let stat = timed(
            "file_read stat",
            DEFAULT_FS_TIMEOUT_MS,
            backend.files().stat(&resolved),
        )
        .await
        .map_err(|e| ToolExecutionError::ExecutionFailed {
            message: format!("Failed to stat file: {}", e),
        })?;

        if !stat.exists {
            return Ok(ToolExecutorOutput::Completed {
                raw_outcome: RawToolOutcome::Error {
                    message: format!("File does not exist: {}", resolved_str),
                },
            });
        }

        let ext = Self::get_extension(&resolved_str).unwrap_or_default();
        let client = backend.requires_text_files();
        if client && !Self::dedup_applies(&ext) {
            return Err(ToolExecutionError::ExecutionFailed {
                message: "the client backend supports text files only".into(),
            });
        }

        let mtime = system_time_to_timestamp(stat.modified_at);

        // Short-circuit: return the cached "FileUnchanged" notice before
        // paying for `read_bytes`.
        if Self::dedup_applies(&ext) {
            if let Some(output) = self
                .check_dedup_unchanged(&resolved_str, &input, mtime)
                .await
            {
                let json_output =
                    super::super::super::result_json(&output, backend.requires_text_files())
                        .map_err(|e| ToolExecutionError::ExecutionFailed {
                            message: format!("Failed to serialize output: {}", e),
                        })?;
                return Ok(ToolExecutorOutput::Completed {
                    raw_outcome: RawToolOutcome::Success {
                        output: json_output,
                    },
                });
            }
        }

        let is_special = Self::is_notebook_extension(&ext)
            || Self::is_image_extension(&ext)
            || Self::is_pdf_extension(&ext);

        // Text files are paged through byte ranges (opencode-style), so they are
        // never materialised; only notebook/image/PDF still need the whole buffer.
        let (result, bytes) = if is_special {
            let bytes = timed(
                "file_read read_bytes",
                DEFAULT_FS_TIMEOUT_MS,
                backend.files().read_bytes(ReadBytesRequest {
                    path: resolved.clone(),
                }),
            )
            .await
            .map_err(|e| ToolExecutionError::ExecutionFailed {
                message: format!("Failed to read file: {}", e),
            })?;

            let result = if Self::is_notebook_extension(&ext) {
                Self::process_notebook(
                    &resolved_str,
                    &bytes,
                    DEFAULT_MAX_SIZE_BYTES,
                    DEFAULT_MAX_TOKENS,
                )
            } else if Self::is_image_extension(&ext) {
                Self::process_image(&resolved_str, &ext, &bytes, DEFAULT_MAX_TOKENS)
            } else {
                self.process_pdf(&resolved_str, &ext, &bytes, &input, &*backend)
                    .await
            };
            (result, bytes)
        } else {
            let result = Self::process_text_page(
                backend.files(),
                &resolved,
                &resolved_str,
                &input,
                DEFAULT_MAX_TOKENS,
                client,
            )
            .await;
            (result, Vec::new())
        };

        match result {
            Ok(output) => {
                if let FileReadOutput::Text(_) = &output {
                    if let Some(ref lsp) = lsp {
                        spawn_touch_file(lsp, Path::new(&resolved_str));
                    }
                }
                // A default read (no `offset`/`limit`) still delivers a single
                // page of a long file. Recording that as a full read made the
                // dedup note claim the whole file was already in context.
                let paged = matches!(
                    &output,
                    FileReadOutput::Text(text) if text.next.is_some() || text.oversized.is_some()
                );
                let delivery = serialize_read(output, client, &bytes)?;
                if Self::dedup_applies(&ext) {
                    let mut store = self.get_dedup_store().await;
                    let mut state = FileReadState {
                        timestamp: mtime,
                        offset: input.offset,
                        limit: input.limit,
                        is_partial_view: input.is_partial_view() || paged,
                    };
                    if let Some((start_line, num_lines)) = delivery.preview {
                        state.offset = Some(start_line);
                        state.limit = Some(num_lines);
                        state.is_partial_view = true;
                        store.set_preview_state(resolved_str, state);
                    } else {
                        store.set_read_state(resolved_str, state);
                    }
                }
                Ok(ToolExecutorOutput::Completed {
                    raw_outcome: RawToolOutcome::Success {
                        output: delivery.json,
                    },
                })
            }
            Err(error_message) => Ok(ToolExecutorOutput::Completed {
                raw_outcome: RawToolOutcome::Error {
                    message: error_message,
                },
            }),
        }
    }
}

#[cfg(test)]
#[path = "../../../../../../../tests/unit/tool/impl/builtin/file_read/executor/backend_paging_test.rs"]
mod paging_tests;
