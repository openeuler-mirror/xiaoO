use std::collections::BTreeSet;

use agent_contracts::TokenEstimator;
use agent_llm::{ChatMessageExt, CompletionConfigExt, LlmRequestExt, MessageRoleExt};
use agent_types::context::budget::scale_tokens;
use agent_types::{
    ChatMessage, CompletionConfig, ContentBlock, LlmError, LlmRequest, ResponseFormat, StopReason,
};
use llm_client::{BackgroundStreamBudget, LlmProviderWrapper};
use serde::{Deserialize, Serialize};

use crate::defaults::{SUMMARY_INPUT_SHRINK_ROUNDS, SUMMARY_MIN_LINE_TOKENS};
use crate::{CompactError, CompactResult};

/// Floor for the timeout hint's suggested value.
const MIN_SUGGESTED_ATTEMPT_TIMEOUT_SECS: u64 = 300;

/// Placeholder prefix; such a line describes one pass only and must never
/// re-enter `previous_lines`.
const DEGRADED_PLACEHOLDER_PREFIX: &str = "No model summary was generated";

const FRAMEWORK_NOTE_PREFIX: &str = "- Framework note:";

const FRAMEWORK_NOTE_BODY: &str = "auto-compaction output, not model-authored; budget statements here are void — see the latest <system-reminder>.";

const SUMMARY_SYSTEM_PROMPT: &str = "You compress conversation history into structured recall JSON. Use only the supplied source lines. Retain the current role, its responsibilities, and the status of required deliverables. Preserve concrete decisions, current state, failures, corrections, file references, and tool outcomes that still matter. Keep every string concise. Do not add markdown bullets or headings inside field values. Never state, infer or preserve context usage, token budget, window occupancy or remaining turns; the framework re-injects those every turn, so drop such statements from the source lines instead of carrying them over. Return ONLY a valid JSON object, no markdown fences.";

/// Self-subjecting budget phrases: a hit alone marks the line volatile.
const VOLATILE_BUDGET_NEEDLES: &[&str] = &[
    "token budget",
    "tokens used",
    "tokens remaining",
    "context usage",
    "context occupancy",
    "remaining turn",
    "token 预算",
    "剩余回合",
    "回合上限",
];

/// Subject + qualifier must both appear, so "disk is 92% used" stays a fact.
const VOLATILE_BUDGET_PAIRS: &[(&[&str], &[&str])] = &[
    (
        &["context window"],
        &["used", "usage", "occupanc", "full", "remaining", "%"],
    ),
    (&["上下文"], &["已用", "占用", "使用率", "剩余"]),
    (&["预算"], &["已用", "剩余", "上限", "不足"]),
    (
        &["context", "token", "window", "上下文", "预算"],
        &["% used", "percent used"],
    ),
];

const VOLATILE_BUDGET_WORD_PAIRS: &[(&[&str], &[&str])] = &[(
    &["turn", "turns", "回合"],
    &["remaining", "limit", "剩余", "上限"],
)];

