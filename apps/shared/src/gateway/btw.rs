//! One-shot `/btw` side questions.
//!
//! `/btw` lets the user ask the model a question against the *already
//! persisted* conversation without starting a turn: no message is appended to
//! the session, no tool runs, and no snapshot/trace gets written. The request
//! keeps the session's system prompt and history byte-identical and only
//! appends a short tail user message, so it stays prefix-cache friendly with
//! the next real turn (the provider may reuse the cached `[system, history]`
//! prefix).
//!
//! All of this lives in the service layer (not the wire protocol): `/btw` is
//! local-TUI only. Remote `/remote` sessions do not expose it.

use std::sync::{Arc, PoisonError};

use agent_contracts::{PromptBuildInput, PromptBuilder, TokenEstimator, UnifiedTokenEstimator};
use agent_types::context::prompt::{EnvironmentInfo, SkillSummary};
use agent_types::context::FeatureFlags;
use agent_types::llm::{ChatMessage, ContentBlock, LlmRequest, MessageRole, ReasoningEffort};
use compact::CompactionPolicy;
use llm_client::{LlmError, LlmProviderWrapper};
use prompt::PromptBuilderImpl;
use tokio_util::sync::CancellationToken;

use crate::gateway::{SessionRecord, SessionServiceError};

/// Maximum size of the user's side question, in bytes.
pub const BTW_MAX_QUESTION_BYTES: usize = 8 * 1024;

/// Output cap for a side question. The user asked a quick question; an
/// unbounded answer would burn tokens for no benefit. This also determines the
/// input headroom the budget pre-check reserves.
pub const BTW_MAX_OUTPUT_TOKENS: usize = 2048;

/// Validate and normalize a `/btw` question.
///
/// Both the service entry point and [`compose_btw_prompt`] run this, so an
/// empty or oversized question can never reach the model — including callers
/// that build a prompt directly without going through `SessionService::btw`.
pub fn validate_btw_question(question: &str) -> Result<String, SessionServiceError> {
    let trimmed = question.trim();
    if trimmed.is_empty() {
        return Err(SessionServiceError::InvalidRequest {
            message: "/btw question is empty".to_string(),
        });
    }
    if trimmed.len() > BTW_MAX_QUESTION_BYTES {
        return Err(SessionServiceError::PayloadTooLarge {
            message: format!(
                "/btw question is too long ({} bytes, max {})",
                trimmed.len(),
                BTW_MAX_QUESTION_BYTES
            ),
        });
    }
    Ok(trimmed.to_string())
}

/// Tail instruction for the side question. Deliberately *not* part of the
/// system prompt: the system message must stay byte-identical to the main
/// turn's for prefix-cache reuse.
pub const BTW_TAIL_INSTRUCTION: &str = "<system-reminder>\n\
# /btw side question\n\
This is a one-shot side question from the user. It is not part of the main\n\
conversation: nothing in this exchange is saved to the session history, and\n\
the main task is unaffected. No tools are available in this reply.\n\
\n\
Answer directly and concisely using the conversation above as context. If the\n\
answer needs information that is not present in this conversation, say so\n\
instead of claiming to have run commands or read files.\n\
</system-reminder>";

