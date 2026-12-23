//! Shared retry policy for streaming and non-streaming LLM calls.
use crate::error::{begin_model_attempt, record_model_timeout};
use crate::LlmError;
use agent_types::common::error_log::{append_error_log_block, error_log_path};
use futures::{Stream, StreamExt};
use rand::Rng;
use std::cell::Cell;
use std::future::Future;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::Duration;

/// Wall-clock budget for a single non-streaming attempt. The slowest observed
/// gateway returns trivial completions in ~20-23s and real sessions carry a
/// much larger prompt, so a small fixed value times out spuriously; 180s still
/// bounds a hung upstream.
pub(crate) const REQUEST_TOTAL_BUDGET: Duration = Duration::from_secs(180);

/// Wall-clock budget across all attempts of one foreground non-streaming
/// call: two full-length attempts. Kept well below the CLI task deadline
/// (12h by default) so one hung call cannot consume the whole turn budget.
pub(crate) const REQUEST_OVERALL_BUDGET: Duration = Duration::from_secs(360);

/// Retry allowance for an off-path streaming call (context compaction): exactly
/// two attempts, no overall budget.
pub(crate) const OFF_PATH_STREAM_MAX_RETRIES: u32 = 1;

/// Allow a second quota window if the first retry is still rate-limited.
/// Off-path calls have no overall deadline, so keep this allowance small.
const OFF_PATH_STREAM_RATE_LIMIT_RETRIES: u32 = 2;

/// Default per-attempt timeout for an off-path streaming call. This outer
/// budget starts before the provider's read deadlines and covers the whole
/// attempt, so it must stay above the streaming read deadlines (300s by
/// default) for a stalled read to be attributed to its own deadline and logged
/// as `llm_stream_timeout`. Raise it together with `XIAOO_LLM_STREAM_*`.
pub(crate) const OFF_PATH_STREAM_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(600);

/// Sanity ceiling (24h) for a caller-supplied off-path per-attempt budget.
pub(crate) const OFF_PATH_STREAM_ATTEMPT_TIMEOUT_MAX: Duration = Duration::from_secs(86_400);

/// TCP/TLS connect budget. Connect is fast and never the bottleneck.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// Defaults when the env knobs below are unset or unparsable.
const DEFAULT_STREAM_DEADLINE_SECS: u64 = 300;
const DEFAULT_STREAM_MAX_RETRIES: u32 = 3;

/// Streams have no overall budget, so an unbounded retry count would loop forever.
const MAX_STREAM_RETRIES_CAP: u32 = 10;

/// Ceiling for a phase disabled with `0`: "unbounded" must not mean "forever".
const DISABLED_DEADLINE_CEILING: Duration = Duration::from_secs(3600);

/// Error bodies are small: `min(first-chunk, 60s)`, and 60s when the knob is off.
const ERROR_BODY_CEILING: Duration = Duration::from_secs(60);

/// Env deadline: `0` disables it (the read site applies a ceiling), an
/// unparsable value keeps the default and warns.
fn env_deadline(key: &str, default_secs: u64) -> Option<Duration> {
    let default = Some(Duration::from_secs(default_secs));
    let Ok(raw) = std::env::var(key) else {
        return default;
    };
    match raw.trim().parse::<u64>() {
        Ok(0) => None,
        Ok(secs) => Some(Duration::from_secs(secs)),
        Err(_) => {
            tracing::warn!(
                key,
                value = %raw,
                default_secs,
                "unparsable streaming deadline; falling back to the default"
            );
            default
        }
    }
}

/// Time-to-first-byte for the response head (connection/TLS included) and,
/// separately, for the first body chunk: prefill is slow even for tiny prompts.
///
/// Override: `XIAOO_LLM_STREAM_FIRST_CHUNK_TIMEOUT_SECS`.
static STREAM_FIRST_CHUNK_TIMEOUT: LazyLock<Option<Duration>> = LazyLock::new(|| {
    env_deadline(
        "XIAOO_LLM_STREAM_FIRST_CHUNK_TIMEOUT_SECS",
        DEFAULT_STREAM_DEADLINE_SECS,
    )
});

