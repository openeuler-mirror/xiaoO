//! SIGINT/SIGTERM handling for `xiaoo --cli run`: the first signal cancels the
//! run through the cleanup path an expired deadline takes; a second signal — or
//! the grace period elapsing — force-exits after reaping owned process groups.
use std::sync::{Arc, OnceLock};

use tokio_util::sync::CancellationToken;

use super::deadline::interrupt_grace;
use super::entry::emit_json_error;
use crate::signal_watch::{exit_after_reap, InterruptKind, InterruptListeners};

#[derive(Clone)]
pub(super) struct CliInterrupt {
    token: CancellationToken,
    kind: Arc<OnceLock<InterruptKind>>,
}

impl CliInterrupt {
    /// A handle without signal listeners; the caller drives it through
    /// [`CliInterrupt::trigger`].
    pub(super) fn new() -> Self {
        Self {
            token: CancellationToken::new(),
            kind: Arc::new(OnceLock::new()),
        }
    }

    /// Install the process-wide listeners and return the handle the run phases
    /// select on; `is_json` makes the forced exit emit the `error` event too.
    /// `tokio::signal` handlers are never unregistered, so this belongs to the
    /// `run` subcommand only.
    pub(super) fn spawn(is_json: bool) -> Self {
        let interrupt = Self::new();
        spawn_watchdog(interrupt.clone(), is_json);
        interrupt
    }

    /// Deliver one interrupt: record its kind (first delivery wins) and cancel.
    pub(super) fn trigger(&self, kind: InterruptKind) {
        let _ = self.kind.set(kind);
        self.token.cancel();
    }

    /// Resolve once an interrupt arrived, with the kind that triggered it.
    pub(super) async fn cancelled(&self) -> InterruptKind {
        self.token.cancelled().await;
        self.kind.get().copied().unwrap_or(InterruptKind::Interrupt)
    }
}

fn spawn_watchdog(interrupt: CliInterrupt, is_json: bool) {
    tokio::spawn(async move {
        let mut listeners = InterruptListeners::install();
        let first = listeners.next().await;
        eprintln!("xiaoo: {} received; cancelling the run", first.label());
        interrupt.trigger(first);

        // A second signal or an overrun grace must not wait for the graceful
        // path, which owns teardown and exits on its own.
        let grace = interrupt_grace();
        let forced_by = tokio::select! {
            second = listeners.next() => second,
            _ = tokio::time::sleep(grace) => first,
        };
        let message = format!(
            "{} received again or graceful shutdown did not finish within {} seconds; exiting now",
            forced_by.label(),
            grace.as_secs()
        );
        eprintln!("xiaoo: {message}");
        if is_json {
            emit_json_error(&message);
        }
        exit_after_reap(forced_by);
    });
}

#[cfg(test)]
#[path = "../../../../tests/unit/endside/cli/interrupt_test.rs"]
mod tests;
