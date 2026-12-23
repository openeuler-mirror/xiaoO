use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;

use crossterm::cursor::SetCursorStyle;
use crossterm::event::{DisableBracketedPaste, DisableMouseCapture};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, LeaveAlternateScreen};

pub(crate) use crate::signal_watch::InterruptKind;
use crate::signal_watch::{exit_after_reap, InterruptListeners};

/// Whether the TUI escape-sequence modes (alternate screen, mouse
/// tracking, bracketed paste) are active: gates the escape half of
/// [`restore_terminal`] so the sequences are emitted at most once — and
/// never for CLI/ACP panics, where they would inject garbage into normal
/// program output.
static TUI_ESCAPE_MODES_ACTIVE: AtomicBool = AtomicBool::new(false);

pub(crate) fn mark_escape_modes_active() {
    TUI_ESCAPE_MODES_ACTIVE.store(true, Ordering::SeqCst);
}

/// Restore the pre-TUI terminal state: escape modes first, raw mode last
/// (so the sequences are still consumed while the tty is non-canonical).
/// Idempotent and best-effort.
fn restore_terminal() {
    if TUI_ESCAPE_MODES_ACTIVE.swap(false, Ordering::SeqCst) {
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen,
            SetCursorStyle::DefaultUserShape
        );
    }
    let _ = disable_raw_mode();
}

/// RAII owner of the TUI terminal state: `Drop` restores on every path
/// out of `run_tui` — normal return, `?` early returns and panics.
pub(crate) struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

/// Install a process-wide panic hook that restores the terminal before
/// the default hook reports the panic. Main thread only: tokio swallows
/// panics in spawned tasks, where the TUI keeps running.
pub(crate) fn install_terminal_panic_hook() {
    let main_thread = std::thread::current().id();
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == main_thread {
            restore_terminal();
        }
        default_hook(info);
    }));
}

/// Whether the TUI event loop is currently polling for interrupts,
/// shared between `run_tui`, `App::run` and the watchdog: while it runs
/// the watchdog forwards SIGINT/SIGTERM to the loop; otherwise — startup,
/// the shutdown tail, a stall — it restores the terminal and forces the
/// exit itself.
#[derive(Clone)]
pub(crate) struct TuiSignalPhase(Arc<AtomicBool>);

impl TuiSignalPhase {
    pub(crate) fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    /// The event loop has begun consuming forwarded interrupts.
    pub(crate) fn enter_loop(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// The event loop has exited: flip the flag so the next interrupt
    /// force-quits instead of being forwarded, then re-arm ISIG so a
    /// keyboard Ctrl+C reaches the watchdog during the shutdown tail
    /// (flag first: re-arming while the watchdog still forwards would
    /// let Ctrl+C land in a channel nobody polls). Idempotent; `run_tui`
    /// repeats it after `run` returns to cover `?` paths that skip the
    /// in-run call.
    pub(crate) fn mark_loop_done(&self) {
        self.0.store(false, Ordering::SeqCst);
        #[cfg(unix)]
        enable_terminal_signal_keys();
    }

    fn loop_running(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Spawn the interrupt watchdog that owns every SIGINT/SIGTERM delivery for
/// the whole TUI run and return the channel end the event loop polls. While
/// the loop runs each delivery is forwarded (capacity 1 — extras are dropped,
/// in-loop interrupts being idempotent quit requests); otherwise — startup,
/// the shutdown tail, a stall, or a closed channel — restore the terminal,
/// reap the process groups and die by that signal.
pub(crate) fn spawn_interrupt_watchdog(phase: TuiSignalPhase) -> mpsc::Receiver<InterruptKind> {
    let (interrupt_tx, interrupt_rx) = mpsc::channel(1);
    tokio::spawn(async move {
        let mut listeners = InterruptListeners::install();
        loop {
            let which = listeners.next().await;

            // Nobody can consume this interrupt — restore and die by it.
            if !phase.loop_running() {
                force_interrupt_exit(which);
            }
            if let Err(mpsc::error::TrySendError::Closed(_)) = interrupt_tx.try_send(which) {
                force_interrupt_exit(which);
            }
        }
    });
    interrupt_rx
}

/// Restore the terminal, reap the CLI/TUI-owned process groups and die by
/// that signal.
fn force_interrupt_exit(which: InterruptKind) -> ! {
    tracing::info!(
        "{} arrived outside the event loop; forcing exit",
        which.label()
    );
    restore_terminal();
    eprintln!("xiaoo: interrupt received outside the event loop, exiting now");
    exit_after_reap(which);
}

/// Await the next interrupt forwarded by the watchdog while the event
/// loop runs. `None` — the watchdog gave up — parks forever so Ctrl+C
/// still terminates via the OS default action. Cancel-safe: unpolled
/// interrupts stay buffered in the channel.
pub(crate) async fn recv_forwarded_interrupt(
    interrupt_rx: &mut mpsc::Receiver<InterruptKind>,
) -> InterruptKind {
    match interrupt_rx.recv().await {
        Some(kind) => kind,
        None => std::future::pending::<InterruptKind>().await,
    }
}

/// Best-effort, unix-only: re-arm ISIG after the event loop exits so a
/// keyboard Ctrl+C becomes a real SIGINT again while the shutdown tail
/// runs (raw mode cleared ISIG and nothing reads stdin once the loop
/// stops, so Ctrl+C would otherwise be a dead 0x03 byte). VQUIT is
/// disabled: its default terminate+core action would skip every restore
/// path. No dedicated cleanup: [`restore_terminal`] rewrites the whole
/// termios on every teardown path.
#[cfg(unix)]
fn enable_terminal_signal_keys() {
    use std::os::unix::io::AsRawFd;
    // Mirror crossterm's tty_fd selection: stdin when it is the tty, else
    // /dev/tty (the fd raw mode was actually applied to). `tty` must stay
    // bound: dropping the File closes the fd before the calls below.
    // SAFETY: isatty only inspects the fd, never closes it.
    let stdin_is_tty = unsafe { libc::isatty(libc::STDIN_FILENO) == 1 };
    let tty = if stdin_is_tty {
        None
    } else {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .ok()
    };
    let fd = if stdin_is_tty {
        Some(libc::STDIN_FILENO)
    } else {
        tty.as_ref().map(AsRawFd::as_raw_fd)
    };
    let Some(fd) = fd else {
        return;
    };
    // SAFETY: termios is zeroed, filled by tcgetattr, re-applied with the
    // two flipped entries. Best-effort: any failure is ignored.
    unsafe {
        let mut termios: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut termios) == 0 {
            termios.c_lflag |= libc::ISIG;
            termios.c_cc[libc::VQUIT] = libc::_POSIX_VDISABLE;
            let _ = libc::tcsetattr(fd, libc::TCSANOW, &termios);
        }
    }
}