/// Idle gap once body data flows; any non-empty chunk (SSE pings included) resets it.
///
/// Override: `XIAOO_LLM_STREAM_IDLE_TIMEOUT_SECS`.
static STREAM_IDLE_TIMEOUT: LazyLock<Option<Duration>> = LazyLock::new(|| {
    env_deadline(
        "XIAOO_LLM_STREAM_IDLE_TIMEOUT_SECS",
        DEFAULT_STREAM_DEADLINE_SECS,
    )
});

pub(crate) const MAX_NON_STREAM_RETRIES: u32 = 5;

/// Env-driven transport retries after the initial streaming attempt.
///
/// Override: `XIAOO_LLM_STREAM_MAX_RETRIES` (`0` = single attempt).
static MAX_STREAM_RETRIES: LazyLock<u32> = LazyLock::new(|| {
    let Ok(raw) = std::env::var("XIAOO_LLM_STREAM_MAX_RETRIES") else {
        return DEFAULT_STREAM_MAX_RETRIES;
    };
    match raw.trim().parse::<u32>() {
        Ok(value) => value,
        Err(_) => {
            tracing::warn!(
                value = %raw,
                default = DEFAULT_STREAM_MAX_RETRIES,
                "unparsable retry count; falling back to the default"
            );
            DEFAULT_STREAM_MAX_RETRIES
        }
    }
});

/// Backoff before a retry that carries no usable `Retry-After` hint; doubled
/// per attempt and capped at [`MAX_RETRY_BACKOFF`] so a flapping upstream is
/// not hammered. Rate-limited responses do NOT use this cap — see
/// [`RATE_LIMITED_BACKOFF_CAP`].
const RETRY_BACKOFF_BASE: Duration = Duration::from_millis(200);
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(5);

/// Cap for a server-provided `Retry-After` hint. Rate-limit windows run far
/// longer than the 5s transport-error cap, so `RateLimited` gets its own
/// ceiling; the cap still protects callers from a misbehaving gateway that
/// hints at eternity. Hint parsing clamps to this same bound (see
/// `crate::error::parse_retry_after_value`) so user-visible errors and hook
/// payloads never advertise a wait the policy would not honor.
pub(crate) const RATE_LIMITED_BACKOFF_CAP: Duration = Duration::from_secs(120);

/// Streaming-only retry allowance for `RateLimited`. Waiting out the quota
/// window usually succeeds on the next attempt, so streams (which have no
/// overall budget) may wait more often for a rate limit than for transport
/// errors — but finitely often, so a permanently exhausted quota cannot
/// stall a stream indefinitely.
const MAX_STREAM_RATE_LIMIT_RETRIES: u32 = 5;

fn is_retryable(error: &LlmError) -> bool {
    matches!(
        error,
        LlmError::Timeout
            | LlmError::HttpError(_)
            | LlmError::IoError(_)
            | LlmError::StreamError { .. }
            | LlmError::RateLimited { .. }
    ) || matches!(error, LlmError::ApiError(_))
        && crate::url_fallback::is_retryable_network_error(error)
}

/// ±20% jitter for transport-error backoffs: lanes that fail together would
/// otherwise wake in lockstep and re-crush a still-recovering upstream
/// (thundering herd), so wake-up moments are spread around the backoff.
fn jittered(base: Duration) -> Duration {
    let factor = rand::thread_rng().gen_range(0.8f64..1.2f64);
    base.mul_f64(factor)
}

/// Backward-only jitter for rate-limit waits: waking before the server's
/// `Retry-After` hint lands inside the quota window and burns one of the few
/// [`MAX_STREAM_RATE_LIMIT_RETRIES`] allowances, so wake-ups spread into
/// [base, 1.2·base) — still staggered enough to break the same herd.
fn rate_limit_jittered(base: Duration) -> Duration {
    let factor = rand::thread_rng().gen_range(1.0f64..1.2f64);
    base.mul_f64(factor)
}

