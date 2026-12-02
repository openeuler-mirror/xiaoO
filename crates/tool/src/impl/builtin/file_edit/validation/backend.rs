//! Input validation for FileEditTool.
//!
//! Validates FileEditInput before processing to ensure:
//! - No change check (old_string == new_string)
//! - File exists when editing
//! - File is not a notebook file
//! - File size is within limits
//! - File was not modified since read (mtime tracking)
//! - old_string exists in file
//! - Ambiguous match check (multiple matches but replace_all=false)

use std::path::Path;

use super::constants::MAX_EDIT_FILE_SIZE;
use super::input::FileEditInput;
use super::utils::find_actual_string;
use crate::r#impl::builtin::file_read::dedup::DedupStateStore;
use agent_contracts::backend::PathStat;

/// Error codes for validation failures.
///
/// These codes MUST match the TypeScript error codes exactly.
pub mod error_code {
    /// No change made (old_string == new_string)
    pub const NO_CHANGE: u32 = 1;
    /// File exists when trying to create with empty old_string
    pub const FILE_EXISTS: u32 = 3;
    /// File not found
    pub const FILE_NOT_FOUND: u32 = 4;
    /// Notebook file not supported
    pub const NOTEBOOK_FILE: u32 = 5;
    /// File modified since read
    pub const FILE_MODIFIED: u32 = 7;
    /// old_string not found in file
    pub const OLD_STRING_NOT_FOUND: u32 = 8;
    /// Ambiguous match (multiple matches but replace_all=false)
    pub const AMBIGUOUS_MATCH: u32 = 9;
    /// File too large
    pub const FILE_TOO_LARGE: u32 = 10;
}

/// Result of input validation.
#[derive(Debug, Clone)]
pub struct ValidationResult {
    pub result: bool,
    pub message: Option<String>,
    pub error_code: Option<u32>,
}

impl ValidationResult {
    pub fn ok() -> Self {
        Self {
            result: true,
            message: None,
            error_code: None,
        }
    }

    /// Create a failed validation result.
    pub fn error(message: impl Into<String>, error_code: u32) -> Self {
        Self {
            result: false,
            message: Some(message.into()),
            error_code: Some(error_code),
        }
    }
}

/// Notebook file extension.
const NOTEBOOK_EXTENSION: &str = "ipynb";

/// Checks if a file extension indicates a notebook file.
fn is_notebook_file(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case(NOTEBOOK_EXTENSION))
        .unwrap_or(false)
}

/// Counts occurrences of a string in content.
fn count_occurrences(content: &str, search_string: &str) -> usize {
    content.match_indices(search_string).count()
}

/// Validates that old_string doesn't match new_string.
fn validate_no_change(input: &FileEditInput) -> ValidationResult {
    if input.old_string == input.new_string {
        return ValidationResult::error(
            "No change: old_string and new_string are identical",
            error_code::NO_CHANGE,
        );
    }
    ValidationResult::ok()
}

/// Validates that the file is not a notebook file.
fn validate_not_notebook(expanded_path: &str) -> ValidationResult {
    if is_notebook_file(expanded_path) {
        return ValidationResult::error(
            format!(
                "Notebook files (.ipynb) cannot be edited: {}",
                expanded_path
            ),
            error_code::NOTEBOOK_FILE,
        );
    }
    ValidationResult::ok()
}

/// Validates FileEditInput using backend-provided stat and mtime.
///
/// This variant is used when path resolution and file stat have already been
/// performed by the backend, avoiding redundant host-local filesystem operations.
pub fn validate_input_backend(
    input: &FileEditInput,
    content: Option<&str>,
    dedup_store: &DedupStateStore,
    resolved_path: &str,
    stat: &PathStat,
    mtime: i64,
) -> ValidationResult {
    let result = validate_no_change(input);
    if !result.result {
        return result;
    }

    let result = validate_not_notebook(resolved_path);
    if !result.result {
        return result;
    }

    if !input.old_string.is_empty() {
        if !stat.exists {
            return ValidationResult::error(
                format!("File not found: {}", resolved_path),
                error_code::FILE_NOT_FOUND,
            );
        }

        if let Some(size) = stat.size_bytes {
            if size > MAX_EDIT_FILE_SIZE {
                return ValidationResult::error(
                    format!(
                        "File too large: {} bytes (max: {} bytes)",
                        size, MAX_EDIT_FILE_SIZE
                    ),
                    error_code::FILE_TOO_LARGE,
                );
            }
        }
    } else if stat.exists {
        // Empty `old_string` means "write the whole file". A legacy non-UTF-8
        // file cannot be decoded to `&str`, so judge emptiness from the
        // backend-reported size instead of defaulting to "empty", which would
        // let the write clobber an existing non-empty file.
        let file_empty = match stat.size_bytes {
            Some(size) => size == 0,
            None => content.map(str::is_empty).unwrap_or(true),
        };

        if !file_empty {
            return ValidationResult::error(
                format!(
                    "Cannot create file with content when file exists and is not empty: {}",
                    resolved_path
                ),
                error_code::FILE_EXISTS,
            );
        }
    }

    if !input.old_string.is_empty() {
        if let Some(state) = dedup_store.get_read_state(resolved_path) {
            if state.timestamp != mtime {
                return ValidationResult::error(
                    format!(
                        "File modified since read: {} (mtime changed from {} to {})",
                        resolved_path, state.timestamp, mtime
                    ),
                    error_code::FILE_MODIFIED,
                );
            }
        }
    }

    if let Some(c) = content {
        if !input.old_string.is_empty() {
            let result = validate_old_string_exists(c, input);
            if !result.result {
                return result;
            }

            let result = validate_ambiguous_match(c, input);
            if !result.result {
                return result;
            }
        }
    }

    ValidationResult::ok()
}

/// Validates that old_string exists in the file content.
///
/// Uses find_actual_string to handle quote normalization.
fn validate_old_string_exists(content: &str, input: &FileEditInput) -> ValidationResult {
    let actual_string = find_actual_string(content, &input.old_string);
    if actual_string.is_none() {
        return ValidationResult::error(
            format!("old_string not found in file: {}", input.old_string),
            error_code::OLD_STRING_NOT_FOUND,
        );
    }
    ValidationResult::ok()
}

/// Validates that there's no ambiguous match.
///
/// If replace_all is false and there are multiple occurrences,
/// this is considered ambiguous.
fn validate_ambiguous_match(content: &str, input: &FileEditInput) -> ValidationResult {
    if input.replace_all {
        return ValidationResult::ok();
    }

    let actual_string = match find_actual_string(content, &input.old_string) {
        Some(s) => s,
        None => return ValidationResult::ok(), // old_string not found - other check will catch it
    };

    let occurrences = count_occurrences(content, &actual_string);
    if occurrences > 1 {
        return ValidationResult::error(
            format!(
                "Ambiguous match: old_string appears {} times but replace_all is false",
                occurrences
            ),
            error_code::AMBIGUOUS_MATCH,
        );
    }
    ValidationResult::ok()
}
