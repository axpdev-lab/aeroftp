//! The one way a test captures `tracing` output on its own thread.
//!
//! `tracing` keeps, per log line and for the whole process, whether any
//! subscriber wants it. While a single dispatcher is registered it answers
//! that question with the default of the thread that reaches the line first,
//! not with the registered dispatcher (`has_just_one` in tracing-core's
//! `callsite.rs`). A parallel test with no subscriber that got there first
//! therefore turned the line off everywhere, and the test waiting for it read
//! an empty log. Rebuilding the cache after installing the subscriber does not
//! help: a line nobody has reached yet is not in it.
//!
//! With two more dispatchers registered for good, `tracing` always asks every
//! registered dispatcher, the capturing one included. They record nothing.
//!
//! The library, the CLI and the integration tests include this file; it is
//! compiled into tests only. `src/log_capture_audit.rs` keeps a test from
//! installing a subscriber around it.

use std::sync::OnceLock;
use tracing::subscriber::{DefaultGuard, NoSubscriber};
use tracing::{Dispatch, Subscriber};

/// Registers the two dispatchers on the first call. Two and not one: with one,
/// the first capture itself would be the dispatcher that ends the "just one"
/// state, and a line reached at that moment could still be turned off after it.
fn ask_every_dispatcher() {
    static KEPT: OnceLock<[Dispatch; 2]> = OnceLock::new();
    KEPT.get_or_init(|| [(); 2].map(|()| Dispatch::new(NoSubscriber::new())));
}

/// `tracing::subscriber::set_default`, with no line lost to another thread.
#[must_use = "the capture ends when the guard drops"]
pub fn set_default<S>(subscriber: S) -> DefaultGuard
where
    S: Subscriber + Send + Sync + 'static,
{
    ask_every_dispatcher();
    tracing::subscriber::set_default(subscriber)
}

/// `tracing::subscriber::with_default`, with no line lost to another thread.
#[allow(dead_code)] // Not every binary that includes this file calls it.
pub fn with_default<S, T>(subscriber: S, f: impl FnOnce() -> T) -> T
where
    S: Subscriber + Send + Sync + 'static,
{
    let _guard = set_default(subscriber);
    f()
}