/// Pause before retry `attempt` (0-based). A rate-limited upstream supplies a
/// `Retry-After` hint that supersedes the exponential floor; the hint is
/// capped at [`RATE_LIMITED_BACKOFF_CAP`] rather than [`MAX_RETRY_BACKOFF`]
/// because quota windows (30-60s) far outlast the transport-error ceiling.
/// The error layer substitutes its quota-window default for a missing hint,
/// so a zero here only arises from a hand-built error and falls through to
/// the exponential floor.
fn retry_backoff(error: &LlmError, attempt: u32) -> Duration {
    let exponential = RETRY_BACKOFF_BASE
        .saturating_mul(1u32 << attempt.min(5))
        .min(MAX_RETRY_BACKOFF);
    match error {
        LlmError::RateLimited { retry_after_ms, .. } => rate_limit_jittered(
            Duration::from_millis(*retry_after_ms)
                .max(exponential)
                .min(RATE_LIMITED_BACKOFF_CAP),
        ),
        _ => jittered(exponential),
    }
}

/// Which env knobs an exhausted-timeout message may advertise.
#[derive(Clone, Copy, Debug)]
pub(crate) enum TimeoutHint {
    None,
    /// `Some(n)` only when `XIAOO_LLM_STREAM_MAX_RETRIES` governs the chain:
    /// the ACP transport policy supplies its own.
    Stream {
        env_retries: Option<u32>,
    },
    /// An off-path chain: only a read deadline that fired inside an attempt may
    /// advertise the stream-read knobs.
    OffPath,
}

/// Which streaming read ran out its deadline.
#[derive(Clone, Copy, Debug)]
pub(crate) enum StreamTimeoutPhase {
    /// Connection + TLS + response head.
    ResponseHead,
    /// First body chunk.
    FirstBody,
    /// Gap between two body chunks once data is flowing.
    StreamIdle,
    /// Error / protocol-mismatch body of a non-success response.
    ErrorBody,
}

impl StreamTimeoutPhase {
    fn log_name(self) -> &'static str {
        match self {
            Self::ResponseHead => "response_head",
            Self::FirstBody => "first_body",
            Self::StreamIdle => "stream_idle",
            Self::ErrorBody => "error_body",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::ResponseHead => "response head",
            Self::FirstBody => "first token",
            Self::StreamIdle => "chunk gap",
            Self::ErrorBody => "error body",
        }
    }

    /// The governing knob: an error body reads under the first-chunk budget.
    fn env_name(self) -> &'static str {
        match self {
            Self::StreamIdle => "XIAOO_LLM_STREAM_IDLE_TIMEOUT_SECS",
            _ => "XIAOO_LLM_STREAM_FIRST_CHUNK_TIMEOUT_SECS",
        }
    }

    /// The configured deadline, `None` when the operator disabled it with `0`.
    fn configured(self, deadlines: StreamDeadlines) -> Option<Duration> {
        match self {
            Self::StreamIdle => deadlines.idle,
            _ => deadlines.first_chunk,
        }
    }

    /// The deadline that actually bounds this read: an error body never exceeds
    /// [`ERROR_BODY_CEILING`], a disabled phase falls back to a safety ceiling.
    fn effective(self, deadlines: StreamDeadlines) -> Duration {
        let configured = self.configured(deadlines);
        if matches!(self, Self::ErrorBody) {
            configured.map_or(ERROR_BODY_CEILING, |d| d.min(ERROR_BODY_CEILING))
        } else {
            configured.unwrap_or(DISABLED_DEADLINE_CEILING)
        }
    }
}

/// The running attempt's last streaming timeout: the retry loop only sees
/// `LlmError::Timeout`, so these travel out of band in a task-local.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StreamTimeoutEvidence {
    /// Whether the `llm_stream_timeout` block reached the disk.
    pub(crate) block_logged: bool,
    pub(crate) phase: Option<StreamTimeoutPhase>,
    pub(crate) deadlines: Option<StreamDeadlines>,
}

tokio::task_local! {
    static STREAM_TIMEOUT_EVIDENCE: Cell<StreamTimeoutEvidence>;
    /// 0-based attempt index, for the error.log block.
    static STREAM_ATTEMPT: Cell<u32>;
}

/// The env retries a hint may name; `None` when no knob of this chain governs
/// the failure.
fn advertised_env_retries(
    error: &LlmError,
    hint: TimeoutHint,
    evidence: StreamTimeoutEvidence,
) -> Option<Option<u32>> {
    if !error.is_timeout() {
        return None;
    }
    match hint {
        TimeoutHint::Stream { env_retries } => Some(env_retries),
        TimeoutHint::OffPath if evidence.phase.is_some() => Some(None),
        TimeoutHint::OffPath | TimeoutHint::None => None,
    }
}

