use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextSeverity {
    Normal,
    AutoCompact,
    Blocking,
}

/// Whether the number is a pure estimate or anchored on real `prompt_tokens`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EstimateSource {
    #[default]
    Estimate,
    Real,
    Mixed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextAnalysis {
    pub severity: ContextSeverity,
    /// System + tools + history: the numerator every threshold compares against.
    pub estimated_tokens: usize,
    pub should_compact: bool,
    pub available_tokens: usize,
    pub usage_ratio: f64,
    pub history_tokens: usize,
    /// System + tools part of `estimated_tokens`.
    pub fixed_tokens: usize,
    /// `total_budget - reserved_for_output`: the denominator of the ratios.
    pub input_budget: usize,
    pub estimate_source: EstimateSource,
    /// Real/estimate ratio applied to the estimate; 1.0 when unanchored.
    pub calibration_factor: f64,
}

impl ContextAnalysis {
    pub fn needs_compression(&self) -> bool {
        self.should_compact
    }
}
