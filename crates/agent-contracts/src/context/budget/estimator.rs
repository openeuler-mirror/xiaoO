use agent_types::{ChatMessage, LlmRequest, Tool};

pub use agent_types::context::budget::RequestEstimate;

pub trait TokenEstimator: Send + Sync {
    /// Honors `ChatMessage::estimated_tokens` when present.
    fn estimate_message_tokens(&self, message: &ChatMessage) -> usize;
    fn estimate_messages_tokens(&self, messages: &[ChatMessage]) -> usize;
    fn estimate_text_tokens(&self, text: &str) -> usize;
    fn estimate_tool_spec_tokens(&self, tool: &Tool) -> usize;
    /// Measures the request as it will be sent: system + tool specs + history.
    fn estimate_request(&self, request: &LlmRequest) -> RequestEstimate;
}