/// Message for a `RetryExhausted` chain: the hint leads (the TUI keeps only the
/// first line) for a stream timeout, then the last error.
fn exhausted_message(
    error: &LlmError,
    hint: TimeoutHint,
    evidence: StreamTimeoutEvidence,
) -> String {
    match advertised_env_retries(error, hint, evidence) {
        Some(env_retries) => format!(
            "{}; last error: {error}",
            stream_timeout_hint(error, env_retries, evidence)
        ),
        None => error.to_string(),
    }
}

/// Hint budget under the TUI's 400-character first-line cut: 400 − 51 (outer
/// prefix) − 38 (`LLM request failed after 11 attempts: `) − 20 (`; last error: timeout`).
const HINT_MAX_CHARS: usize = 291;

/// Fallback when the read left no evidence, or the built hint would not
/// survive the TUI cut.
const GENERIC_STREAM_TIMEOUT_HINT: &str = "slow model/gateway: stream read timed out; raise \
     XIAOO_LLM_STREAM_FIRST_CHUNK_TIMEOUT_SECS or XIAOO_LLM_STREAM_IDLE_TIMEOUT_SECS";

/// One-line operator hint, built from the failing read's evidence — never from
/// the process-wide statics, which may belong to another caller.
fn stream_timeout_hint(
    error: &LlmError,
    env_retries: Option<u32>,
    evidence: StreamTimeoutEvidence,
) -> String {
    // Never point at a block that is not on disk.
    let log_knob = if evidence.block_logged && matches!(error, LlmError::Timeout) {
        "; phase in error.log (source=llm_stream_timeout)"
    } else {
        ""
    };
    let retry_knob = env_retries.map_or(String::new(), |retries| {
        format!(", or XIAOO_LLM_STREAM_MAX_RETRIES (now {retries})")
    });
    let knobs = format!("{retry_knob}{log_knob}");
    let detailed = match (evidence.phase, evidence.deadlines) {
        (Some(phase), Some(deadlines)) => {
            // A disabled knob and a capped phase each need their own wording.
            let advice = match phase.configured(deadlines) {
                Some(_) if matches!(phase, StreamTimeoutPhase::ErrorBody) => format!(
                    "{} ({}) is capped at {}s",
                    phase.env_name(),
                    phase.label(),
                    ERROR_BODY_CEILING.as_secs()
                ),
                Some(deadline) => {
                    format!("raise {} (now {}s)", phase.env_name(), deadline.as_secs())
                }
                None => format!(
                    "{} is off (ceiling {}s)",
                    phase.env_name(),
                    DISABLED_DEADLINE_CEILING.as_secs()
                ),
            };
            format!(
                "slow model/gateway: {} stalled at {}s; {advice}",
                phase.label(),
                phase.effective(deadlines).as_secs(),
            )
        }
        _ => GENERIC_STREAM_TIMEOUT_HINT.to_string(),
    };
    let detailed = if detailed.len() + knobs.len() <= HINT_MAX_CHARS {
        detailed
    } else {
        GENERIC_STREAM_TIMEOUT_HINT.to_string()
    };
    format!("{detailed}{knobs}")
}

/// Append off the runtime worker (the write path blocks); failures only log.
async fn append_block(path: PathBuf, source: &'static str, body: String) -> bool {
    match tokio::task::spawn_blocking(move || append_error_log_block(&path, source, &body)).await {
        Ok(Ok(())) => true,
        Ok(Err(error)) => {
            tracing::error!("Failed to write {source} log: {error}");
            false
        }
        Err(error) => {
            tracing::error!("{source} log task failed: {error}");
            false
        }
    }
}

