//! Per-command process group management for xiaoo.
//!
//! This module provides utilities to manage process groups for each spawned command,
//! ensuring that all child and grandchild processes are terminated when:
//! - A command times out or is cancelled
//! - The main process exits (via Ctrl-C, SIGTERM, or normal shutdown)
//!
//! Design:
//! - Each spawned command creates its own process group via `process_group(0)`
//! - The process group ID (pgid) is registered in a global registry
//! - On timeout/cancel, `terminate_process_group()` kills the entire group
//! - On main process exit, `kill_all_process_groups()` cleans up all registered groups
//!
//! Cross-platform:
//! - Linux and macOS both support process groups via `setpgid()` and `killpg()`
//! - No platform-specific fallback needed (unlike PR_SET_PDEATHSIG which is Linux-only)

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::{LazyLock, PoisonError};

#[cfg(unix)]
static ACTIVE_PGIDS: LazyLock<Arc<Mutex<HashSet<i32>>>> =
    LazyLock::new(|| Arc::new(Mutex::new(HashSet::new())));

/// Serializes the global reap so a racing exit path waits for the running kill
/// loop instead of exiting in the middle of it.
#[cfg(unix)]
static REAP_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// Latched once a reap swept an empty registry, so a second exit path in the
/// same generation is a no-op instead of re-waiting the grace. Read, set and
/// [`register_pgid`]'s clear all happen under the `ACTIVE_PGIDS` lock, so a
/// concurrent registration is never latched away.
#[cfg(unix)]
static REAP_DONE: AtomicBool = AtomicBool::new(false);

/// How long a group may take to honour SIGTERM before the SIGKILL sweep.
#[cfg(unix)]
const GROUP_TERMINATION_GRACE: Duration = Duration::from_millis(300);

/// Register a process group ID.
///
/// This should be called immediately after spawning a command with `process_group(0)`.
/// The pgid is typically equal to the child's PID.
#[cfg(unix)]
pub fn register_pgid(pgid: i32) {
    if pgid > 0 {
        if let Ok(mut set) = ACTIVE_PGIDS.lock() {
            set.insert(pgid);
            REAP_DONE.store(false, Ordering::SeqCst);
            tracing::debug!("Registered process group: {}", pgid);
        }
    }
}

#[cfg(not(unix))]
pub fn register_pgid(_pgid: i32) {}

/// Unregister a process group ID.
///
/// This should be called after a process group has been fully terminated.
#[cfg(unix)]
pub fn unregister_pgid(pgid: i32) {
    if let Ok(mut set) = ACTIVE_PGIDS.lock() {
        set.remove(&pgid);
        tracing::debug!("Unregistered process group: {}", pgid);
    }
}

#[cfg(not(unix))]
pub fn unregister_pgid(_pgid: i32) {}

/// Send a signal to every process in a process group (negative PGID
/// targets the group). `ESRCH` is tolerated silently: it means the group
/// is already gone. Any other failure is logged as a warning.
#[cfg(unix)]
fn signal_group(pgid: i32, signal_name: &str, signal: i32) {
    let result = unsafe { libc::kill(-pgid, signal) };
    if result != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ESRCH) {
            tracing::warn!(
                "Failed to send {} to process group {}: {}",
                signal_name,
                pgid,
                err
            );
        }
    }
}

/// Terminate a specific process group (synchronous version).
///
/// Sends SIGTERM, waits 300ms, then sends SIGKILL to ensure all processes
/// in the group are terminated. This handles processes that spawn children
/// (e.g., `sh -c "sleep 1000 &"`).
#[cfg(unix)]
pub fn terminate_process_group(pgid: i32) -> Result<(), String> {
    if pgid <= 0 {
        return Err(format!("Invalid process group ID: {}", pgid));
    }

    tracing::debug!("Terminating process group: {}", pgid);

    // Wait for graceful termination, then force-kill any remaining
    // processes. `send_sigkill_to_group` also unregisters the pgid.
    send_sigterm_to_group(pgid);
    std::thread::sleep(GROUP_TERMINATION_GRACE);
    send_sigkill_to_group(pgid);

    Ok(())
}

#[cfg(not(unix))]
pub fn terminate_process_group(_pgid: i32) -> Result<(), String> {
    Err("Process groups are only supported on Unix systems".to_string())
}