/// A one-shot side question against an existing session.
///
/// Local-only service-layer type: it intentionally has no serde/wire contract.
#[derive(Debug, Clone)]
pub struct BtwSideRequest {
    pub session_id: String,
    pub question: String,
    /// Reasoning tier for this side question. `None` uses the provider default.
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// Result of a completed side question.
#[derive(Debug, Clone)]
pub struct BtwAnswer {
    pub answer: String,
}

/// Receives streamed answer deltas.
///
/// `reset=true` means "discard everything shown so far" — the provider wrapper
/// emits this before retrying a failed stream attempt, mirroring
/// [`agent_types::llm::StreamChunk::reset`].
pub trait BtwEventSink: Send + Sync {
    fn on_delta(&self, delta: &str, reset: bool);
}

/// Remove an incomplete tool round from the *tail* of the history.
///
/// Persisted history normally ends at a completed round. A turn suspended on a
/// tool interaction, or a partially persisted turn, can leave a trailing
/// assistant `ToolUse` without its `ToolResult` (or a dangling `ToolResult`).
/// Providers reject such a history, so drop only the incomplete tail and keep
/// every earlier message untouched — a tail cut still leaves the remaining
/// prefix cacheable, unlike front trimming.
pub fn sanitize_history_for_btw(history: &mut Vec<ChatMessage>) {
    while history.last().is_some_and(|message| !is_safe_tail(message)) {
        history.pop();
    }

    // Defense in depth for mid-history dangling tool uses (e.g. a batch where
    // one call was stranded). Reuse the same invariant the turn supervisor
    // applies when resuming a conversation; only blocks are removed here.
    super::session_supervisor::drop_unanswered_tool_uses(history);
    history.retain(|message| !message.blocks.is_empty());
    // Removing an empty message can expose a new unsafe tail (e.g. an
    // assistant tool-use message that just lost its only block).
    while history.last().is_some_and(|message| !is_safe_tail(message)) {
        history.pop();
    }

    // Rewritten blocks invalidate the per-message token cache.
    for message in history.iter_mut() {
        message.estimated_tokens = None;
    }
}

fn is_safe_tail(message: &ChatMessage) -> bool {
    match message.role {
        MessageRole::User => true,
        MessageRole::Assistant => {
            let has_text = message.blocks.iter().any(|block| match block {
                ContentBlock::Text { text } => !text.trim().is_empty(),
                _ => false,
            });
            let has_tool_use = message
                .blocks
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolUse { .. }));
            has_text && !has_tool_use
        }
        MessageRole::System | MessageRole::Tool => false,
    }
}

/// Append the side-question message to `history`.
///
/// The common case (history ends with a clean assistant reply) pushes a new
/// user message, keeping the full `[system, history]` prefix intact. When the
/// history ends with a user message (rare — e.g. a user message persisted
/// without an assistant reply), the question is appended to that message
/// instead of creating two consecutive user messages.
pub(crate) fn append_side_question(history: &mut Vec<ChatMessage>, question: &str) {
    debug_assert!(
        !question.trim().is_empty(),
        "compose_btw_prompt validates the question before appending it"
    );
    let text = format!("{BTW_TAIL_INSTRUCTION}\n\n{question}");
    if history
        .last()
        .is_some_and(|message| matches!(message.role, MessageRole::User))
    {
        if let Some(last) = history.last_mut() {
            last.blocks.push(ContentBlock::Text { text });
            last.estimated_tokens = None;
        }
        return;
    }
    history.push(ChatMessage {
        role: MessageRole::User,
        blocks: vec![ContentBlock::Text { text }],
        message_id: None,
        timestamp_ms: 0,
        api_usage_tokens: None,
        reasoning_content: None,
        estimated_tokens: None,
    });
}

/// Build the one-shot request for a side question.
///
/// `system_prompt`, `feature_flags` and `budget` come from the persisted
/// session record; together with the unchanged history prefix this keeps the
/// request aligned with what the main model last saw. The btw instruction is
/// carried only by the tail user message.
pub async fn compose_btw_prompt(
    record: &SessionRecord,
    skill_summaries: Arc<[SkillSummary]>,
    question: &str,
    reasoning_effort: ReasoningEffort,
) -> Result<LlmRequest, SessionServiceError> {
    let question = validate_btw_question(question)?;
    if record.runtime.system_prompt.trim().is_empty() {
        return Err(SessionServiceError::InvalidRequest {
            message: "session has no system prompt yet; send a message before using /btw"
                .to_string(),
        });
    }
    let (mut history, turn_count) = match record.loop_state.as_ref() {
        Some(loop_state) => (loop_state.messages.as_ref().clone(), loop_state.turn_count),
        None => (Vec::new(), 0),
    };
    sanitize_history_for_btw(&mut history);
    append_side_question(&mut history, &question);

    let mut feature_flags: FeatureFlags = record.runtime.feature_flags.clone();
    // No tools are exposed: keep the flag consistent with the empty tool list.
    feature_flags.tool_execution = false;

    let input = PromptBuildInput {
        system_prompt: record.runtime.system_prompt.clone(),
        messages: history,
        visible_tools: Vec::new(),
        skill_summaries,
        // Per-turn volatile state (plan / horizon / recalled memory) is
        // intentionally not re-injected: it is the main turn's tail, not part
        // of the cacheable prefix.
        memory_snippets: Vec::new(),
        environment: EnvironmentInfo {
            model: String::new(),
            cwd: String::new(),
            workspace_root: None,
            date: String::new(),
            agent_id: record.runtime.agent_id.0.clone(),
        },
        feature_flags,
        turn_count,
        budget: record.runtime.token_budget.clone(),
    };

    let result =
        PromptBuilderImpl
            .build(input)
            .await
            .map_err(|error| SessionServiceError::CoreRun {
                message: format!("failed to build /btw prompt: {error}"),
            })?;

    let mut request = result.request;
    request.reasoning_effort = reasoning_effort;
    // `PromptBuilderImpl` derives the cap from the session's output reserve.
    // Clamp to the btw cap, and never send `max_tokens: 0` (some providers
    // reject it outright) if a degenerate budget reports no output reserve.
    let configured_output = request.max_tokens.unwrap_or(BTW_MAX_OUTPUT_TOKENS);
    request.max_tokens = Some(if configured_output == 0 {
        BTW_MAX_OUTPUT_TOKENS
    } else {
        configured_output.min(BTW_MAX_OUTPUT_TOKENS)
    });

    ensure_btw_fits_budget(record, &request)?;
    Ok(request)
}