/// Hint for a chain that keeps the raw error: a bare "timeout" carries no guidance.
async fn log_stream_timeout_hint(
    error: &LlmError,
    hint: TimeoutHint,
    evidence: StreamTimeoutEvidence,
) {
    let Some(env_retries) = advertised_env_retries(error, hint, evidence) else {
        return;
    };
    let hint = stream_timeout_hint(error, env_retries, evidence);
    tracing::error!(
        error = %error,
        hint = %hint,
        "LLM stream timed out; the chain stopped without a retry"
    );
    let body = format!("[Basic Info]\nHint: {hint}\nError: {error}\n");
    append_block(error_log_path(), "llm_stream_timeout_hint", body).await;
}

/// Terminal error for a chain that stops retrying. A single attempt keeps the
/// raw error — the ACP error kind and the error-hook recovery gate both skip
/// `RetryExhausted` — and logs the hint instead.
async fn terminal_error(
    error: LlmError,
    attempts: u32,
    hint: TimeoutHint,
    evidence: StreamTimeoutEvidence,
    attempt_budget_exhausted: bool,
) -> LlmError {
    if attempts <= 1 {
        log_stream_timeout_hint(&error, hint, evidence).await;
        return error;
    }
    LlmError::RetryExhausted {
        attempts,
        message: exhausted_message(&error, hint, evidence),
        timed_out: error.is_timeout(),
        attempt_budget_exhausted,
    }
}

/// Append phase, effective deadline and bytes received to the error log: a
/// bare "timeout" loses all three.
async fn log_stream_timeout(
    phase: StreamTimeoutPhase,
    policy: &StreamReadPolicy,
    bytes_received: usize,
) {
    let attempt = STREAM_ATTEMPT
        .try_with(|slot| slot.get().saturating_add(1))
        .map_or_else(|_| "unknown".to_string(), |attempt| attempt.to_string());
    let body = format!(
        "[Basic Info]\nPhase: {}\nAttempt: {attempt}\nRequest ID: {}\nTimeout: {}s\nBytes Received: {bytes_received}\n",
        phase.log_name(),
        crate::error::current_request_id().as_deref().unwrap_or("-"),
        phase.effective(policy.deadlines).as_secs(),
    );
    // `None` resolves the shared error.log at write time, so `XIAOO_ERROR_LOG`
    // keeps redirecting production blocks.
    let path = policy.timeout_log.clone().unwrap_or_else(error_log_path);
    let written = append_block(path, "llm_stream_timeout", body).await;
    // No-op outside a scoped attempt, so the hint stays generic.
    let _ = STREAM_TIMEOUT_EVIDENCE.try_with(|slot| {
        slot.set(StreamTimeoutEvidence {
            block_logged: written,
            phase: Some(phase),
            deadlines: Some(policy.deadlines),
        })
    });
}

/// The independent knobs of one retry chain; `None` budgets are unbounded.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RetryPolicy {
    pub(crate) attempt_budget: Option<Duration>,
    pub(crate) overall_budget: Option<Duration>,
    /// Retries after the initial attempt, for transport-class errors.
    pub(crate) max_retries: u32,
    /// Retries after the initial attempt, for `RateLimited`.
    pub(crate) rate_limit_retries: u32,
    /// Optional ceiling on transport backoff after jitter.
    pub(crate) backoff_cap: Option<Duration>,
    pub(crate) timeout_hint: TimeoutHint,
}

impl RetryPolicy {
    /// Foreground non-streaming: per-attempt and overall budgets, no hint.
    pub(crate) fn non_streaming() -> Self {
        Self {
            attempt_budget: Some(REQUEST_TOTAL_BUDGET),
            overall_budget: Some(REQUEST_OVERALL_BUDGET),
            max_retries: MAX_NON_STREAM_RETRIES,
            rate_limit_retries: MAX_NON_STREAM_RETRIES,
            backoff_cap: None,
            timeout_hint: TimeoutHint::None,
        }
    }

    /// Off-path streaming (compaction): two attempts under a caller-supplied
    /// per-attempt budget, capped transport backoff. Rate limits may wait out
    /// a second quota window.
    pub(crate) fn off_path_stream(attempt_timeout: Duration) -> Self {
        Self {
            attempt_budget: Some(attempt_timeout),
            overall_budget: None,
            max_retries: OFF_PATH_STREAM_MAX_RETRIES,
            rate_limit_retries: OFF_PATH_STREAM_RATE_LIMIT_RETRIES,
            backoff_cap: Some(MAX_RETRY_BACKOFF),
            timeout_hint: TimeoutHint::OffPath,
        }
    }
}

