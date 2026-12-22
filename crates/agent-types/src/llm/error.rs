#[derive(Clone, Debug, thiserror::Error)]
pub enum LlmError {
    #[error("request failed: {message}")]
    RequestFailed { message: String },

    #[error("HTTP error: {0}")]
    HttpError(String),

    #[error("API error: {0}")]
    ApiError(String),

    #[error("parse error: {0}")]
    ParseError(String),

    #[error("rate limited (retry after {retry_after_ms}ms): {message}")]
    RateLimited {
        retry_after_ms: u64,
        message: String,
        /// HTTP failure status, when the error came from the response status.
        response_status: Option<u16>,
    },

    #[error("authentication error: {message}")]
    AuthError { message: String },

    #[error("model not found: {model}")]
    ModelNotFound { model: String },

    #[error("provider not found: {0}")]
    ProviderNotFound(String),

    #[error("configuration error: {0}")]
    ConfigError(String),

    #[error("context length exceeded: {message}")]
    ContextLengthExceeded { message: String },

    #[error("stream error: {message}")]
    StreamError { message: String },

    #[error("IO error: {0}")]
    IoError(String),

    #[error("timeout")]
    Timeout,

    #[error("LLM request failed after {attempts} attempts: {message}")]
    RetryExhausted {
        attempts: u32,
        message: String,
        /// Whether the last attempt failed as a timeout.
        timed_out: bool,
        /// Whether the per-attempt budget, not a read deadline, cut the last attempt short.
        attempt_budget_exhausted: bool,
    },

    #[error("cancelled")]
    Cancelled,
}

impl LlmError {
    /// Whether this error is a timeout: `Timeout`, a reqwest timeout surfaced
    /// as `HttpError` (message prefixed with `"Request timeout: "`), or the
    /// last error of a `RetryExhausted` chain.
    pub fn is_timeout(&self) -> bool {
        match self {
            LlmError::Timeout => true,
            LlmError::HttpError(message) => message.starts_with("Request timeout: "),
            LlmError::RetryExhausted { timed_out, .. } => *timed_out,
            _ => false,
        }
    }
}

impl From<std::io::Error> for LlmError {
    fn from(e: std::io::Error) -> Self {
        LlmError::IoError(e.to_string())
    }
}
