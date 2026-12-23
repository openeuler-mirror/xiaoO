//! Process-wide SIGINT/SIGTERM listening and force-exit, shared by the TUI
//! watchdog (`terminal_lifecycle`) and the CLI `run` watchdog (`cli::interrupt`).
use std::time::Duration;

use xiaoo_shared::backend::reap_process_groups_within;

/// Reap budget on an exit path, so a force-exit cannot outlive its grace period.
pub(crate) const PROCESS_GROUP_REAP_BUDGET: Duration = Duration::from_secs(5);

/// The interrupt kinds a watchdog can observe.
#[derive(Clone, Copy)]
pub(crate) enum InterruptKind {
    /// SIGINT (Ctrl+C); the only kind on non-unix platforms.
    Interrupt,
    /// SIGTERM (unix only).
    Terminate,
}

impl InterruptKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Interrupt => "SIGINT",
            Self::Terminate => "SIGTERM",
        }
    }

    /// Fallback status `128 + signum` when the signal cannot be re-delivered.
    pub(crate) fn exit_code(self) -> i32 {
        match self {
            Self::Interrupt => 130,
            Self::Terminate => 143,
        }
    }

    /// Die by re-delivering this signal with its default disposition, so a parent
    /// shell sees a signal death; cleanup must already be done, since that
    /// disposition skips `Drop`. Process-directed: a thread-directed `raise`
    /// could be swallowed by that thread's signal mask.
    pub(crate) fn die_by_signal(self) -> ! {
        #[cfg(unix)]
        {
            let signum = match self {
                Self::Interrupt => libc::SIGINT,
                Self::Terminate => libc::SIGTERM,
            };
            unsafe {
                libc::signal(signum, libc::SIG_DFL);
                libc::kill(libc::getpid(), signum);
            }
        }
        std::process::exit(self.exit_code())
    }
}

/// Persistent SIGINT/SIGTERM listeners; `tokio::signal` handlers are
/// process-wide and never unregistered, so install them once per process.
pub(crate) struct InterruptListeners {
    #[cfg(unix)]
    sigint: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    sigterm: Option<tokio::signal::unix::Signal>,
}

impl InterruptListeners {
    pub(crate) fn install() -> Self {
        Self {
            #[cfg(unix)]
            sigint: register_signal(tokio::signal::unix::SignalKind::interrupt(), "SIGINT"),
            #[cfg(unix)]
            sigterm: register_signal(tokio::signal::unix::SignalKind::terminate(), "SIGTERM"),
        }
    }

    /// Await the next delivery; cancel-safe, an unpolled one stays buffered.
    #[cfg(unix)]
    pub(crate) async fn next(&mut self) -> InterruptKind {
        tokio::select! {
            _ = recv(self.sigint.as_mut()) => InterruptKind::Interrupt,
            _ = recv(self.sigterm.as_mut()) => InterruptKind::Terminate,
        }
    }

    #[cfg(not(unix))]
    pub(crate) async fn next(&mut self) -> InterruptKind {
        match tokio::signal::ctrl_c().await {
            Ok(()) => InterruptKind::Interrupt,
            Err(error) => {
                tracing::warn!(%error, "failed to install the SIGINT handler");
                std::future::pending::<InterruptKind>().await
            }
        }
    }
}

/// Register one persistent listener; on failure [`recv`] parks forever, so the
/// OS default action still applies.
#[cfg(unix)]
fn register_signal(
    kind: tokio::signal::unix::SignalKind,
    name: &str,
) -> Option<tokio::signal::unix::Signal> {
    match tokio::signal::unix::signal(kind) {
        Ok(signal) => Some(signal),
        Err(error) => {
            tracing::warn!(%error, "failed to install the {name} handler");
            None
        }
    }
}

/// Await the next delivery of one listener; `None` (failed registration) parks
/// forever.
#[cfg(unix)]
async fn recv(signal: Option<&mut tokio::signal::unix::Signal>) {
    match signal {
        Some(signal) => {
            signal.recv().await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// Both `process::exit` and a signal death skip `Drop`, so reap owned process
/// groups before leaving.
pub(crate) fn exit_after_reap(which: InterruptKind) -> ! {
    reap_process_groups_within(PROCESS_GROUP_REAP_BUDGET);
    which.die_by_signal()
}