/// Retry allowance of one streaming chain; both counts are capped at
/// [`MAX_STREAM_RETRIES_CAP`] inside [`run_stream_with_policy`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct StreamRetries {
    /// Transport retries after the initial attempt.
    pub(crate) transport: u32,
    /// `RateLimited` retries after the initial attempt.
    pub(crate) rate_limited: u32,
}

/// Initial attempt plus [`MAX_NON_STREAM_RETRIES`], each attempt bounded by
/// [`REQUEST_TOTAL_BUDGET`] and the whole loop by [`REQUEST_OVERALL_BUDGET`].
pub(crate) async fn run<T, F, Fut>(call: F) -> Result<T, LlmError>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<T, LlmError>>,
{
    run_with_budget(call, RetryPolicy::non_streaming(), || true).await
}

/// Off-path variant of [`run_stream`]: two attempts under a caller-supplied
/// per-attempt budget with capped transport backoff. Rate limits can extend
/// the wait beyond that transport budget.
pub(crate) async fn run_stream_background<T, F, Fut>(
    call: F,
    attempt_timeout: Duration,
) -> Result<T, LlmError>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<T, LlmError>>,
{
    run_with_budget(call, RetryPolicy::off_path_stream(attempt_timeout), || true).await
}

/// Streaming has no wrapper-level duration cap. Providers enforce response
/// and idle deadlines at their actual I/O boundary, including across spawned
/// tasks and raw provider calls. Parsed chunks alone cannot measure liveness:
/// transport heartbeats and partial frames may not produce callback events.
/// Retries are capped at [`MAX_STREAM_RETRIES`]; rate-limited attempts draw
/// from the larger [`MAX_STREAM_RATE_LIMIT_RETRIES`] allowance because
/// waiting out the quota window usually succeeds on the next attempt.
pub(crate) async fn run_stream<T, F, Fut>(call: F) -> Result<T, LlmError>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<T, LlmError>>,
{
    run_stream_with_retry_guard(call, || true).await
}

pub(crate) async fn run_stream_with_retry_guard<T, F, Fut>(
    call: F,
    can_retry: impl Fn() -> bool,
) -> Result<T, LlmError>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<T, LlmError>>,
{
    let transport = (*MAX_STREAM_RETRIES).min(MAX_STREAM_RETRIES_CAP);
    run_stream_with_policy(
        call,
        can_retry,
        StreamRetries {
            transport,
            rate_limited: MAX_STREAM_RATE_LIMIT_RETRIES,
        },
        TimeoutHint::Stream {
            env_retries: Some(transport),
        },
    )
    .await
}

/// Streaming retry loop with an explicit allowance and hint; the single place
/// that clamps both counts.
pub(crate) async fn run_stream_with_policy<T, F, Fut>(
    call: F,
    can_retry: impl Fn() -> bool,
    retries: StreamRetries,
    timeout_hint: TimeoutHint,
) -> Result<T, LlmError>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<T, LlmError>>,
{
    static RETRY_CAP_WARNED: std::sync::Once = std::sync::Once::new();
    let clamp = |requested: u32| {
        if requested > MAX_STREAM_RETRIES_CAP {
            RETRY_CAP_WARNED.call_once(|| {
                tracing::warn!(
                    requested,
                    cap = MAX_STREAM_RETRIES_CAP,
                    "streaming retry count above the cap; it will be clamped"
                );
            });
        }
        requested.min(MAX_STREAM_RETRIES_CAP)
    };
    run_with_budget(
        call,
        RetryPolicy {
            attempt_budget: None,
            overall_budget: None,
            max_retries: clamp(retries.transport),
            rate_limit_retries: clamp(retries.rate_limited),
            backoff_cap: None,
            timeout_hint,
        },
        can_retry,
    )
    .await
}

