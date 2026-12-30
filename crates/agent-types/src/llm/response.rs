use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolUseBlock {
    pub call_id: String,
    pub tool_name: String,
    pub input: serde_json::Value,
    /// Arguments arrived non-empty but unparseable (stream cut mid-tool-call):
    /// `input` degraded to `null`, so the call must be rejected, not executed.
    #[serde(default, skip_serializing_if = "is_false")]
    pub arguments_unparsed: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Usage {
    pub prompt_tokens: usize,
    pub completion_tokens: usize,
    pub total_tokens: usize,
    #[serde(default)]
    pub cached_tokens: usize,
    /// Prompt tokens written to the provider cache (zero when unreported).
    #[serde(default)]
    pub cache_write_tokens: usize,
    /// Reasoning/thinking tokens; a subset of `completion_tokens`
    /// (zero when the provider does not report a breakdown).
    #[serde(default)]
    pub reasoning_tokens: usize,
    /// The provider explicitly reported the token counts, even if all are zero.
    #[serde(skip)]
    pub explicitly_reported: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    ToolUse,
    ContentFilter,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AssistantMessage {
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    pub tool_calls: Vec<ToolUseBlock>,
    pub usage: Usage,
    pub stop_reason: StopReason,
}

#[derive(Clone, Debug)]
pub struct LlmResponse {
    pub message: AssistantMessage,
    pub kv_cache_chunk_hashes: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct StreamChunk {
    /// Discard output from the previous failed attempt.
    pub reset: bool,
    pub delta_text: Option<String>,
    pub delta_reasoning: Option<String>,
    pub delta_tool_call: Option<ToolUseBlock>,
}
