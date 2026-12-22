use std::time::Duration;

use super::*;

#[test]
fn grace_period_is_the_sum_of_the_cleanup_budgets() {
    assert_eq!(interrupt_grace(), Duration::from_secs(52));
}

#[tokio::test]
async fn cancelled_parks_until_the_first_delivery_which_every_clone_sees() {
    let interrupt = CliInterrupt::new();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), interrupt.cancelled())
            .await
            .is_err(),
        "an idle handle must not resolve on its own"
    );
    let clone = interrupt.clone();
    interrupt.trigger(InterruptKind::Interrupt);
    interrupt.trigger(InterruptKind::Terminate);
    assert!(matches!(clone.cancelled().await, InterruptKind::Interrupt));
}