/// Terminate a specific process group (async version).
///
/// Same SIGTERM → 300ms grace → SIGKILL sequence as
/// [`terminate_process_group`], but awaits the grace period instead of
/// blocking the thread. Non-positive pgids are ignored.
#[cfg(unix)]
pub async fn terminate_process_group_async(pgid: i32) {
    if pgid <= 0 {
        return;
    }
    send_sigterm_to_group(pgid);
    tokio::time::sleep(GROUP_TERMINATION_GRACE).await;
    send_sigkill_to_group(pgid);
}

#[cfg(not(unix))]
pub async fn terminate_process_group_async(_pgid: i32) {}

/// Send SIGTERM to a process group without waiting.
///
/// This is the first step of termination. Follow up with `send_sigkill_to_group`
/// after a delay.
#[cfg(unix)]
pub fn send_sigterm_to_group(pgid: i32) {
    if pgid <= 0 {
        return;
    }
    signal_group(pgid, "SIGTERM", libc::SIGTERM);
}

/// Send SIGKILL to a process group.
///
/// This should be called after SIGTERM and a delay to force-kill any remaining processes.
#[cfg(unix)]
pub fn send_sigkill_to_group(pgid: i32) {
    if pgid <= 0 {
        return;
    }
    signal_group(pgid, "SIGKILL", libc::SIGKILL);
    unregister_pgid(pgid);
}

/// Terminate every registered process group within `budget`: SIGTERM to all, one
/// shared wait capped by `budget` and by the per-group grace times the group
/// count, then a SIGKILL sweep. Callers serialize on [`REAP_LOCK`]; a `budget`
/// that cuts the grace short still SIGKILLs every drained group.
#[cfg(unix)]
pub fn reap_process_groups_within(budget: Duration) {
    // A poisoned lock must not skip the next reap; order is always
    // REAP_LOCK -> ACTIVE_PGIDS.
    let _serialized = REAP_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let pgids: Vec<i32> = {
        let mut set = match ACTIVE_PGIDS.lock() {
            Ok(set) => set,
            Err(_) => return,
        };
        if REAP_DONE.load(Ordering::SeqCst) {
            return;
        }
        let pgids: Vec<i32> = set.drain().collect();
        if pgids.is_empty() {
            REAP_DONE.store(true, Ordering::SeqCst);
            return;
        }
        pgids
    };

    tracing::info!("Killing {} active process group(s)", pgids.len());
    for &pgid in &pgids {
        send_sigterm_to_group(pgid);
    }

    let grace = GROUP_TERMINATION_GRACE
        .saturating_mul(pgids.len() as u32)
        .min(budget);
    std::thread::sleep(grace);
    // `send_sigkill_to_group` unregisters, so no registry lock may be held.
    for pgid in pgids {
        send_sigkill_to_group(pgid);
    }

    // Latch only if nothing was registered during the sweep: the emptiness
    // check and the latch must happen under the same `ACTIVE_PGIDS` guard, or
    // a concurrent `register_pgid` could be latched away.
    if let Ok(set) = ACTIVE_PGIDS.lock() {
        if set.is_empty() {
            REAP_DONE.store(true, Ordering::SeqCst);
        }
    }
}

#[cfg(not(unix))]
pub fn reap_process_groups_within(_budget: Duration) {}

/// Kill all registered process groups on main process exit (Ctrl-C, SIGTERM or
/// normal shutdown): the unbounded variant of [`reap_process_groups_within`],
/// giving every group its full termination grace.
#[cfg(unix)]
pub fn kill_all_process_groups() {
    reap_process_groups_within(Duration::MAX);
}

#[cfg(not(unix))]
pub fn kill_all_process_groups() {}

/// RAII guard for cleaning up all process groups on program exit.
///
/// This should be instantiated at the beginning of the main function.
/// When dropped (on program exit), it will call `kill_all_process_groups()`
/// to ensure all spawned processes are terminated.
#[cfg(unix)]
pub struct ProcessGroupCleanupGuard;

#[cfg(unix)]
impl Drop for ProcessGroupCleanupGuard {
    fn drop(&mut self) {
        kill_all_process_groups();
    }
}

#[cfg(not(unix))]
pub struct ProcessGroupCleanupGuard;

#[cfg(not(unix))]
impl Drop for ProcessGroupCleanupGuard {
    fn drop(&mut self) {}
}

#[cfg(test)]
#[path = "../../../tests/unit/operation_backend/process_group_test.rs"]
mod tests;
