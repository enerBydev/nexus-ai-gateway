//! Deferred configuration diagnostics (COR-27).
//!
//! Configuration is built before the tracing subscriber exists, so
//! `tracing::warn!` at that point is silently dropped and `eprintln!` is
//! inconsistent with the rest of the logs. Warnings are buffered per thread
//! while tracing is not ready and flushed right after initialization; once it
//! is ready they are emitted as regular tracing warnings.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

/// Set once a tracing subscriber is installed and the buffer has been flushed.
static TRACING_READY: AtomicBool = AtomicBool::new(false);

thread_local! {
    static BUFFER: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Record a configuration warning without losing it.
///
/// Before tracing is initialized the message is buffered (per thread, so
/// parallel config builds cannot interleave); afterwards it goes straight to
/// `tracing::warn!`.
pub fn warn(message: impl Into<String>) {
    if TRACING_READY.load(Ordering::Relaxed) {
        tracing::warn!("{}", message.into());
        return;
    }
    BUFFER.with(|buffer| buffer.borrow_mut().push(message.into()));
}

fn drain_pending() -> Vec<String> {
    BUFFER.with(|buffer| buffer.borrow_mut().drain(..).collect())
}

/// Drain this thread's buffered diagnostics (tests only).
#[cfg(test)]
pub(crate) fn take_buffered() -> Vec<String> {
    drain_pending()
}

/// Emit everything buffered so far.
///
/// With a tracing subscriber installed (the gateway) the messages become
/// regular tracing warnings and later calls go directly to tracing. Without
/// one (subcommands such as `config show` or `setup`) they are printed to
/// stderr instead of being dropped.
pub fn flush() {
    let pending = drain_pending();
    if tracing::dispatcher::has_been_set() {
        TRACING_READY.store(true, Ordering::Relaxed);
        for message in pending {
            tracing::warn!("{}", message);
        }
    } else {
        for message in pending {
            eprintln!("[WARN] {message}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warnings_are_buffered_until_drained() {
        assert!(drain_pending().is_empty(), "fresh thread starts empty");
        warn("first");
        warn(String::from("second"));
        assert_eq!(drain_pending(), vec!["first".to_string(), "second".to_string()]);
        assert!(drain_pending().is_empty(), "draining clears the buffer");
    }

    #[test]
    fn buffer_is_per_thread() {
        warn("main-thread");
        let other = std::thread::spawn(drain_pending).join().unwrap();
        assert!(other.is_empty(), "another thread must not see this thread's diagnostics");
        assert_eq!(drain_pending(), vec!["main-thread".to_string()]);
    }
}
