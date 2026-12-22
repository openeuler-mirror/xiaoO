use super::*;
use std::sync::atomic::{AtomicU32, Ordering};

/// Pinned deadlines plus a per-test log file; keep the `TempDir` alive.
fn read_policy(
    first_chunk: Option<Duration>,
    idle: Option<Duration>,
) -> (StreamReadPolicy, tempfile::TempDir) {
    let log_dir = tempfile::tempdir().unwrap();
    let policy = StreamReadPolicy {
        deadlines: StreamDeadlines { first_chunk, idle },
        timeout_log: Some(log_dir.path().join("error.log")),
    };
    (policy, log_dir)
}

/// Evidence of a logged idle stall, for the hint assertions below.
fn idle_evidence(block_logged: bool) -> StreamTimeoutEvidence {
    StreamTimeoutEvidence {
        block_logged,
        phase: Some(StreamTimeoutPhase::StreamIdle),
        deadlines: Some(StreamDeadlines {
            first_chunk: Some(Duration::from_secs(300)),
            idle: Some(Duration::from_secs(300)),
        }),
    }
}

#[tokio::test(start_paused = true)]
async fn hung_calls_stop_at_overall_budget() {
    let calls = AtomicU32::new(0);
    let start = tokio::time::Instant::now();
    let result: Result<(), _> = run(|_| {
        calls.fetch_add(1, Ordering::SeqCst);
        std::future::pending()
    })
    .await;
    // Each attempt burns the per-attempt budget, so the overall cap ends the
    // loop before MAX_NON_STREAM_RETRIES is reached.
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(start.elapsed(), REQUEST_OVERALL_BUDGET);
    assert!(matches!(
        result,
        Err(LlmError::RetryExhausted { attempts: 2, .. })
    ));
}
#[tokio::test]
async fn permanent_errors_and_cancellation_are_never_retried() {
    for error in [
        LlmError::Cancelled,
        LlmError::AuthError {
            message: "bad key".into(),
        },
        LlmError::ContextLengthExceeded {
            message: "too long".into(),
        },
        LlmError::ApiError("HTTP 400: bad request".into()),
    ] {
        let calls = AtomicU32::new(0);
        let result: Result<(), _> = run(|_| {
            calls.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Err(error.clone()))
        })
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
#[test]
fn rate_limited_backoff_honors_retry_after_hint() {
    // Regression: the hint used to be clamped to MAX_RETRY_BACKOFF (5s), so
    // every retry landed inside the 30-60s punishment window and rate-limited
    // lanes died as RetryExhausted.
    let backoff = retry_backoff(
        &LlmError::RateLimited {
            retry_after_ms: 60_000,
            message: "busy".into(),
            response_status: None,
        },
        0,
    );
    // Backward-only jitter: the wait is at least the hint itself.
    assert!(backoff >= Duration::from_secs(60));
    assert!(backoff <= Duration::from_secs(72));
}

#[test]
fn rate_limited_backoff_caps_huge_retry_after_hint() {
    let backoff = retry_backoff(
        &LlmError::RateLimited {
            retry_after_ms: 600_000,
            message: "busy".into(),
            response_status: None,
        },
        0,
    );
    // RATE_LIMITED_BACKOFF_CAP (120s) plus backward-only jitter:
    // [120s, 144s).
    assert!(backoff >= Duration::from_secs(120));
    assert!(backoff <= Duration::from_secs(144));
}

#[test]
fn transport_backoff_keeps_max_retry_backoff_cap() {
    let backoff = retry_backoff(&LlmError::Timeout, 10);
    // The exponential floor saturates at MAX_RETRY_BACKOFF (5s) ± 20% jitter.
    assert!(backoff >= Duration::from_secs(4));
    assert!(backoff <= Duration::from_secs(6));
}

#[test]
fn backoff_jitter_spreads_and_stays_within_twenty_percent() {
    let base = Duration::from_secs(30);
    let mut distinct = std::collections::HashSet::new();
    for _ in 0..64 {
        let backoff = jittered(base);
        assert!(backoff >= Duration::from_secs(24));
        assert!(backoff <= Duration::from_secs(36));
        distinct.insert(backoff);
    }
    // Identical samples would wake every lane in the same instant — the
    // exact thundering herd the jitter exists to break.
    assert!(distinct.len() > 1);
}

#[tokio::test(start_paused = true)]
async fn raw_ping_chunks_keep_slow_body_reads_alive() {
    let (policy, _log) = read_policy(Some(Duration::from_secs(60)), Some(Duration::from_secs(60)));
    let started = tokio::time::Instant::now();
    let mut body = Box::pin(async_stream::stream! {
        tokio::time::sleep(Duration::from_secs(23)).await;
        yield Ok::<_, LlmError>(b": ping\n\n".to_vec());
        for _ in 0..3 {
            tokio::time::sleep(Duration::from_secs(25)).await;
            yield Ok(b": ping\n\n".to_vec());
        }
    });
    let mut received = 0;
    while let Some(chunk) = next_stream_chunk_with(&mut body, received, policy.clone())
        .await
        .unwrap()
    {
        received += chunk.unwrap().len();
    }
    assert!(received > 0);
    assert_eq!(started.elapsed(), Duration::from_secs(98));
}

#[tokio::test(start_paused = true)]
async fn stalled_body_reads_time_out_at_their_phase_deadline() {
    // Bytes already received, and the deadline of the phase governing the read.
    for (bytes_received, deadline) in [(0, 600), (10, 300)] {
        let (policy, _log) = read_policy(
            Some(Duration::from_secs(600)),
            Some(Duration::from_secs(300)),
        );
        let started = tokio::time::Instant::now();
        let mut body = futures::stream::pending::<Result<Vec<u8>, LlmError>>();
        assert!(matches!(
            next_stream_chunk_with(&mut body, bytes_received, policy).await,
            Err(LlmError::Timeout)
        ));
        assert_eq!(started.elapsed(), Duration::from_secs(deadline));
    }
}

#[tokio::test(start_paused = true)]
async fn stalled_transport_retries_at_most_three_times() {
    let (policy, _log) = read_policy(Some(Duration::from_secs(60)), Some(Duration::from_secs(30)));
    let calls = AtomicU32::new(0);
    let result: Result<(), _> = run_stream_with_policy(
        |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            let policy = policy.clone();
            async move {
                let mut body = futures::stream::pending::<Result<Vec<u8>, LlmError>>();
                next_stream_chunk_with(&mut body, 0, policy).await?;
                Ok(())
            }
        },
        || true,
        StreamRetries {
            transport: 3,
            rate_limited: MAX_STREAM_RATE_LIMIT_RETRIES,
        },
        TimeoutHint::Stream {
            env_retries: Some(3),
        },
    )
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    assert!(matches!(
        result,
        Err(LlmError::RetryExhausted { attempts: 4, .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn off_path_waits_out_each_retry_after_before_recovering() {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(reqwest::header::RETRY_AFTER, "60".parse().unwrap());
    let limited = crate::error::map_api_status_error(
        reqwest::StatusCode::TOO_MANY_REQUESTS,
        "busy",
        "",
        Some(&headers),
    );
    let mut attempts = Vec::new();
    let result = run_stream_background(
        |attempt| {
            attempts.push(tokio::time::Instant::now());
            std::future::ready(if attempt < 2 {
                Err(limited.clone())
            } else {
                Ok(())
            })
        },
        OFF_PATH_STREAM_ATTEMPT_TIMEOUT,
    )
    .await;
    result.unwrap();
    assert_eq!(attempts.len(), 3);
    for pair in attempts.windows(2) {
        let wait = pair[1] - pair[0];
        assert!((Duration::from_secs(60)..=Duration::from_secs(72)).contains(&wait));
    }
}

#[tokio::test(start_paused = true)]
async fn off_path_stops_after_two_rate_limit_retries() {
    let start = tokio::time::Instant::now();
    let result: Result<(), _> = run_stream_background(
        |_| async {
            Err(LlmError::RateLimited {
                retry_after_ms: 600_000,
                message: "overloaded".into(),
                response_status: Some(529),
            })
        },
        OFF_PATH_STREAM_ATTEMPT_TIMEOUT,
    )
    .await;
    assert!(matches!(
        result,
        Err(LlmError::RetryExhausted { attempts: 3, .. })
    ));
    // Two waits at the 120s hint ceiling, each with up to 20% jitter.
    assert!((Duration::from_secs(240)..=Duration::from_secs(288)).contains(&start.elapsed()));
}

#[tokio::test(start_paused = true)]
async fn off_path_transport_errors_get_one_short_retry() {
    for error in [
        LlmError::ApiError("HTTP 503 Service Unavailable".into()),
        LlmError::IoError("connection reset".into()),
    ] {
        let start = tokio::time::Instant::now();
        let result: Result<(), _> = run_stream_background(
            |_| std::future::ready(Err(error.clone())),
            OFF_PATH_STREAM_ATTEMPT_TIMEOUT,
        )
        .await;
        assert!(matches!(
            result,
            Err(LlmError::RetryExhausted { attempts: 2, .. })
        ));
        assert!(!start.elapsed().is_zero() && start.elapsed() <= Duration::from_secs(5));
    }
}

#[tokio::test(start_paused = true)]
async fn stream_rate_limited_retries_draw_their_own_allowance() {
    let calls = AtomicU32::new(0);
    let start = tokio::time::Instant::now();
    let result: Result<(), _> = run_stream(|_| {
        calls.fetch_add(1, Ordering::SeqCst);
        async {
            Err(LlmError::RateLimited {
                retry_after_ms: 60_000,
                message: "busy".into(),
                response_status: None,
            })
        }
    })
    .await;
    // One initial attempt plus the dedicated rate-limit allowance; the default
    // transport cap would have stopped at four calls.
    assert_eq!(calls.load(Ordering::SeqCst), 6);
    assert!(matches!(
        result,
        Err(LlmError::RetryExhausted { attempts: 6, .. })
    ));
    // Five backward-jittered 60s waits: [5 * 60s, 5 * 72s).
    let elapsed = start.elapsed();
    assert!(elapsed >= Duration::from_secs(300));
    assert!(elapsed <= Duration::from_secs(360));
}

#[tokio::test(start_paused = true)]
async fn stream_recovers_after_rate_limit_window() {
    let calls = AtomicU32::new(0);
    let start = tokio::time::Instant::now();
    let result: Result<u32, _> = run_stream(|attempt| {
        calls.fetch_add(1, Ordering::SeqCst);
        async move {
            if attempt == 0 {
                Err(LlmError::RateLimited {
                    retry_after_ms: 60_000,
                    message: "busy".into(),
                    response_status: None,
                })
            } else {
                Ok(attempt)
            }
        }
    })
    .await;
    assert_eq!(result.unwrap(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    // The retry never precedes the 60s window: backward-only jitter puts
    // the wait in [60s, 72s).
    let elapsed = start.elapsed();
    assert!(elapsed >= Duration::from_secs(60));
    assert!(elapsed <= Duration::from_secs(72));
}

#[tokio::test(start_paused = true)]
async fn non_stream_rate_limited_waits_stay_inside_overall_budget() {
    let start = tokio::time::Instant::now();
    let result: Result<(), _> = run(|_| async {
        Err(LlmError::RateLimited {
            retry_after_ms: 60_000,
            message: "busy".into(),
            response_status: None,
        })
    })
    .await;
    // With seconds-long rate-limit backoffs the overall budget — not the
    // attempt counter — is what bounds the non-streaming path.
    assert!(matches!(result, Err(LlmError::RetryExhausted { .. })));
    // Five backward-jittered 60s waits, each in [60s, 72s).
    let elapsed = start.elapsed();
    assert!(elapsed >= Duration::from_secs(300));
    assert!(elapsed < REQUEST_OVERALL_BUDGET);
}

#[test]
fn env_deadline_reads_the_process_env() {
    // A dedicated key: the real knobs are read once per process.
    const KEY: &str = "XIAOO_TEST_STREAM_DEADLINE_SECS";
    const DEFAULT: u64 = 600;

    temp_env::with_var_unset(KEY, || {
        assert_eq!(
            env_deadline(KEY, DEFAULT),
            Some(Duration::from_secs(DEFAULT))
        );
    });
    // Any value parsing to zero disables the deadline, a typo must not.
    for (raw, expected) in [
        ("120", Some(120)),
        ("  120  ", Some(120)),
        ("0", None),
        ("00", None),
        ("ten minutes", Some(DEFAULT)),
    ] {
        temp_env::with_var(KEY, Some(raw), || {
            assert_eq!(
                env_deadline(KEY, DEFAULT),
                expected.map(Duration::from_secs),
                "value {raw:?}"
            );
        });
    }
}

#[test]
fn exhausted_message_advertises_stream_knobs_only_for_stream_timeouts() {
    let hint = TimeoutHint::Stream {
        env_retries: Some(3),
    };
    let stream = exhausted_message(&LlmError::Timeout, hint, idle_evidence(true));
    for knob in [
        "XIAOO_LLM_STREAM_IDLE_TIMEOUT_SECS",
        "XIAOO_LLM_STREAM_MAX_RETRIES",
    ] {
        assert!(stream.contains(knob), "{stream}");
    }
    assert!(stream.contains("source=llm_stream_timeout"), "{stream}");
    // The TUI keeps only the first line, under a 400-character cut.
    assert!(!stream.contains('\n'), "{stream}");
    const TUI_MAX_SUMMARY_CHARS: usize = 400;
    const OUTER_PREFIX: &str = "core runtime execution failed: LLM provider error: ";
    let chain = LlmError::RetryExhausted {
        attempts: 11,
        message: stream.clone(),
        timed_out: true,
        attempt_budget_exhausted: false,
    }
    .to_string();
    assert!(
        chain.len() + OUTER_PREFIX.len() <= TUI_MAX_SUMMARY_CHARS,
        "{} chars: {chain}",
        chain.len() + OUTER_PREFIX.len()
    );

    // No block on disk means no pointer to it.
    let unlogged = exhausted_message(&LlmError::Timeout, hint, idle_evidence(false));
    assert!(!unlogged.contains("error.log"), "{unlogged}");
    // A timeout that arrived by another route never writes that block.
    let foreign = exhausted_message(
        &LlmError::HttpError("Request timeout: stalled".into()),
        hint,
        idle_evidence(true),
    );
    assert!(!foreign.contains("source=llm_stream_timeout"), "{foreign}");
    // The ACP policy owns the retry count, so the env knob does nothing.
    let acp = exhausted_message(
        &LlmError::Timeout,
        TimeoutHint::Stream { env_retries: None },
        idle_evidence(true),
    );
    assert!(!acp.contains("XIAOO_LLM_STREAM_MAX_RETRIES"), "{acp}");
    // Non-streaming paths own their guidance; a non-timeout has nothing to tune.
    assert_eq!(
        exhausted_message(&LlmError::Timeout, TimeoutHint::None, idle_evidence(true)),
        "timeout"
    );
    assert_eq!(
        exhausted_message(&LlmError::Cancelled, hint, idle_evidence(true)),
        "cancelled"
    );
}