fn map_summary_llm_error(error: LlmError, timeout_secs: u64) -> CompactError {
    match error {
        LlmError::RetryExhausted {
            attempts,
            timed_out: true,
            attempt_budget_exhausted: true,
            ..
        } => CompactError::SummaryLlmTimeout {
            source: error,
            timeout_secs,
            attempts,
            suggestion_secs: timeout_secs
                .saturating_mul(2)
                .max(MIN_SUGGESTED_ATTEMPT_TIMEOUT_SECS)
                .min(crate::defaults::MAX_SUMMARY_LLM_ATTEMPT_TIMEOUT_SECS),
        },
        other => CompactError::Llm(other),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SummaryCompressionBudget {
    pub max_summary_tokens: usize,
    pub preserve_tail_messages: usize,
    /// Per-attempt timeout for the streamed summary LLM call.
    #[serde(default = "crate::defaults::default_summary_llm_attempt_timeout_secs")]
    pub llm_attempt_timeout_secs: u64,
}

/// Ceiling for the summary request's own input: output reserve and safety
/// margin already subtracted.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SummaryRequestLimit {
    pub input_ceiling: usize,
    /// Real-over-estimated ratio; scales up only.
    pub calibration_factor: f64,
}

impl SummaryCompressionBudget {
    pub fn validate(&self) -> CompactResult<()> {
        self.stream_budget().map(|_| ())
    }

    /// Validate every field and return the budget the summary call runs under.
    pub fn stream_budget(&self) -> CompactResult<BackgroundStreamBudget> {
        if self.max_summary_tokens == 0 {
            return Err(CompactError::InvalidConfiguration {
                message: "max_summary_tokens must be greater than zero".to_string(),
            });
        }

        if self.preserve_tail_messages == 0 {
            return Err(CompactError::InvalidConfiguration {
                message: "preserve_tail_messages must be greater than zero".to_string(),
            });
        }

        BackgroundStreamBudget::from_secs(self.llm_attempt_timeout_secs).map_err(|_| {
            CompactError::InvalidConfiguration {
                message: format!(
                    "llm_attempt_timeout_secs must be in 1..={}",
                    crate::defaults::MAX_SUMMARY_LLM_ATTEMPT_TIMEOUT_SECS
                ),
            }
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SummaryCompressionResult {
    pub summary: String,
    pub covered_message_count: usize,
    pub estimated_tokens: usize,
    pub compressed_line_count: usize,
    pub removed_duplicate_lines: usize,
    pub omitted_line_count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SummaryLineKind {
    Header,
    Scope,
    PreviousSectionHeader,
    NewSectionHeader,
    PreviousDetail,
    NewDetail,
    OmissionNotice,
    FrameworkNote,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SummaryLine {
    text: String,
    kind: SummaryLineKind,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct CompactSummarySource {
    covered_message_count: usize,
    previous_context: Vec<String>,
    new_context: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct CompactSummaryResponse {
    previous_context: Vec<String>,
    new_context: Vec<String>,
}

pub async fn summarize_messages_with_previous<'a>(
    messages: impl IntoIterator<Item = &'a ChatMessage>,
    previous_summary: Option<&str>,
    estimator: &dyn TokenEstimator,
    budget: &SummaryCompressionBudget,
    provider: &LlmProviderWrapper,
    request_config: &CompletionConfig,
    limit: Option<&SummaryRequestLimit>,
) -> CompactResult<SummaryCompressionResult> {
    let stream_budget = budget.stream_budget()?;
    request_config
        .validate()
        .map_err(|error| CompactError::InvalidConfiguration {
            message: error.to_string(),
        })?;

    let target = budget.max_summary_tokens.min(
        provider
            .request_policy()
            .and_then(|p| p.background_max_tokens)
            .unwrap_or(request_config.max_tokens),
    );
    let supports_json_mode = provider.capabilities().supports_json_mode;

    // Render, measure the request as sent, shrink the per-message cap until it fits.
    let candidates = messages.into_iter().collect::<Vec<_>>();
    let covered_message_count = candidates.len();
    let (previous_lines, previous_duplicate_lines) =
        extract_previous_summary_lines(previous_summary);
    let mut line_cap = budget.max_summary_tokens;
    let mut shrink_rounds = 0usize;
    let (source, removed_duplicate_lines, measured_request) = loop {
        let (new_lines, new_duplicate_lines) = normalize_and_dedupe_lines(
            candidates
                .iter()
                .map(|message| render_message_line(message, estimator, line_cap))
                .collect(),
        );
        if new_lines.is_empty() {
            return Err(budget_exhausted(budget.max_summary_tokens));
        }

        let source = CompactSummarySource {
            covered_message_count,
            previous_context: previous_lines.clone(),
            new_context: new_lines,
        };
        let removed_duplicate_lines = new_duplicate_lines + previous_duplicate_lines;

        let Some(limit) = limit else {
            break (source, removed_duplicate_lines, None);
        };

        let request =
            build_summary_request(&source, request_config, supports_json_mode, target, false)?;
        let estimated = measured_input(&request, estimator, limit);
        if estimated <= limit.input_ceiling {
            break (source, removed_duplicate_lines, Some(request));
        }
        if line_cap <= SUMMARY_MIN_LINE_TOKENS || shrink_rounds >= SUMMARY_INPUT_SHRINK_ROUNDS {
            return Err(input_too_large(estimated, limit));
        }
        line_cap = shrink_line_cap(line_cap, estimated, limit.input_ceiling);
        shrink_rounds += 1;
    };

    // Retry only incomplete output, from the original source. Transport
    // failures and malformed but complete JSON are not truncation.
    let generate = async |request: LlmRequest| {
        let response = provider
            .complete_stream_background(
                &request,
                stream_budget,
                // Deltas only serve liveness.
                &|_| {},
            )
            .await
            .map_err(|error| map_summary_llm_error(error, budget.llm_attempt_timeout_secs))?;
        if matches!(response.message.stop_reason, StopReason::MaxTokens) {
            return Err(CompactError::SummaryTruncated);
        }
        parse_compact_summary_response(response.message.text.as_deref())
    };
    let first_request = match measured_request {
        Some(request) => request,
        None => build_summary_request(&source, request_config, supports_json_mode, target, false)?,
    };
    let compact_summary = match generate(first_request).await {
        // The retry halves the target and reworded the priority.
        Err(CompactError::SummaryTruncated) => {
            let retry_request =
                build_summary_request(&source, request_config, supports_json_mode, target, true)?;
            // The retry reworded the prompt, so it must clear the same gate.
            if let Some(limit) = limit {
                let estimated = measured_input(&retry_request, estimator, limit);
                if estimated > limit.input_ceiling {
                    return Err(input_too_large(estimated, limit));
                }
            }
            generate(retry_request).await?
        }
        result => result?,
    };
    let merged_lines = build_summary_lines(
        covered_message_count,
        &normalize_model_lines(compact_summary.previous_context, false),
        &normalize_model_lines(compact_summary.new_context, true),
    );
    let (compressed_lines, omitted_line_count) =
        cap_summary_lines(merged_lines, estimator, budget.max_summary_tokens);

    if !has_new_detail(&compressed_lines) {
        return Err(budget_exhausted(budget.max_summary_tokens));
    }

    let summary = join_summary_lines(&compressed_lines);
    let estimated_tokens = estimator.estimate_text_tokens(&summary);

    Ok(SummaryCompressionResult {
        summary,
        covered_message_count,
        estimated_tokens,
        compressed_line_count: compressed_lines.len(),
        removed_duplicate_lines,
        omitted_line_count,
    })
}

/// Estimated input tokens of a request as sent, under the caller's caliber.
fn measured_input(
    request: &LlmRequest,
    estimator: &dyn TokenEstimator,
    limit: &SummaryRequestLimit,
) -> usize {
    scale_tokens(
        estimator.estimate_request(request).total_tokens(),
        limit.calibration_factor,
    )
}

fn input_too_large(estimated: usize, limit: &SummaryRequestLimit) -> CompactError {
    CompactError::SummaryInputTooLarge {
        estimated,
        ceiling: limit.input_ceiling,
    }
}

fn budget_exhausted(max_summary_tokens: usize) -> CompactError {
    CompactError::SummaryBudgetExhausted {
        message: format!(
            "max_summary_tokens={max_summary_tokens} is too small to fit the first message summary"
        ),
    }
}

fn has_new_detail(lines: &[SummaryLine]) -> bool {
    lines
        .iter()
        .any(|line| matches!(line.kind, SummaryLineKind::NewDetail))
}

fn join_summary_lines(lines: &[SummaryLine]) -> String {
    lines
        .iter()
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Next per-message cap: proportional, with headroom so a second round converges.
fn shrink_line_cap(cap: usize, estimated: usize, ceiling: usize) -> usize {
    let scaled = (cap as u128 * ceiling as u128 / estimated.max(1) as u128) as usize;
    (scaled - scaled / 10).clamp(SUMMARY_MIN_LINE_TOKENS.min(cap), cap)
}

/// Applies the per-summary token cap, appending the omission notice when it fits.
fn cap_summary_lines(
    merged_lines: Vec<SummaryLine>,
    estimator: &dyn TokenEstimator,
    max_summary_tokens: usize,
) -> (Vec<SummaryLine>, usize) {
    let mut compressed_lines = select_summary_lines(&merged_lines, estimator, max_summary_tokens);
    let omitted_line_count = merged_lines.len().saturating_sub(compressed_lines.len());
    if omitted_line_count > 0 {
        let omission_notice = SummaryLine {
            text: format!("- Additional detail lines omitted: {omitted_line_count}"),
            kind: SummaryLineKind::OmissionNotice,
        };
        if summary_lines_fit(
            compressed_lines
                .iter()
                .cloned()
                .chain(std::iter::once(omission_notice.clone()))
                .collect::<Vec<_>>()
                .as_slice(),
            estimator,
            max_summary_tokens,
        ) {
            compressed_lines.push(omission_notice);
        }
    }

    (compressed_lines, omitted_line_count)
}

/// Drops `new_lines` that repeat a previous line, case-insensitively.
fn dedupe_against(previous_lines: &[String], new_lines: Vec<String>) -> Vec<String> {
    let seen = previous_lines
        .iter()
        .map(|line| normalize_line(line).to_ascii_lowercase())
        .collect::<BTreeSet<_>>();

    new_lines
        .into_iter()
        .filter(|line| !seen.contains(&normalize_line(line).to_ascii_lowercase()))
        .collect()
}

/// Placeholder summary for a pass without a model summary: same round-trippable
/// format and token cap as a real one, over the previous body.
pub(crate) fn degraded_summary(
    previous_summary: Option<&str>,
    covered: usize,
    reason: &str,
    estimator: &dyn TokenEstimator,
    max_summary_tokens: usize,
) -> String {
    let (previous_lines, _) = extract_previous_summary_lines(previous_summary);
    let new_lines = dedupe_against(
        &previous_lines,
        vec![format!(
            "{DEGRADED_PLACEHOLDER_PREFIX} ({reason}); re-derive the pending work from files, tool state and the active plan."
        )],
    );
    let (mut selected, _) = cap_summary_lines(
        build_summary_lines(covered, &previous_lines, &new_lines),
        estimator,
        max_summary_tokens,
    );
    if !has_new_detail(&selected) {
        // Degrading must not fail: drop the previous body, keep the placeholder.
        selected = build_summary_lines(covered, &[], &new_lines);
    }

    join_summary_lines(&selected)
}

/// Categorical reason for a degraded compaction, so provider diagnostics never
/// reach the history. `None` marks a failure that must fail fast.
pub(crate) fn degraded_reason(error: &CompactError) -> Option<&'static str> {
    Some(match error {
        CompactError::SummaryInputTooLarge { .. } => "summary input exceeds the model window",
        CompactError::SummaryLlmTimeout { .. } => "summary request timed out",
        // The background call has no cancel token today.
        CompactError::Llm(LlmError::Cancelled) => return None,
        // A misconfigured or unauthenticated provider fails every pass.
        CompactError::Llm(
            LlmError::ConfigError(_)
            | LlmError::AuthError { .. }
            | LlmError::ModelNotFound { .. }
            | LlmError::ProviderNotFound(_),
        ) => return None,
        CompactError::Llm(_) => "summary request failed",
        CompactError::SummaryParse { .. } | CompactError::SummaryTruncated => {
            "summary output was unusable"
        }
        CompactError::SummaryBudgetExhausted { .. } => "summary budget exhausted",
        CompactError::InvalidConfiguration { .. }
        | CompactError::InvalidBudget(_)
        | CompactError::Io(_)
        | CompactError::BoundaryNotFound { .. } => return None,
    })
}

/// Operator-facing tuning hint: fixed wording plus numbers only.
pub(crate) fn degraded_hint(error: &CompactError) -> Option<String> {
    match error {
        CompactError::SummaryLlmTimeout { .. } => Some(error.to_string()),
        CompactError::SummaryInputTooLarge { estimated, ceiling } => Some(format!(
            "summary input {estimated} estimated tokens exceeds the {ceiling} token ceiling; \
             raise the model context window or lower [compact] summary_max_tokens"
        )),
        _ => None,
    }
}

fn build_summary_request(
    source: &CompactSummarySource,
    request_config: &CompletionConfig,
    supports_json_mode: bool,
    target: usize,
    retry: bool,
) -> CompactResult<LlmRequest> {
    let source_json = serde_json::to_string(source).map_err(|_| CompactError::SummaryParse {
        message: "cannot serialize summary source".into(),
    })?;
    let (target, priority) = if retry {
        (target.div_ceil(2), "The previous output was cut off. Keep only essential facts for the next action. Omit examples and merge repeated details.")
    } else {
        (target, "Omit redundant details.")
    };
    let schema_hint = serde_json::to_string(&compact_summary_response_schema()).unwrap_or_default();
    let mut request = LlmRequest::new(vec![
        ChatMessage::system(SUMMARY_SYSTEM_PROMPT),
        ChatMessage::user(format!(
            "Fit the complete JSON object within {target} tokens, including syntax. Use compact JSON without indentation. {priority}\nSchema:\n{schema_hint}\n\nSource:\n{source_json}"
        )),
    ]);
    request.max_tokens = Some(request_config.max_tokens);
    request.temperature = Some(request_config.temperature);
    request.response_format = if supports_json_mode {
        ResponseFormat::JsonObject
    } else {
        ResponseFormat::Text
    };
    Ok(request)
}

fn parse_compact_summary_response(text: Option<&str>) -> CompactResult<CompactSummaryResponse> {
    let text = text.ok_or_else(|| CompactError::SummaryParse {
        message: "summary provider returned no text payload".to_string(),
    })?;

    // Strip markdown code fences if present (```json ... ```)
    let cleaned = text.trim();
    let cleaned = cleaned
        .strip_prefix("```json")
        .or_else(|| cleaned.strip_prefix("```"))
        .unwrap_or(cleaned);
    let cleaned = cleaned.strip_suffix("```").unwrap_or(cleaned).trim();

    serde_json::from_str(cleaned).map_err(|error| {
        if error.is_eof() && !cleaned.is_empty() {
            CompactError::SummaryTruncated
        } else {
            CompactError::SummaryParse {
                message: "summary provider returned invalid JSON".into(),
            }
        }
    })
}

fn compact_summary_response_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "previous_context": string_array_schema(),
            "new_context": string_array_schema()
        },
        "required": ["previous_context", "new_context"]
    })
}

fn string_array_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "array",
        "items": {
            "type": "string"
        }
    })
}

fn extract_previous_summary_lines(previous_summary: Option<&str>) -> (Vec<String>, usize) {
    let Some(previous_summary) = previous_summary else {
        return (Vec::new(), 0);
    };

    let raw_lines = previous_summary
        .lines()
        .filter_map(|line| {
            let normalized = normalize_line(line);
            if normalized.is_empty()
                || normalized == "Conversation summary:"
                || normalized.starts_with(FRAMEWORK_NOTE_PREFIX)
                || normalized.starts_with("- Scope:")
                || normalized == "- Previously compacted context:"
                || normalized == "- Newly compacted context:"
                || normalized.starts_with("- Additional detail lines omitted:")
                || strip_bullet_prefix(&normalized).starts_with(DEGRADED_PLACEHOLDER_PREFIX)
            {
                return None;
            }

            Some(strip_bullet_prefix(&normalized).to_string())
        })
        .collect::<Vec<_>>();

    let (normalized, removed_duplicate_lines) = normalize_and_dedupe_lines(raw_lines);
    (
        normalized
            .into_iter()
            .filter(|line| !is_volatile_budget_line(line))
            .collect(),
        removed_duplicate_lines,
    )
}

fn build_summary_lines(
    covered_message_count: usize,
    previous_lines: &[String],
    new_lines: &[String],
) -> Vec<SummaryLine> {
    let mut lines = vec![
        SummaryLine {
            text: "Conversation summary:".to_string(),
            kind: SummaryLineKind::Header,
        },
        SummaryLine {
            text: format!("{FRAMEWORK_NOTE_PREFIX} {FRAMEWORK_NOTE_BODY}"),
            kind: SummaryLineKind::FrameworkNote,
        },
        SummaryLine {
            text: format!("- Scope: {covered_message_count} compacted message(s)."),
            kind: SummaryLineKind::Scope,
        },
    ];

    if !previous_lines.is_empty() {
        lines.push(SummaryLine {
            text: "- Previously compacted context:".to_string(),
            kind: SummaryLineKind::PreviousSectionHeader,
        });
        lines.extend(previous_lines.iter().map(|line| SummaryLine {
            text: format!("  - {line}"),
            kind: SummaryLineKind::PreviousDetail,
        }));
    }

    lines.push(SummaryLine {
        text: "- Newly compacted context:".to_string(),
        kind: SummaryLineKind::NewSectionHeader,
    });
    lines.extend(new_lines.iter().map(|line| SummaryLine {
        text: format!("  - {line}"),
        kind: SummaryLineKind::NewDetail,
    }));

    lines
}

fn normalize_and_dedupe_lines(lines: Vec<String>) -> (Vec<String>, usize) {
    let mut seen = BTreeSet::new();
    let mut normalized = Vec::new();
    let mut removed_duplicate_lines = 0usize;

    for line in lines {
        let normalized_line = normalize_line(&line);
        if normalized_line.is_empty() {
            continue;
        }

        if !seen.insert(normalized_line.to_ascii_lowercase()) {
            removed_duplicate_lines += 1;
            continue;
        }

        normalized.push(normalized_line);
    }

    (normalized, removed_duplicate_lines)
}

fn normalize_model_lines(lines: Vec<String>, keep_when_all_volatile: bool) -> Vec<String> {
    let normalized = normalize_and_dedupe_lines(
        lines
            .into_iter()
            .map(|line| {
                line.trim()
                    .trim_start_matches("- ")
                    .trim_start_matches("* ")
                    .trim()
                    .to_string()
            })
            .collect(),
    )
    .0;
    let kept = normalized
        .iter()
        .filter(|line| !is_volatile_budget_line(line))
        .cloned()
        .collect::<Vec<_>>();
    if kept.len() == normalized.len() {
        return normalized;
    }
    if kept.is_empty() && keep_when_all_volatile {
        tracing::warn!(
            budget_like = normalized.len(),
            "every model summary line reads as a context-budget statement; keeping them"
        );
        return normalized;
    }
    tracing::debug!(
        dropped = normalized.len() - kept.len(),
        "dropped context-budget statements from the model summary"
    );
    kept
}

fn is_volatile_budget_line(line: &str) -> bool {
    let lowered = line.to_lowercase();
    VOLATILE_BUDGET_NEEDLES
        .iter()
        .any(|needle| lowered.contains(needle))
        || VOLATILE_BUDGET_PAIRS.iter().any(|(subjects, qualifiers)| {
            subjects.iter().any(|subject| lowered.contains(subject))
                && qualifiers
                    .iter()
                    .any(|qualifier| lowered.contains(qualifier))
        })
        || VOLATILE_BUDGET_WORD_PAIRS
            .iter()
            .any(|(subjects, qualifiers)| {
                subjects
                    .iter()
                    .any(|subject| contains_word(&lowered, subject))
                    && qualifiers
                        .iter()
                        .any(|qualifier| contains_word(&lowered, qualifier))
            })
}

fn contains_word(haystack: &str, word: &str) -> bool {
    if !word.is_ascii() {
        return haystack.contains(word);
    }

    haystack.match_indices(word).any(|(index, _)| {
        let before_ok = haystack[..index]
            .chars()
            .next_back()
            .is_none_or(|character| !character.is_ascii_alphanumeric() && character != '_');
        let after = index + word.len();
        let after_ok = haystack[after..]
            .chars()
            .next()
            .is_none_or(|character| !character.is_ascii_alphanumeric() && character != '_');
        before_ok && after_ok
    })
}

fn select_summary_lines(
    lines: &[SummaryLine],
    estimator: &dyn TokenEstimator,
    max_summary_tokens: usize,
) -> Vec<SummaryLine> {
    let mut selected_indexes = Vec::new();

    for priority in 0..=4 {
        for (index, line) in lines.iter().enumerate() {
            if line_priority(line.kind) != priority || selected_indexes.contains(&index) {
                continue;
            }

            let candidate = selected_indexes
                .iter()
                .map(|selected_index| lines[*selected_index].clone())
                .chain(std::iter::once(line.clone()))
                .collect::<Vec<_>>();
            if summary_lines_fit(&candidate, estimator, max_summary_tokens) {
                selected_indexes.push(index);
            }
        }
    }

    selected_indexes.sort_unstable();
    selected_indexes
        .into_iter()
        .map(|index| lines[index].clone())
        .collect()
}

fn summary_lines_fit(
    lines: &[SummaryLine],
    estimator: &dyn TokenEstimator,
    max_summary_tokens: usize,
) -> bool {
    let candidate = lines
        .iter()
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    estimator.estimate_text_tokens(&candidate) <= max_summary_tokens
}

fn line_priority(kind: SummaryLineKind) -> usize {
    match kind {
        SummaryLineKind::Header | SummaryLineKind::Scope => 0,
        SummaryLineKind::NewSectionHeader | SummaryLineKind::NewDetail => 1,
        SummaryLineKind::PreviousSectionHeader | SummaryLineKind::PreviousDetail => 2,
        SummaryLineKind::OmissionNotice => 3,
        SummaryLineKind::FrameworkNote => 4,
    }
}

fn normalize_line(line: &str) -> String {
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_bullet_prefix(line: &str) -> &str {
    line.strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .unwrap_or(line)
}

fn render_message_line(
    message: &ChatMessage,
    estimator: &dyn TokenEstimator,
    max_tokens: usize,
) -> String {
    let prefix = format!("[{}] ", message.role.as_str());
    let prefix_tokens = estimator.estimate_text_tokens(&prefix);
    if prefix_tokens >= max_tokens {
        return prefix.trim_end().to_string();
    }

    let content_budget = max_tokens.saturating_sub(prefix_tokens);
    let mut rendered_blocks = Vec::new();

    for block in &message.blocks {
        let block_budget = content_budget
            .saturating_sub(estimator.estimate_text_tokens(&rendered_blocks.join(" | ")));
        if block_budget == 0 {
            break;
        }

        let rendered_block = render_block(block, estimator, block_budget);
        let candidate_blocks = if rendered_blocks.is_empty() {
            rendered_block.clone()
        } else {
            format!("{} | {}", rendered_blocks.join(" | "), rendered_block)
        };

        if estimator.estimate_text_tokens(&candidate_blocks) > content_budget {
            break;
        }

        rendered_blocks.push(rendered_block);
    }

    if rendered_blocks.is_empty() {
        prefix.trim_end().to_string()
    } else {
        format!("{prefix}{}", rendered_blocks.join(" | "))
    }
}

fn render_block(block: &ContentBlock, estimator: &dyn TokenEstimator, max_tokens: usize) -> String {
    match block {
        ContentBlock::Text { text } => fit_text_to_token_budget(text, estimator, max_tokens),
        ContentBlock::ToolUse {
            call_id,
            tool_name,
            input,
        } => {
            let prefix = format!("tool_use:{tool_name}:{call_id}:");
            let prefix_tokens = estimator.estimate_text_tokens(&prefix);
            let payload = fit_text_to_token_budget(
                &input.to_string(),
                estimator,
                max_tokens.saturating_sub(prefix_tokens),
            );
            format!("{prefix}{payload}")
        }
        ContentBlock::ToolResult {
            call_id,
            tool_name,
            output,
            is_error,
        } => {
            let prefix = format!("tool_result:{tool_name}:{call_id}:{is_error}:");
            let prefix_tokens = estimator.estimate_text_tokens(&prefix);
            let payload = fit_text_to_token_budget(
                output,
                estimator,
                max_tokens.saturating_sub(prefix_tokens),
            );
            format!("{prefix}{payload}")
        }
        ContentBlock::Image { description } => {
            let prefix = "image:".to_string();
            let prefix_tokens = estimator.estimate_text_tokens(&prefix);
            let payload = fit_text_to_token_budget(
                description,
                estimator,
                max_tokens.saturating_sub(prefix_tokens),
            );
            format!("{prefix}{payload}")
        }
        ContentBlock::Document { description } => {
            let prefix = "document:".to_string();
            let prefix_tokens = estimator.estimate_text_tokens(&prefix);
            let payload = fit_text_to_token_budget(
                description,
                estimator,
                max_tokens.saturating_sub(prefix_tokens),
            );
            format!("{prefix}{payload}")
        }
    }
}

fn fit_text_to_token_budget(
    text: &str,
    estimator: &dyn TokenEstimator,
    max_tokens: usize,
) -> String {
    if max_tokens == 0 || text.is_empty() {
        return String::new();
    }

    let mut accepted_words = Vec::new();
    for word in text.split_whitespace() {
        let candidate = if accepted_words.is_empty() {
            word.to_string()
        } else {
            format!("{} {}", accepted_words.join(" "), word)
        };

        if estimator.estimate_text_tokens(&candidate) > max_tokens {
            break;
        }

        accepted_words.push(word.to_string());
    }

    if !accepted_words.is_empty() {
        return accepted_words.join(" ");
    }

    let mut accepted_characters = String::new();
    for character in text.chars() {
        let mut candidate = accepted_characters.clone();
        candidate.push(character);
        if estimator.estimate_text_tokens(&candidate) > max_tokens {
            break;
        }
        accepted_characters = candidate;
    }

    accepted_characters
}