/// Reject a side question that would not fit the session's context budget.
///
/// This is deliberately a pre-check only: trimming old messages would destroy
/// the shared prefix (and the whole point of a context-consistent fork). A
/// main-session context is already compacted to fit, so in practice only a
/// near-limit session plus the added question can trip this. `/btw` cannot
/// compress, so it compares against the full input budget.
fn ensure_btw_fits_budget(
    record: &SessionRecord,
    request: &LlmRequest,
) -> Result<(), SessionServiceError> {
    let mut policy = CompactionPolicy::from_budget(&record.runtime.token_budget);
    // Reserve the request's actual (clamped) output cap, not the session's
    // full output reserve: the side question deliberately asks for less.
    policy.reserved_for_output = request.max_tokens.unwrap_or(BTW_MAX_OUTPUT_TOKENS);
    let input_budget = policy
        .input_budget()
        .map_err(|error| SessionServiceError::CoreRun {
            message: format!("failed to evaluate /btw token budget: {error}"),
        })?;
    let estimated = UnifiedTokenEstimator::new()
        .estimate_request(request)
        .total_tokens();
    if estimated > input_budget {
        return Err(SessionServiceError::PayloadTooLarge {
            message: format!(
                "session context is too close to its limit for /btw \
                 (estimated {estimated} input tokens, {input_budget} available); \
                 finish or compact the current session first"
            ),
        });
    }
    Ok(())
}

/// Run the side question and accumulate the streamed answer.
pub async fn complete_btw(
    provider: &LlmProviderWrapper,
    request: LlmRequest,
    sink: Option<Arc<dyn BtwEventSink>>,
    cancel: Option<CancellationToken>,
) -> Result<Option<BtwAnswer>, SessionServiceError> {
    let cancel = cancel.unwrap_or_default();
    let answer = std::sync::Mutex::new(String::new());
    let response = provider
        .complete_stream_scoped_with_cancel(
            None,
            &request,
            &|chunk| {
                let mut accumulated = answer.lock().unwrap_or_else(PoisonError::into_inner);
                if chunk.reset {
                    accumulated.clear();
                    if let Some(sink) = sink.as_ref() {
                        sink.on_delta("", true);
                    }
                }
                if let Some(delta) = chunk.delta_text {
                    if delta.is_empty() {
                        return;
                    }
                    accumulated.push_str(&delta);
                    if let Some(sink) = sink.as_ref() {
                        sink.on_delta(&delta, false);
                    }
                }
            },
            cancel.cancelled(),
        )
        .await;
    let response = match response {
        Ok(response) => response,
        // The wrapper closed the trace span with `TraceOutcome::Cancelled`
        // before returning this; the side view should disappear silently.
        Err(LlmError::Cancelled) => return Ok(None),
        Err(error) => {
            return Err(SessionServiceError::CoreRun {
                message: format!("failed to answer /btw: {error}"),
            });
        }
    };

    let mut answer = answer.into_inner().unwrap_or_else(PoisonError::into_inner);
    if answer.trim().is_empty() {
        if let Some(text) = response.message.text {
            answer = text;
        }
    }
    if answer.trim().is_empty() {
        return Err(SessionServiceError::CoreRun {
            message: "the model returned an empty /btw answer".to_string(),
        });
    }
    Ok(Some(BtwAnswer { answer }))
}
