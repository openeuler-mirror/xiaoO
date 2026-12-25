use agent_types::{
    ChatMessage, ContentBlock, LlmRequest, MessageRole, ResponseFormat, Tool, ToolChoice,
};

use super::estimator::{RequestEstimate, TokenEstimator};

/// Bumped when the constants below change.
pub const ESTIMATOR_VERSION: u32 = 2;

const ASCII_CHARS_PER_TOKEN: usize = 4;
const NON_ASCII_CHARS_PER_TOKEN: usize = 2;
const MESSAGE_OVERHEAD_TOKENS: usize = 4;
const TOOL_USE_OVERHEAD_TOKENS: usize = 8;
const TOOL_RESULT_OVERHEAD_TOKENS: usize = 8;
const IMAGE_BLOCK_OVERHEAD_TOKENS: usize = 256;
const DOCUMENT_BLOCK_OVERHEAD_TOKENS: usize = 256;
const TOOL_SPEC_OVERHEAD_TOKENS: usize = 16;

/// The workspace's single token estimator: every context decision goes through it.
#[derive(Clone, Copy, Debug, Default)]
pub struct UnifiedTokenEstimator;

impl UnifiedTokenEstimator {
    pub fn new() -> Self {
        Self
    }

    /// Sole writer of `estimated_tokens`; a rewriter must clear the field first.
    pub fn update_message_cache(&self, message: &mut ChatMessage) {
        if message.estimated_tokens.is_none() {
            message.estimated_tokens = Some(self.estimate_message_uncached(message));
        }
    }

    pub fn estimate_system_tokens(&self, messages: &[ChatMessage]) -> usize {
        messages
            .iter()
            .filter(|message| message.role == MessageRole::System)
            .map(|message| self.estimate_message_tokens(message))
            .sum()
    }

    fn estimate_message_uncached(&self, message: &ChatMessage) -> usize {
        // OpenAI-compatible conversion sends reasoning only on assistant
        // messages containing tool calls (see llm-client's wire conversion).
        let reasoning_tokens = if message.role == MessageRole::Assistant
            && message
                .blocks
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolUse { .. }))
        {
            message
                .reasoning_content
                .as_deref()
                .map(|text| self.estimate_text_tokens(text))
                .unwrap_or(0)
        } else {
            0
        };

        MESSAGE_OVERHEAD_TOKENS
            + reasoning_tokens
            + message
                .blocks
                .iter()
                .map(|block| self.estimate_block_tokens(block))
                .sum::<usize>()
    }

    fn estimate_block_tokens(&self, block: &ContentBlock) -> usize {
        match block {
            ContentBlock::Text { text } => self.estimate_text_tokens(text),
            ContentBlock::ToolUse {
                call_id,
                tool_name,
                input,
            } => {
                TOOL_USE_OVERHEAD_TOKENS
                    + self.estimate_text_tokens(call_id)
                    + self.estimate_text_tokens(tool_name)
                    + self.estimate_text_tokens(&input.to_string())
            }
            ContentBlock::ToolResult {
                call_id,
                tool_name,
                output,
                ..
            } => {
                TOOL_RESULT_OVERHEAD_TOKENS
                    + self.estimate_text_tokens(call_id)
                    + self.estimate_text_tokens(tool_name)
                    + self.estimate_text_tokens(output)
            }
            ContentBlock::Image { description } => {
                IMAGE_BLOCK_OVERHEAD_TOKENS + self.estimate_text_tokens(description)
            }
            ContentBlock::Document { description } => {
                DOCUMENT_BLOCK_OVERHEAD_TOKENS + self.estimate_text_tokens(description)
            }
        }
    }
}

impl TokenEstimator for UnifiedTokenEstimator {
    fn estimate_message_tokens(&self, message: &ChatMessage) -> usize {
        message
            .estimated_tokens
            .unwrap_or_else(|| self.estimate_message_uncached(message))
    }

    fn estimate_messages_tokens(&self, messages: &[ChatMessage]) -> usize {
        messages
            .iter()
            .map(|message| self.estimate_message_tokens(message))
            .sum()
    }

    fn estimate_text_tokens(&self, text: &str) -> usize {
        let (ascii, non_ascii) = text
            .chars()
            .fold((0usize, 0usize), |(ascii, non_ascii), c| {
                if c.is_ascii() {
                    (ascii + 1, non_ascii)
                } else {
                    (ascii, non_ascii + 1)
                }
            });
        ascii.div_ceil(ASCII_CHARS_PER_TOKEN) + non_ascii.div_ceil(NON_ASCII_CHARS_PER_TOKEN)
    }

    fn estimate_tool_spec_tokens(&self, tool: &Tool) -> usize {
        TOOL_SPEC_OVERHEAD_TOKENS
            + self.estimate_text_tokens(&tool.name)
            + self.estimate_text_tokens(&tool.description)
            + self.estimate_text_tokens(&tool.parameters.to_string())
    }

    fn estimate_request(&self, request: &LlmRequest) -> RequestEstimate {
        let system_tokens = self.estimate_system_tokens(&request.messages);
        let history_tokens = request
            .messages
            .iter()
            .filter(|message| message.role != MessageRole::System)
            .map(|message| self.estimate_message_tokens(message))
            .sum();

        let mut tools_tokens = request
            .tools
            .iter()
            .map(|tool| self.estimate_tool_spec_tokens(tool))
            .sum::<usize>();
        if let ToolChoice::Specific(name) = &request.tool_choice {
            tools_tokens = tools_tokens.saturating_add(self.estimate_text_tokens(name));
        }
        if let ResponseFormat::JsonSchema { schema, .. } = &request.response_format {
            tools_tokens =
                tools_tokens.saturating_add(self.estimate_text_tokens(&schema.to_string()));
        }

        RequestEstimate {
            system_tokens,
            tools_tokens,
            history_tokens,
        }
    }
}

#[cfg(test)]
#[path = "../../../../../tests/unit/agent-contracts/unified_estimator_test.rs"]
mod tests;
