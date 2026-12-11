use serde::Serialize;
use xiaoo_api::llm::{
    default_summary_llm_attempt_timeout_secs, DEFAULT_AUTO_COMPACT_RATIO, DEFAULT_BLOCKING_RATIO,
    DEFAULT_SUMMARY_LLM_MAX_TOKENS, DEFAULT_SUMMARY_MAX_TOKENS, DEFAULT_SUMMARY_PRESERVE_TAIL,
    MAX_SUMMARY_LLM_ATTEMPT_TIMEOUT_SECS,
};

use crate::daemon_config::{CompactConfig, DaemonConfig};

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CompactIssue {
    pub path: String,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Serialize)]
pub struct EffectiveCompactConfig {
    pub auto_compact_ratio: f64,
    pub blocking_ratio: f64,
    pub summary_max_tokens: usize,
    pub summary_preserve_tail: usize,
    pub summary_llm_max_tokens: usize,
    pub summary_llm_attempt_timeout_secs: u64,
}

#[derive(Debug, Serialize)]
pub struct CompactReport {
    pub schema_version: u32,
    pub configured: bool,
    pub valid: bool,
    pub configured_fields: Vec<&'static str>,
    pub effective: EffectiveCompactConfig,
    pub errors: Vec<CompactIssue>,
}

pub fn compact_report(config: &DaemonConfig) -> CompactReport {
    let compact = config.app.compact.as_ref();
    let errors = compact.map(compact_issues).unwrap_or_default();
    CompactReport {
        schema_version: 1,
        configured: compact.is_some(),
        valid: errors.is_empty(),
        configured_fields: compact.map(configured_fields).unwrap_or_default(),
        effective: effective_config(compact),
        errors,
    }
}

pub fn compact_issues(config: &CompactConfig) -> Vec<CompactIssue> {
    let effective = effective_config(Some(config));
    let mut errors = Vec::new();
    for (name, ratio) in [
        ("auto_compact_ratio", effective.auto_compact_ratio),
        ("blocking_ratio", effective.blocking_ratio),
    ] {
        if !(ratio > 0.0 && ratio <= 1.0) {
            issue(
                &mut errors,
                &format!("compact.{name}"),
                "out_of_range",
                "压缩比例必须大于 0 且不大于 1",
            );
        }
    }
    if effective.auto_compact_ratio > effective.blocking_ratio {
        issue(
            &mut errors,
            "compact",
            "invalid_threshold_order",
            "压缩阈值必须满足 auto_compact_ratio ≤ blocking_ratio",
        );
    }
    for (name, value) in [
        ("summary_max_tokens", effective.summary_max_tokens),
        ("summary_preserve_tail", effective.summary_preserve_tail),
        ("summary_llm_max_tokens", effective.summary_llm_max_tokens),
    ] {
        if value == 0 {
            issue(
                &mut errors,
                &format!("compact.{name}"),
                "out_of_range",
                "该值必须大于 0",
            );
        }
    }
    if effective.summary_llm_attempt_timeout_secs == 0 {
        issue(
            &mut errors,
            "compact.summary_llm_attempt_timeout_secs",
            "out_of_range",
            "该值必须大于 0",
        );
    } else if effective.summary_llm_attempt_timeout_secs > MAX_SUMMARY_LLM_ATTEMPT_TIMEOUT_SECS {
        issue(
            &mut errors,
            "compact.summary_llm_attempt_timeout_secs",
            "out_of_range",
            format!(
                "该值过大（上限 {}，超过一整天通常意味着单位写错）；慢模型/网关建议 300–600",
                MAX_SUMMARY_LLM_ATTEMPT_TIMEOUT_SECS
            ),
        );
    }
    errors
}

fn effective_config(config: Option<&CompactConfig>) -> EffectiveCompactConfig {
    EffectiveCompactConfig {
        auto_compact_ratio: config
            .and_then(|value| value.auto_compact_ratio)
            .unwrap_or(DEFAULT_AUTO_COMPACT_RATIO),
        blocking_ratio: config
            .and_then(|value| value.blocking_ratio)
            .unwrap_or(DEFAULT_BLOCKING_RATIO),
        summary_max_tokens: config
            .and_then(|value| value.summary_max_tokens)
            .unwrap_or(DEFAULT_SUMMARY_MAX_TOKENS),
        summary_preserve_tail: config
            .and_then(|value| value.summary_preserve_tail)
            .unwrap_or(DEFAULT_SUMMARY_PRESERVE_TAIL),
        summary_llm_max_tokens: config
            .and_then(|value| value.summary_llm_max_tokens)
            .unwrap_or(DEFAULT_SUMMARY_LLM_MAX_TOKENS),
        summary_llm_attempt_timeout_secs: config
            .and_then(|value| value.summary_llm_attempt_timeout_secs)
            .unwrap_or_else(default_summary_llm_attempt_timeout_secs),
    }
}

fn configured_fields(config: &CompactConfig) -> Vec<&'static str> {
    let mut fields = Vec::new();
    for (name, configured) in [
        ("auto_compact_ratio", config.auto_compact_ratio.is_some()),
        ("blocking_ratio", config.blocking_ratio.is_some()),
        ("summary_max_tokens", config.summary_max_tokens.is_some()),
        (
            "summary_preserve_tail",
            config.summary_preserve_tail.is_some(),
        ),
        (
            "summary_llm_max_tokens",
            config.summary_llm_max_tokens.is_some(),
        ),
        (
            "summary_llm_attempt_timeout_secs",
            config.summary_llm_attempt_timeout_secs.is_some(),
        ),
    ] {
        if configured {
            fields.push(name);
        }
    }
    fields
}

fn issue(errors: &mut Vec<CompactIssue>, path: &str, code: &str, message: impl Into<String>) {
    errors.push(CompactIssue {
        path: path.to_string(),
        code: code.to_string(),
        message: message.into(),
    });
}

#[cfg(test)]
#[path = "../../../tests/unit/serverside/compact_management_test.rs"]
mod tests;
