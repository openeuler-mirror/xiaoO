use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    ToolUse {
        call_id: String,
        tool_name: String,
        input: serde_json::Value,
    },
    ToolResult {
        call_id: String,
        tool_name: String,
        output: String,
        is_error: bool,
    },
    Image {
        description: String,
    },
    Document {
        description: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ChatMessage {
    pub role: MessageRole,
    pub blocks: Vec<ContentBlock>,
    pub message_id: Option<String>,
    pub timestamp_ms: u64,
    pub api_usage_tokens: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_tokens: Option<usize>,
}

impl ChatMessage {
    /// Whether this message renders at least one transcript entry: the single
    /// rule the TUI rebuild and the cutoff markers decide with.
    pub fn projects_to_transcript_entry(&self) -> bool {
        let has_text = self
            .blocks
            .iter()
            .any(|block| matches!(block, ContentBlock::Text { text } if !text.trim().is_empty()));
        match self.role {
            MessageRole::System => false,
            MessageRole::User => has_text,
            MessageRole::Assistant => {
                has_text
                    || self
                        .reasoning_content
                        .as_deref()
                        .is_some_and(|reasoning| !reasoning.trim().is_empty())
            }
            MessageRole::Tool => self
                .blocks
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolResult { .. })),
        }
    }

    /// `timestamp_ms` of the newest renderable message: the anchor a cutoff
    /// marker and the notice rebuilt from it share.
    pub fn newest_transcript_anchor(messages: &[ChatMessage]) -> Option<u64> {
        messages
            .iter()
            .rev()
            .find(|message| message.projects_to_transcript_entry())
            .map(|message| message.timestamp_ms)
    }
}
