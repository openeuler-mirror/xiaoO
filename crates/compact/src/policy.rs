use agent_contracts::TokenBudgetPolicy;
use agent_types::compression::{ContextAnalysis, ContextSeverity, EstimateSource};
use agent_types::{BudgetError, TokenBudgetConfig};
use serde::{Deserialize, Serialize};

use crate::{CompactError, CompactResult};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CompactionPolicy {
    pub total_budget: usize,
    pub reserved_for_output: usize,
    pub reserved_for_system: usize,
    pub hard_limit_ratio: f64,
}

impl CompactionPolicy {
    pub fn from_budget(budget: &TokenBudgetConfig) -> Self {
        Self {
            total_budget: budget.total_budget,
            reserved_for_output: budget.reserved_for_output,
            reserved_for_system: budget.reserved_for_system,
            hard_limit_ratio: budget.hard_limit_ratio,
        }
    }

    /// `total_budget - reserved_for_output`: the only denominator the decision path uses.
    pub fn input_budget(&self) -> CompactResult<usize> {
        TokenBudgetPolicy::validate(self)?;
        Ok(self.total_budget.saturating_sub(self.reserved_for_output))
    }

    /// Legacy [`TokenBudgetPolicy`] view; not part of the compression decision.
    pub fn history_limit(&self) -> CompactResult<usize> {
        let available = self.available_budget()?;
        Ok((available as f64 * self.hard_limit_ratio).floor() as usize)
    }
}

impl TokenBudgetPolicy for CompactionPolicy {
    fn total_budget(&self) -> usize {
        self.total_budget
    }

    fn reserved_for_output(&self) -> usize {
        self.reserved_for_output
    }

    fn reserved_for_system(&self) -> usize {
        self.reserved_for_system
    }

    fn hard_limit_ratio(&self) -> f64 {
        self.hard_limit_ratio
    }

    fn validate(&self) -> Result<(), BudgetError> {
        if self.total_budget == 0 {
            return Err(BudgetError::InvalidTotalBudget {
                message: "total_budget must be greater than zero".to_string(),
            });
        }
        if !(0.0..=1.0).contains(&self.hard_limit_ratio) {
            return Err(BudgetError::InvalidHardLimitRatio {
                ratio: self.hard_limit_ratio,
            });
        }
        Ok(())
    }

    fn available_budget(&self) -> Result<usize, BudgetError> {
        TokenBudgetPolicy::validate(self)?;
        Ok(self
            .total_budget
            .saturating_sub(self.reserved_for_output)
            .saturating_sub(self.reserved_for_system))
    }

    fn history_limit(&self) -> Result<usize, BudgetError> {
        let available = TokenBudgetPolicy::available_budget(self)?;
        Ok((available as f64 * self.hard_limit_ratio).floor() as usize)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ContextThresholds {
    pub auto_compact_ratio: f64,
    pub blocking_ratio: f64,
}

impl ContextThresholds {
    pub fn validate(&self) -> CompactResult<()> {
        let ratios = [
            ("auto_compact_ratio", self.auto_compact_ratio),
            ("blocking_ratio", self.blocking_ratio),
        ];

        for (name, ratio) in ratios {
            if !(0.0 < ratio && ratio <= 1.0) {
                return Err(CompactError::InvalidConfiguration {
                    message: format!("{name} must be in (0.0, 1.0]"),
                });
            }
        }

        if self.auto_compact_ratio > self.blocking_ratio {
            return Err(CompactError::InvalidConfiguration {
                message: "auto_compact_ratio <= blocking_ratio must hold".to_string(),
            });
        }

        Ok(())
    }
}

pub struct CompactionPolicyService {
    thresholds: ContextThresholds,
}

impl CompactionPolicyService {
    pub fn new(thresholds: ContextThresholds) -> CompactResult<Self> {
        thresholds.validate()?;
        Ok(Self { thresholds })
    }

    pub fn thresholds(&self) -> &ContextThresholds {
        &self.thresholds
    }

    /// Thresholds are ratios of the real input budget (`window - output`).
    pub(crate) fn auto_compact_threshold(&self, input_budget: usize) -> usize {
        (input_budget as f64 * self.thresholds.auto_compact_ratio).floor() as usize
    }

    pub(crate) fn blocking_threshold(&self, input_budget: usize) -> usize {
        (input_budget as f64 * self.thresholds.blocking_ratio).floor() as usize
    }

    /// Compares `history_tokens + fixed_tokens` against the thresholds.
    pub fn analyze(
        &self,
        history_tokens: usize,
        fixed_tokens: usize,
        policy: &CompactionPolicy,
    ) -> CompactResult<ContextAnalysis> {
        let input_budget = policy.input_budget()?;
        let input_tokens = history_tokens.saturating_add(fixed_tokens);
        let severity = if input_tokens >= self.blocking_threshold(input_budget) {
            ContextSeverity::Blocking
        } else if input_tokens >= self.auto_compact_threshold(input_budget) {
            ContextSeverity::AutoCompact
        } else {
            ContextSeverity::Normal
        };
        Ok(analysis(
            severity,
            history_tokens,
            fixed_tokens,
            input_budget,
        ))
    }
}

/// A zero `input_budget` reads as no headroom.
pub(crate) fn analysis(
    severity: ContextSeverity,
    history_tokens: usize,
    fixed_tokens: usize,
    input_budget: usize,
) -> ContextAnalysis {
    let estimated_tokens = history_tokens.saturating_add(fixed_tokens);
    let should_compact = severity != ContextSeverity::Normal;
    ContextAnalysis {
        severity,
        estimated_tokens,
        should_compact,
        available_tokens: input_budget.saturating_sub(estimated_tokens),
        usage_ratio: if input_budget == 0 {
            0.0
        } else {
            estimated_tokens as f64 / input_budget as f64
        },
        history_tokens,
        fixed_tokens,
        input_budget,
        estimate_source: EstimateSource::Estimate,
        calibration_factor: 1.0,
    }
}
