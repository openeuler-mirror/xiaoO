use agent_contracts::tool::ToolSpecView;
use agent_types::common::ids::{ToolId, ToolName};
use agent_types::tool::spec_types::{EffectProfile, InputSchemaRef, OutputContract};

use super::super::ExecutionTimeout;
use super::constants::{default_timeout_ms, max_timeout_ms};

#[derive(Debug, Clone)]
pub struct GrepToolSpec {
    id: ToolId,
    name: ToolName,
    description: String,
    input_schema: InputSchemaRef,
    output_contract: OutputContract,
    effect_profile: EffectProfile,
}

impl GrepToolSpec {
    pub fn new() -> Self {
        Self::with_timeout(ExecutionTimeout::default())
    }

    pub(in crate::r#impl::builtin) fn with_timeout(timeout: ExecutionTimeout) -> Self {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "The regular expression pattern to search for in file contents"
                },
                "path": {
                    "type": "string",
                    "description": "File or directory to search in (rg PATH). Defaults to current working directory."
                },
                "glob": {
                    "type": "string",
                    "description": "Glob pattern to filter files (e.g. \"*.js\", \"*.{ts,tsx}\") - maps to rg --glob"
                },
                "output_mode": {
                    "type": "string",
                    "enum": ["content", "files_with_matches", "count"],
                    "description": "Output mode: \"content\" shows matching lines, \"files_with_matches\" shows file paths, \"count\" shows match counts. Defaults to \"files_with_matches\"."
                },
                "-B": {
                    "type": "number",
                    "description": "Number of lines to show before each match (rg -B). Requires output_mode: \"content\"."
                },
                "-A": {
                    "type": "number",
                    "description": "Number of lines to show after each match (rg -A). Requires output_mode: \"content\"."
                },
                "-C": {
                    "type": "number",
                    "description": "Alias for context."
                },
                "context": {
                    "type": "number",
                    "description": "Number of lines to show before and after each match (rg -C). Requires output_mode: \"content\"."
                },
                "-n": {
                    "type": "boolean",
                    "description": "Show line numbers in output (rg -n). Requires output_mode: \"content\". Defaults to true."
                },
                "-i": {
                    "type": "boolean",
                    "description": "Case insensitive search (rg -i)"
                },
                "type": {
                    "type": "string",
                    "description": "File type to search (rg --type). Common types: js, py, rust, go, java, etc."
                },
                "head_limit": {
                    "type": "number",
                    "description": "Limit output to first N lines/entries. Defaults to 250 when unspecified. Hard-capped at 2000: values above 2000, and 0 (unlimited), are silently capped at 2000 with a `truncated` flag in the output metadata when the cap is hit. Prefer narrowing `path`/`glob` to reduce the match count rather than raising this; use `offset` to page through large result sets. Note: in content/count mode `head_limit` and `offset` share the same 2000-entry hard window — paging beyond 2000 entries total returns a truncated (possibly empty) result rather than a deeper scan, so narrow `path`/`glob` for very large match sets."
                },
                "offset": {
                    "type": "number",
                    "description": "Skip first N lines/entries before applying head_limit. Defaults to 0. Counts toward the same 2000-entry hard window as `head_limit` in content/count mode: an offset at or beyond the window returns an empty result, flagged `truncated` when matches were cut off at the cap."
                },
                "multiline": {
                    "type": "boolean",
                    "description": "Enable multiline mode where . matches newlines (rg -U --multiline-dotall). Default: false."
                },
                "timeout": {
                    "type": "number",
                    "description": format!("{} When the deadline elapses the underlying rg/grep process is killed and the call returns an error.", timeout.description(default_timeout_ms, max_timeout_ms))
                }
            },
            "required": ["pattern"]
        });

        Self {
            id: ToolId("builtin_grep".to_string()),
            name: ToolName("grep".to_string()),
            description: "Search file contents using ripgrep (rg). Prefer narrowing the search via `path`/`glob` over raising `head_limit` — output is hard-capped at 2000 entries to bound disk and memory, and large match sets are usually a signal to refine the pattern.".to_string(),
            input_schema: InputSchemaRef { schema },
            output_contract: OutputContract {
                description: "Output from GrepTool. Fields: `mode`, `num_files`/`num_lines`/`num_matches` (aggregate counts of the SHOWN subset only — not totals when `partial: true`), `filenames`/`content` (the shown subset), `applied_limit` (the cap value, present iff the result was truncated; normally the requested `head_limit`, but the 2000-entry shared window when `head_limit + offset` exceeded it — paging is exhausted once `applied_offset` reaches that value, so narrow `path`/`glob` instead of paging further), `applied_offset` (skip count, present iff > 0), `partial` (true iff the result was capped at `applied_limit`; in that case, aggregate fields reflect only the shown subset and the caller should NOT treat them as totals — use `offset` to page within the shared 2000-entry window (content/count mode; offsets beyond it return nothing) or narrow `path`/`glob` to reduce matches).".to_string(),
            },
            effect_profile: EffectProfile {
                reads_filesystem: true,
                writes_filesystem: false,
                network_access: false,
                side_effects: false,
            },
        }
    }
}

impl Default for GrepToolSpec {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolSpecView for GrepToolSpec {
    fn id(&self) -> &ToolId {
        &self.id
    }

    fn name(&self) -> &ToolName {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> &InputSchemaRef {
        &self.input_schema
    }

    fn output_contract(&self) -> &OutputContract {
        &self.output_contract
    }

    fn effect_profile(&self) -> &EffectProfile {
        &self.effect_profile
    }
}