/// Shared retry loop.
pub(crate) async fn run_with_budget<T, F, Fut>(
    mut call: F,
    policy: RetryPolicy,
    can_retry: impl Fn() -> bool,
) -> Result<T, LlmError>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<T, LlmError>>,
{
    let overall_deadline = policy
        .overall_budget
        .map(|budget| tokio::time::Instant::now() + budget);
    let mut attempt: u32 = 0;
    loop {
        let remaining = overall_deadline
            .map(|deadline| deadline.saturating_duration_since(tokio::time::Instant::now()));
        if remaining.is_some_and(|remaining| remaining.is_zero()) {
            record_model_timeout();
            if attempt == 0 {
                return Err(LlmError::Timeout);
            }
            return Err(LlmError::RetryExhausted {
                attempts: attempt,
                message: "request budget exhausted before the next attempt".to_string(),
                timed_out: false,
                attempt_budget_exhausted: false,
            });
        }
        // Keep each attempt inside what is left of the overall budget so one
        // slow attempt cannot overshoot the cap by a full attempt length.
        // The budget also covers any admission-gate queueing inside the
        // provider: the LLM gate sits under `LlmProviderWrapper`'s retry loop,
        // so a saturated gate can surface as `Timeout` even though the gateway
        // never received the request. The gate logs throttling separately;
        // see `crate::rate_limit`.
        let (budget, budget_is_attempt) = match (policy.attempt_budget, remaining) {
            (Some(attempt), Some(remaining)) => {
                (Some(attempt.min(remaining)), attempt <= remaining)
            }
            (Some(attempt), None) => (Some(attempt), true),
            (None, remaining) => (remaining, false),
        };
        begin_model_attempt();
        // Per-attempt evidence, scoped so a concurrent stream cannot overwrite it.
        let (outcome, evidence, attempt_budget_exhausted) = STREAM_ATTEMPT
            .scope(
                Cell::new(attempt),
                STREAM_TIMEOUT_EVIDENCE.scope(Cell::new(StreamTimeoutEvidence::default()), async {
                    let (result, budget_exhausted) = match budget {
                        Some(budget) => match tokio::time::timeout(budget, call(attempt)).await {
                            Ok(result) => (result, false),
                            Err(_) => {
                                record_model_timeout();
                                (Err(LlmError::Timeout), budget_is_attempt)
                            }
                        },
                        None => (call(attempt).await, false),
                    };
                    (
                        result,
                        STREAM_TIMEOUT_EVIDENCE.with(|slot| slot.get()),
                        budget_exhausted,
                    )
                }),
            )
            .await;
        let error = match outcome {
            Ok(response) => return Ok(response),
            Err(error) => error,
        };
        if matches!(error, LlmError::Timeout) {
            record_model_timeout();
        }
        if !is_retryable(&error) || !can_retry() {
            // The kind stays raw here, so the tuning hint goes through the log.
            log_stream_timeout_hint(&error, policy.timeout_hint, evidence).await;
            return Err(error);
        }
        // Compare the shared attempt counter with the cap for the current error.
        // ACP supplies the same retry count for rate limits and transport errors.
        let (effective_max_retries, cap) = if matches!(error, LlmError::RateLimited { .. }) {
            // retry_backoff already caps the server hint before applying jitter.
            (policy.rate_limit_retries, None)
        } else {
            (policy.max_retries, policy.backoff_cap)
        };
        let backoff = retry_backoff(&error, attempt);
        let backoff = cap.map_or(backoff, |cap| backoff.min(cap));
        // Sleeping past the overall deadline cannot succeed: report the
        // failure now instead of stalling the caller for nothing.
        let out_of_budget = overall_deadline.is_some_and(|deadline| {
            backoff >= deadline.saturating_duration_since(tokio::time::Instant::now())
        });
        if attempt >= effective_max_retries || out_of_budget {
            return Err(terminal_error(
                error,
                attempt.saturating_add(1),
                policy.timeout_hint,
                evidence,
                attempt_budget_exhausted,
            )
            .await);
        }
        tracing::warn!(retry = attempt + 1, max_retries = effective_max_retries,
            backoff_ms = backoff.as_millis() as u64, error = %error,
            "LLM request failed; retrying");
        tokio::time::sleep(backoff).await;
        attempt += 1;
    }
}

/// Read deadlines for one streaming call; `None` disables a phase.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StreamDeadlines {
    pub(crate) first_chunk: Option<Duration>,
    pub(crate) idle: Option<Duration>,
}

