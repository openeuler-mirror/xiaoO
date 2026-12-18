use agent_types::{LlmError, LlmRequest, LlmResponse, StreamChunk};
use async_trait::async_trait;

#[derive(Clone, Debug)]
pub struct ProviderCapabilities {
    pub supports_streaming: bool,
    pub supports_tool_calls: bool,
    pub supports_json_mode: bool,
    pub max_context_window: usize,
    pub model_name: String,
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    async fn complete(&self, request: &LlmRequest) -> Result<LlmResponse, LlmError>;

    /// Implementations own response-head, first-body and idle read deadlines
    /// at the transport boundary. Parsed chunk callbacks are not a liveness
    /// signal: a healthy peer can send heartbeats or partial frames without
    /// producing a chunk. Wrappers must not infer a total duration cap from
    /// missing callbacks, and task-local activity reporting is not required.
    async fn complete_stream(
        &self,
        request: &LlmRequest,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError>;

    /// [`Self::complete_stream`] for a caller that discards every delta: no
    /// consumer can observe a second attempt, so a stream that ends before its
    /// terminal event must stay a retryable [`LlmError::StreamError`].
    async fn complete_stream_discarding_deltas(
        &self,
        request: &LlmRequest,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<LlmResponse, LlmError> {
        self.complete_stream(request, on_chunk).await
    }

    fn capabilities(&self) -> &ProviderCapabilities;
}
