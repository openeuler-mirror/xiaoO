use serde::{Deserialize, Serialize};

/// Token split of one request; `total_tokens` is every threshold's numerator.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestEstimate {
    pub system_tokens: usize,
    /// Serialized tool specs plus tool-choice / response-format framing.
    pub tools_tokens: usize,
    pub history_tokens: usize,
}

/// Scales up only: shrinking and non-finite factors are ignored.
pub fn scale_tokens(tokens: usize, factor: f64) -> usize {
    if !(factor.is_finite() && factor > 1.0) {
        return tokens;
    }
    ((tokens as f64) * factor).ceil() as usize
}

impl RequestEstimate {
    /// Tokens that do not shrink when history is compacted.
    pub fn fixed_tokens(&self) -> usize {
        self.system_tokens.saturating_add(self.tools_tokens)
    }

    pub fn total_tokens(&self) -> usize {
        self.fixed_tokens().saturating_add(self.history_tokens)
    }

    pub fn scaled(self, factor: f64) -> Self {
        Self {
            system_tokens: scale_tokens(self.system_tokens, factor),
            tools_tokens: scale_tokens(self.tools_tokens, factor),
            history_tokens: scale_tokens(self.history_tokens, factor),
        }
    }
}