/// Which deadlines bound a streaming read and where its timeout block lands.
#[derive(Clone, Debug)]
pub(crate) struct StreamReadPolicy {
    pub(crate) deadlines: StreamDeadlines,
    /// `None` = the shared error.log, resolved at write time.
    pub(crate) timeout_log: Option<PathBuf>,
}

impl StreamReadPolicy {
    /// The process-wide deadlines, read once from the environment.
    pub(crate) fn from_env() -> Self {
        Self {
            deadlines: StreamDeadlines {
                first_chunk: *STREAM_FIRST_CHUNK_TIMEOUT,
                idle: *STREAM_IDLE_TIMEOUT,
            },
            timeout_log: None,
        }
    }
}

/// Awaits `read` under `phase`'s deadline; `None` (after logging) when it elapses.
async fn read_within<T>(
    phase: StreamTimeoutPhase,
    policy: &StreamReadPolicy,
    bytes_received: usize,
    read: impl Future<Output = T>,
) -> Option<T> {
    let deadline = phase.effective(policy.deadlines);
    match tokio::time::timeout(deadline, read).await {
        Ok(value) => Some(value),
        Err(_) => {
            record_model_timeout();
            tracing::warn!(
                phase = phase.log_name(),
                bytes_received,
                timeout_secs = deadline.as_secs(),
                "LLM streaming read timed out"
            );
            log_stream_timeout(phase, policy, bytes_received).await;
            None
        }
    }
}

/// Sends a prepared streaming request and awaits the response head under the
/// first-chunk deadline, also protecting raw provider calls that bypass the
/// wrapper. The first body read starts its own budget in [`next_stream_chunk`].
pub(crate) async fn execute_stream_request<F>(
    client: &reqwest::Client,
    request: reqwest::Request,
    map_error: F,
) -> Result<reqwest::Response, LlmError>
where
    F: FnOnce(reqwest::Error) -> LlmError,
{
    let policy = StreamReadPolicy::from_env();
    match read_within(
        StreamTimeoutPhase::ResponseHead,
        &policy,
        0,
        client.execute(request),
    )
    .await
    {
        Some(result) => result.map_err(map_error),
        None => Err(LlmError::Timeout),
    }
}

/// Awaits the next body chunk under the process-wide [`StreamReadPolicy`],
/// returning the caller's own transport error untouched. Fires
/// [`LlmError::Timeout`] when the deadline elapses.
pub(crate) async fn next_stream_chunk<S, T, E>(
    stream: &mut S,
    bytes_received: usize,
) -> Result<Option<Result<T, E>>, LlmError>
where
    S: Stream<Item = Result<T, E>> + Unpin,
{
    next_stream_chunk_with(stream, bytes_received, StreamReadPolicy::from_env()).await
}

/// [`next_stream_chunk`] with a caller-supplied read policy, so tests depend on
/// neither the process-wide env knobs nor the shared error.log.
pub(crate) async fn next_stream_chunk_with<S, T, E>(
    stream: &mut S,
    bytes_received: usize,
    policy: StreamReadPolicy,
) -> Result<Option<Result<T, E>>, LlmError>
where
    S: Stream<Item = Result<T, E>> + Unpin,
{
    let phase = if bytes_received == 0 {
        StreamTimeoutPhase::FirstBody
    } else {
        StreamTimeoutPhase::StreamIdle
    };
    read_within(phase, &policy, bytes_received, stream.next())
        .await
        .ok_or(LlmError::Timeout)
}

/// Reads an error / protocol-mismatch body under the first-chunk budget, capped
/// at [`ERROR_BODY_CEILING`]. Read failures degrade to an empty body, a stalled
/// body to a retryable timeout.
pub(crate) async fn read_error_body_with_deadline(
    response: reqwest::Response,
) -> Result<String, LlmError> {
    let policy = StreamReadPolicy::from_env();
    read_within(StreamTimeoutPhase::ErrorBody, &policy, 0, response.text())
        .await
        .ok_or(LlmError::Timeout)
        .map(|result| result.unwrap_or_default())
}

#[cfg(test)]
#[path = "../../../tests/unit/llm-client/request_policy_test.rs"]
mod tests;
