//! Keep the tracing callsite interest cache from being poisoned to `never`.
//!
//! tracing caches one `Interest` per macro callsite, process-wide. The cached
//! value is computed when a callsite executes for the first time in the
//! process, and the registration consults the dispatcher *current on the
//! registering thread*. If that first execution happens on a thread without a
//! `set_default` guard, the lookup falls through to the global default —
//! `NoSubscriber` when nothing was installed — and `Interest::never()` gets
//! cached. From then on that event is silently dropped on EVERY thread until
//! the next `set_default` triggers a full interest rebuild.
//!
//! Under libtest parallelism (default worker count = CPU count), a guard-less
//! test can first-hit a callsite right inside another test's TraceCapture
//! window, so trace assertions flake: the business result is correct, one
//! event is simply missing from the capture.
//!
//! This module installs a permissive, zero-output global sink before `main`
//! starts. Every first-use registration then resolves to a subscriber that
//! accepts everything, so the cache is always `always`. Thread-local
//! `set_default` captures keep precedence — `get_default` still consults the
//! thread-local dispatcher first while any scoped guard is alive — and the
//! sink itself records nothing, so tests without a capture see no change.
//!
//! Wire it into any test binary whose tests install a subscriber via
//! `set_default` and assert on the captured events (the path is relative to
//! the file holding the declaration):
//!
//! ```rust,ignore
//! #[path = "../../trace_env.rs"]
//! mod trace_env;
//! ```
//!
//! Multiple inclusions in one binary are harmless (the second
//! `set_global_default` call errors and is ignored; the first sink wins).
//! Linux (ELF) only; other platforms compile nothing and keep the previous
//! behavior.

#[cfg(target_os = "linux")]
#[allow(dead_code)]
struct GlobalTraceSink;

#[cfg(target_os = "linux")]
impl tracing::Subscriber for GlobalTraceSink {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn max_level_hint(&self) -> Option<tracing::metadata::LevelFilter> {
        Some(tracing::metadata::LevelFilter::TRACE)
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, _: &tracing::Event<'_>) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

// Idempotent on repeated inclusion in one binary: set_global_default fails
// after the first success and the error is deliberately ignored here.
#[cfg(target_os = "linux")]
#[allow(dead_code)]
extern "C" fn install_global_trace_sink() {
    let _ = tracing::subscriber::set_global_default(GlobalTraceSink);
}

// Same pre-main pattern as tests/loopback_env.rs: the ELF loader runs
// .init_array entries single-threaded before main, so the global default is
// in place before any test thread can first-hit a callsite. `#[used]` keeps
// rustc from dropping the static, and the default linker script keeps
// .init_array.
#[cfg(target_os = "linux")]
#[used]
#[link_section = ".init_array"]
#[allow(dead_code)]
static PRE_MAIN_GLOBAL_TRACE_SINK: extern "C" fn() = install_global_trace_sink;
