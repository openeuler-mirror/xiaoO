//! Keep environment HTTP proxies away from loopback test stubs.
//!
//! reqwest clients inherit `HTTP(S)_PROXY` from the environment, so on a
//! proxied machine requests for `127.0.0.1` stubs are routed to the proxy —
//! which cannot reach them. This module merges the loopback addresses into
//! `NO_PROXY` before `main` starts, covering every client built later in
//! the process (reqwest rereads `NO_PROXY` on each `Client` construction,
//! with no process-wide cache). Existing entries are preserved; a
//! `NO_PROXY=*` wildcard is left untouched.
//!
//! Wire it into any test binary that makes client-side loopback HTTP requests
//! (the path is relative to the file holding the declaration):
//!
//! ```rust,ignore
//! #[path = "../../loopback_env.rs"]
//! mod loopback_env;
//! ```
//!
//! Multiple inclusions in one binary are harmless (the merge is idempotent).
//! Linux (ELF) only; other platforms compile nothing and keep the previous
//! behavior.

#[cfg(target_os = "linux")]
#[allow(dead_code)]
extern "C" fn merge_loopback_into_no_proxy() {
    // Uppercase first, matching how reqwest reads the variables.
    let current = std::env::var("NO_PROXY")
        .or_else(|_| std::env::var("no_proxy"))
        .unwrap_or_default();
    let entries: Vec<&str> = current
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect();
    // A wildcard already bypasses every proxy; keep it untouched.
    if entries.contains(&"*") {
        return;
    }
    let mut merged: Vec<String> = entries.iter().map(|entry| (*entry).to_string()).collect();
    for required in ["127.0.0.1", "localhost", "::1"] {
        if !merged.iter().any(|entry| entry == required) {
            merged.push(required.to_string());
        }
    }
    std::env::set_var("NO_PROXY", merged.join(","));
}

// The ELF loader calls .init_array entries single-threaded before main, so
// this env read-modify-write races with nothing. `#[used]` keeps rustc from
// dropping the static, and the default linker script keeps .init_array.
#[cfg(target_os = "linux")]
#[used]
#[link_section = ".init_array"]
#[allow(dead_code)]
static PRE_MAIN_MERGE_NO_PROXY: extern "C" fn() = merge_loopback_into_no_proxy;
