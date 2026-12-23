//! CLI task deadline, interrupt-aware phases and bounded session shutdown.
use std::future::Future;
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use xiaoo_shared::gateway::{
    AppTurnRequest, AppTurnResult, SessionControlPlane, SessionService, SessionServiceError,
};

use super::interrupt::CliInterrupt;
use crate::signal_watch::{InterruptKind, PROCESS_GROUP_REAP_BUDGET};
use xiaoo_shared::backend::reap_process_groups_within;

/// Overall budget for one `run`: 12 hours. Long tasks routinely outlive ten
/// minutes and an early expiry cancels the turn, kills its tool process groups
/// and closes the session, so this only bounds a genuinely stuck run.
pub(super) const DEFAULT_TASK_TIMEOUT_SECS: u64 = 43_200;
pub(super) const SESSION_CLOSE_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const CANCEL_RPC_TIMEOUT: Duration = Duration::from_secs(5);
/// Attach-mode lease release budget on every exit path.
pub(super) const DETACH_RPC_TIMEOUT: Duration = Duration::from_secs(5);
/// Local MCP memory-automation shutdown budget on every exit path.
pub(super) const MCP_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the graceful interrupt path may take before the watchdog
/// force-exits: the cleanup budgets it has to cover plus 2s of slack, so
/// raising any of them cannot silently truncate the others.
pub(super) fn interrupt_grace() -> Duration {
    SESSION_CLOSE_TIMEOUT
        + CANCEL_RPC_TIMEOUT
        + DETACH_RPC_TIMEOUT
        + MCP_CLOSE_TIMEOUT
        + PROCESS_GROUP_REAP_BUDGET
        + Duration::from_secs(2)
}

/// Why a phase stopped: the overall budget elapsed, an interrupt arrived, or
/// the phase itself failed. An interrupt keeps its kind so the exit path can
/// die by that same signal once cleanup finished.
pub(super) enum RunAbort {
    Deadline(String),
    Interrupted(InterruptKind, String),
    Error(String),
}

impl RunAbort {
    pub(super) fn message(&self) -> &str {
        match self {
            Self::Deadline(message) | Self::Error(message) => message,
            Self::Interrupted(_, message) => message,
        }
    }

    /// The signal that aborted the phase, if any.
    pub(super) fn interrupt_kind(&self) -> Option<InterruptKind> {
        match self {
            Self::Interrupted(kind, _) => Some(*kind),
            Self::Deadline(_) | Self::Error(_) => None,
        }
    }

    /// Append a shutdown failure, keeping the variant.
    pub(super) fn with_close_error(self, close_error: String) -> Self {
        match self {
            Self::Deadline(message) => Self::Deadline(format!("{message}; {close_error}")),
            Self::Error(message) => Self::Error(format!("{message}; {close_error}")),
            Self::Interrupted(kind, message) => {
                Self::Interrupted(kind, format!("{message}; {close_error}"))
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct TaskDeadline {
    expires_at: Instant,
    timeout_secs: u64,
}

impl TaskDeadline {
    pub(super) fn new(timeout_secs: u64) -> Result<Self, String> {
        if timeout_secs == 0 {
            return Err("--timeout must be greater than zero".into());
        }
        let expires_at = Instant::now()
            .checked_add(Duration::from_secs(timeout_secs))
            .ok_or_else(|| "--timeout is too large".to_string())?;
        Ok(Self {
            expires_at,
            timeout_secs,
        })
    }

    pub(super) fn timeout_message(self) -> String {
        format!(
            "CLI task deadline exceeded after {} seconds",
            self.timeout_secs
        )
    }

    /// Run one phase under the overall budget, aborting early on an interrupt.
    pub(super) async fn run<F: Future>(
        self,
        interrupt: &CliInterrupt,
        future: F,
    ) -> Result<F::Output, RunAbort> {
        // Do not start another phase once the overall budget has expired.
        if Instant::now() >= self.expires_at {
            return Err(RunAbort::Deadline(self.timeout_message()));
        }
        tokio::select! {
            biased;
            kind = interrupt.cancelled() => Err(RunAbort::Interrupted(
                kind,
                format!("interrupted by {}; turn cancelled and session closed", kind.label()),
            )),
            result = tokio::time::timeout_at(self.expires_at, future) => {
                result.map_err(|_| RunAbort::Deadline(self.timeout_message()))
            }
        }
    }
}

pub(super) async fn run_local_turn(
    deadline: TaskDeadline,
    interrupt: &CliInterrupt,
    service: &dyn SessionService,
    control: &dyn SessionControlPlane,
    request: AppTurnRequest,
    cancel: &CancellationToken,
) -> Result<AppTurnResult, RunAbort> {
    let session_id = request.session_id.clone();
    let result = match deadline.run(interrupt, service.run_turn(request)).await {
        Ok(result) => result.map_err(|error| RunAbort::Error(error.to_string())),
        Err(abort) => {
            // Dropping run_turn alone does not stop its session actor.
            cancel.cancel();
            // Shell tools finish before observing turn cancellation, so stop
            // CLI-owned process groups for session shutdown to drain. The kill
            // loop sleeps and holds a std mutex, so keep it off the workers.
            if let Err(error) = tokio::task::spawn_blocking(|| {
                reap_process_groups_within(PROCESS_GROUP_REAP_BUDGET)
            })
            .await
            {
                tracing::warn!(%error, "process-group reap task did not complete");
            }
            Err(abort)
        }
    };
    let close = match tokio::time::timeout(
        SESSION_CLOSE_TIMEOUT,
        control.force_close_session(&session_id),
    )
    .await
    {
        Ok(Ok(_)) | Ok(Err(SessionServiceError::SessionNotFound { .. })) => Ok(()),
        Ok(Err(error)) => Err(format!("failed to close session: {error}")),
        Err(_) => Err(format!(
            "session close timed out after {} seconds",
            SESSION_CLOSE_TIMEOUT.as_secs()
        )),
    };
    match (result, close) {
        (result, Ok(())) => result,
        (Err(abort), Err(close_error)) => Err(abort.with_close_error(close_error)),
        (Ok(_), Err(error)) => Err(RunAbort::Error(error)),
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/endside/cli/deadline_test.rs"]
mod tests;
