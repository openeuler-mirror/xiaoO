use std::collections::HashMap;

use agent_types::llm::{ChatMessage, ContentBlock, MessageRole};
pub use llm_client::ResponsesContinuation;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tool::CheckpointTodoItem;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PortableRole {
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum PortableBlock {
    Text {
        text: String,
    },
    ToolUse {
        call_id: String,
        tool_name: String,
        input: Value,
    },
    ToolResult {
        call_id: String,
        tool_name: String,
        output: String,
        is_error: bool,
    },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortableMessage {
    pub role: PortableRole,
    pub blocks: Vec<PortableBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortableTodo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub content: String,
    pub status: PortableTodoStatus,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PortableTodoStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Default)]
pub struct PortableContext {
    pub messages: Vec<PortableMessage>,
    pub plan: Vec<PortableTodo>,
    pub responses: Option<ResponsesContinuation>,
}

impl PortableContext {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.messages.len() <= 2048 && self.plan.len() <= 256,
            "too many state entries"
        );
        let mut pending = HashMap::new();
        for message in &self.messages {
            anyhow::ensure!(
                message.role == PortableRole::Tool || pending.is_empty(),
                "missing tool result"
            );
            anyhow::ensure!(
                !message.blocks.is_empty() || message.reasoning_content.is_some(),
                "empty message"
            );
            anyhow::ensure!(
                message.role == PortableRole::Assistant || message.reasoning_content.is_none(),
                "invalid reasoning role"
            );
            // The controlled provider can send one text and one result per
            // wire message. Its tool-call array can carry multiple calls.
            anyhow::ensure!(
                message.role != PortableRole::Tool || message.blocks.len() == 1,
                "multiple tool results in one message"
            );
            let mut has_text = false;
            for block in &message.blocks {
                match (message.role, block) {
                    (PortableRole::User | PortableRole::Assistant, PortableBlock::Text { .. }) => {
                        anyhow::ensure!(!has_text, "multiple text blocks in one message");
                        has_text = true;
                    }
                    (
                        PortableRole::Assistant,
                        PortableBlock::ToolUse {
                            call_id, tool_name, ..
                        },
                    ) => {
                        anyhow::ensure!(
                            valid_tool_identity(call_id, tool_name),
                            "invalid tool identity"
                        );
                        anyhow::ensure!(
                            pending.insert(call_id, tool_name).is_none(),
                            "duplicate tool call"
                        );
                    }
                    (
                        PortableRole::Tool,
                        PortableBlock::ToolResult {
                            call_id, tool_name, ..
                        },
                    ) => {
                        anyhow::ensure!(
                            pending.remove(call_id) == Some(tool_name),
                            "unpaired tool result"
                        );
                    }
                    _ => anyhow::bail!("invalid role and content combination"),
                }
            }
        }
        anyhow::ensure!(pending.is_empty(), "missing tool result");
        anyhow::ensure!(
            self.plan.iter().all(|todo| !todo.content.trim().is_empty()),
            "empty plan entry"
        );
        if let Some(responses) = &self.responses {
            let messages: Vec<_> = self
                .messages
                .iter()
                .cloned()
                .map(ChatMessage::from)
                .collect();
            responses.validate(&messages)?;
        }
        Ok(())
    }
}

fn valid_tool_identity(id: &str, name: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && !name.is_empty() && name.len() <= 128
}

impl TryFrom<ChatMessage> for PortableMessage {
    type Error = anyhow::Error;

    fn try_from(message: ChatMessage) -> anyhow::Result<Self> {
        let role = match message.role {
            MessageRole::User => PortableRole::User,
            MessageRole::Assistant => PortableRole::Assistant,
            MessageRole::Tool => PortableRole::Tool,
            MessageRole::System => anyhow::bail!("unsupported message role"),
        };
        let blocks = message
            .blocks
            .into_iter()
            .map(|block| {
                Ok(match block {
                    ContentBlock::Text { text } => PortableBlock::Text { text },
                    ContentBlock::ToolUse {
                        call_id,
                        tool_name,
                        input,
                    } => PortableBlock::ToolUse {
                        call_id,
                        tool_name,
                        input,
                    },
                    ContentBlock::ToolResult {
                        call_id,
                        tool_name,
                        output,
                        is_error,
                    } => PortableBlock::ToolResult {
                        call_id,
                        tool_name,
                        output,
                        is_error,
                    },
                    ContentBlock::Image { .. } | ContentBlock::Document { .. } => {
                        anyhow::bail!("unsupported message content")
                    }
                })
            })
            .collect::<anyhow::Result<_>>()?;
        Ok(Self {
            role,
            blocks,
            reasoning_content: message.reasoning_content,
        })
    }
}

impl From<PortableMessage> for ChatMessage {
    fn from(message: PortableMessage) -> Self {
        Self {
            role: match message.role {
                PortableRole::User => MessageRole::User,
                PortableRole::Assistant => MessageRole::Assistant,
                PortableRole::Tool => MessageRole::Tool,
            },
            blocks: message
                .blocks
                .into_iter()
                .map(|block| match block {
                    PortableBlock::Text { text } => ContentBlock::Text { text },
                    PortableBlock::ToolUse {
                        call_id,
                        tool_name,
                        input,
                    } => ContentBlock::ToolUse {
                        call_id,
                        tool_name,
                        input,
                    },
                    PortableBlock::ToolResult {
                        call_id,
                        tool_name,
                        output,
                        is_error,
                    } => ContentBlock::ToolResult {
                        call_id,
                        tool_name,
                        output,
                        is_error,
                    },
                })
                .collect(),
            reasoning_content: message.reasoning_content,
            message_id: None,
            timestamp_ms: 0,
            api_usage_tokens: None,
            estimated_tokens: None,
        }
    }
}

// The tool's status enum has no public re-export. Translate just the plan
// entries through their shared scalar vocabulary, independently of the store.
pub(crate) fn encode_plan(items: Vec<CheckpointTodoItem>) -> anyhow::Result<Vec<PortableTodo>> {
    items
        .into_iter()
        .map(|item| {
            Ok(PortableTodo {
                id: item.id,
                content: item.content,
                status: serde_json::from_value(serde_json::to_value(item.status)?)?,
            })
        })
        .collect()
}

pub(crate) fn decode_plan(items: Vec<PortableTodo>) -> anyhow::Result<Vec<CheckpointTodoItem>> {
    items
        .into_iter()
        .map(|item| {
            Ok(CheckpointTodoItem {
                id: item.id,
                content: item.content,
                status: serde_json::from_value(serde_json::to_value(item.status)?)?,
            })
        })
        .collect()
}
