use super::*;

#[tokio::test]
async fn run_returns_the_phase_output_when_nothing_interrupts() {
    assert!(TaskDeadline::new(0).is_err());
    assert!(TaskDeadline::new(DEFAULT_TASK_TIMEOUT_SECS).is_ok());
    let deadline = TaskDeadline::new(60).unwrap();
    let interrupt = CliInterrupt::new();
    assert!(matches!(
        deadline.run(&interrupt, async { 42 }).await,
        Ok(42)
    ));
}

#[tokio::test(start_paused = true)]
async fn run_aborts_with_deadline_once_the_budget_elapsed() {
    let deadline = TaskDeadline::new(1).unwrap();
    let interrupt = CliInterrupt::new();
    // Elapsed while the phase runs.
    let abort = deadline
        .run(&interrupt, std::future::pending::<()>())
        .await
        .unwrap_err();
    assert!(matches!(abort, RunAbort::Deadline(_)));
    assert_eq!(
        abort.message(),
        "CLI task deadline exceeded after 1 seconds"
    );
    // Elapsed before the next phase starts.
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(matches!(
        deadline.run(&interrupt, async { 42 }).await,
        Err(RunAbort::Deadline(_))
    ));
}

#[tokio::test]
async fn an_interrupt_aborts_with_its_kind_and_wins_over_a_ready_phase() {
    for (kind, label) in [
        (InterruptKind::Interrupt, "SIGINT"),
        (InterruptKind::Terminate, "SIGTERM"),
    ] {
        let deadline = TaskDeadline::new(60).unwrap();
        let interrupt = CliInterrupt::new();
        interrupt.trigger(kind);
        for abort in [
            deadline
                .run(&interrupt, std::future::pending::<()>())
                .await
                .unwrap_err(),
            deadline.run(&interrupt, async { 42 }).await.unwrap_err(),
        ] {
            assert!(matches!(abort, RunAbort::Interrupted(_, _)), "{label}");
            assert!(abort.message().contains(label), "{label}");
            assert_eq!(
                abort.interrupt_kind().map(InterruptKind::label),
                Some(label),
                "{label}"
            );
        }
    }
}

#[test]
fn close_errors_append_without_changing_the_variant() {
    for (abort, message) in [
        (
            RunAbort::Deadline("deadline".into()),
            "deadline; close failed",
        ),
        (
            RunAbort::Interrupted(InterruptKind::Terminate, "interrupted".into()),
            "interrupted; close failed",
        ),
        (RunAbort::Error("boom".into()), "boom; close failed"),
    ] {
        let variant = std::mem::discriminant(&abort);
        let abort = abort.with_close_error("close failed".into());
        assert_eq!(std::mem::discriminant(&abort), variant);
        assert_eq!(abort.message(), message);
    }
}
