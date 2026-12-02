use super::*;
use xiaoo_shared::gateway::controlled_limits::ControlledLimits;

#[tokio::test]
async fn maximum_delegation_timeouts_allow_callbacks_without_overflow() {
    let config: DelegationConfig = serde_json::from_value(serde_json::json!({
        "question_timeout_ms": u64::MAX,
        "permission_timeout_ms": u64::MAX,
        "operation_timeout_ms": u64::MAX,
        "bash_timeout_ms": u64::MAX,
        "grep_timeout_ms": u64::MAX,
    }))
    .unwrap();
    ControlledLimits::default().validate(&config).unwrap();

    for timeout in [
        config.question_timeout(),
        config.permission_timeout(),
        config.operation_timeout(),
        config.bash_timeout_ms.map(Duration::from_millis),
        config.grep_timeout_ms.map(Duration::from_millis),
    ] {
        assert_eq!(timeout, Some(Duration::from_millis(u64::MAX)));
        let end = deadline(timeout);
        wait_until(end, std::future::ready(())).await.unwrap();
        wait_until(callback_deadline(end), std::future::ready(()))
            .await
            .unwrap();
    }

    let overflow = Duration::MAX;
    assert!(deadline(Some(overflow)).is_none());
    let before = Instant::now();
    let callback = callback_deadline(deadline(Some(overflow))).unwrap();
    assert!(callback >= before + REQUEST_TIMEOUT);
    assert!(callback <= Instant::now() + REQUEST_TIMEOUT);
}
