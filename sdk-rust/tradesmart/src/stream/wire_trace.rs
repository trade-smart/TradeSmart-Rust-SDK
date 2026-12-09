//! The run-time warning about the WebSocket library's own TRACE records.
//!
//! `tungstenite` (under `tokio-tungstenite`) logs every frame it sends and receives at TRACE through the `log` crate,
//! outside the SDK's control; the first frame of every connection is the connect frame, which carries the access
//! token. Those records reach a program's output only through a `log` logger (`env_logger`, or `tracing-log`'s bridge
//! that `tracing-subscriber`'s `init()` installs), so the `log` crate's own check is exact: it asks the logger the
//! program installed, through the bridge too. When a stream starts and any of the library's targets is on at TRACE,
//! one WARNING on `tradesmart.stream` says so, once per process: through `tracing` when a `tracing` subscriber on the
//! thread `start()` runs on (for the blocking `TradeSmartStream`, the SDK's runtime thread) takes it, else through
//! `log` (a program with only `env_logger` sees it too); one of the two, unless the program turned on `tracing`'s
//! `log-always` feature, which copies `tracing` events to `log` as well. The SDK changes nothing in the program's
//! logging.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::log::{SafeText, T_STREAM, ts_warn};

/// The targets the WebSocket library logs frames under (its crate, the protocol and frame modules, and the async
/// wrapper's crate): a filter may name any of them.
// Checked against tungstenite 0.30.0 and tokio-tungstenite 0.30.0: the frame and message records carrying the token
// are `trace!` in `tungstenite::protocol` ("Sending frame", "Received message") and `tungstenite::protocol::frame`
// ("writing frame", "received frame"). Re-check these paths whenever either crate is bumped.
const TARGETS: [&str; 4] = [
    "tungstenite",
    "tungstenite::protocol",
    "tungstenite::protocol::frame",
    "tokio_tungstenite",
];

/// The warning, word for word (it names targets and the token's presence, never a value).
pub(crate) const WARNING: &str = "the WebSocket library logs every frame at TRACE, including the connect frame with \
the access token; turn the targets tungstenite and tokio_tungstenite off";

/// Set once the warning was logged in this process.
static WARNED: AtomicBool = AtomicBool::new(false);

/// Whether the program's `log` logger takes the WebSocket library's TRACE records for one of its targets.
pub(crate) fn frames_logged() -> bool {
    TARGETS
        .iter()
        .any(|target| ::log::log_enabled!(target: target, ::log::Level::Trace))
}

/// Logs the warning once per process when the library's frames would be logged (called by `start()`).
pub(crate) fn warn_once() {
    warn_once_with(&WARNED, frames_logged, tracing_takes_warning);
}

/// Whether a `tracing` subscriber would take the warning (WARN on `tradesmart.stream`) on this thread: asked of this
/// thread's dispatcher (its scoped default, else the global one), so a subscriber another thread installed for itself
/// does not count, and with no subscriber, or one that filters the target out, the answer is no.
/// (`tracing::dispatcher::has_been_set` would not do: it is process-wide and stays true once any thread set a scoped
/// default.) `enabled!` alone answers yes without asking this thread's dispatcher when the callsite's cached interest
/// is "always", and that cache is combined over every dispatcher, scoped ones on other threads included; so a thread
/// whose dispatcher is the empty `NoSubscriber` (no scoped default, no global one) is a no as well.
pub(crate) fn tracing_takes_warning() -> bool {
    tracing::enabled!(target: T_STREAM, tracing::Level::WARN)
        && !tracing::dispatcher::get_default(|d| d.is::<tracing::subscriber::NoSubscriber>())
}

/// Logs the warning when `logged()` is true and `warned` was not yet set (it is then set): through `tracing` when
/// `tracing_takes()` (a subscriber on this thread takes it), else through `log` on the same target, so a program with
/// only a `log` logger (`env_logger`) sees it too. One of the two, not both: a `log` record bridged into `tracing`
/// would arrive twice. (A program that turns on `tracing`'s `log-always` feature has every `tracing` event copied to
/// `log` as well; with a `log` logger, or the bridge, it may then see the line twice.)
fn warn_once_with(
    warned: &AtomicBool,
    logged: impl FnOnce() -> bool,
    tracing_takes: impl FnOnce() -> bool,
) {
    if warned.load(Ordering::Relaxed) || !logged() {
        return;
    }
    if !warned.swap(true, Ordering::SeqCst) {
        if tracing_takes() {
            ts_warn!(T_STREAM, SafeText::new(WARNING));
        } else {
            ::log::warn!(target: T_STREAM, "{}", SafeText::new(WARNING).as_str());
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
pub(crate) mod tests {
    use std::cell::RefCell;
    use std::sync::Once;
    use std::sync::atomic::AtomicBool;

    use super::{WARNING, frames_logged, tracing_takes_warning, warn_once_with};
    use crate::testsupport::{capture_logs, install_global_dispatcher, logged};

    thread_local! {
        /// The `log` targets the test logger takes at TRACE, on this thread only (tests run in parallel).
        static TRACED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        /// The records the test logger took on this thread: (target, level, message).
        static RECORDS: RefCell<Vec<(String, ::log::Level, String)>> = const { RefCell::new(Vec::new()) };
    }

    /// The records the test logger took on this thread so far.
    fn records() -> Vec<(String, ::log::Level, String)> {
        RECORDS.with(|r| r.borrow().clone())
    }

    /// A `log` logger, installed once for the test binary, that takes records only for this thread's targets.
    struct ThreadLogger;

    impl ::log::Log for ThreadLogger {
        fn enabled(&self, metadata: &::log::Metadata<'_>) -> bool {
            TRACED.with(|t| {
                t.borrow()
                    .iter()
                    .any(|p| metadata.target().starts_with(p.as_str()))
            })
        }
        fn log(&self, record: &::log::Record<'_>) {
            if self.enabled(record.metadata()) {
                RECORDS.with(|r| {
                    r.borrow_mut().push((
                        record.target().to_owned(),
                        record.level(),
                        record.args().to_string(),
                    ));
                });
            }
        }
        fn flush(&self) {}
    }

    static LOGGER: ThreadLogger = ThreadLogger;
    static INSTALL: Once = Once::new();

    /// Turns the targets off again for the calling thread when dropped.
    pub(crate) struct TraceOff;

    impl Drop for TraceOff {
        fn drop(&mut self) {
            TRACED.with(|t| t.borrow_mut().clear());
            RECORDS.with(|r| r.borrow_mut().clear());
        }
    }

    /// Turns `targets` on at TRACE for the calling thread until the guard drops.
    pub(crate) fn trace_on(targets: &[&str]) -> TraceOff {
        INSTALL.call_once(|| {
            ::log::set_logger(&LOGGER).unwrap();
            ::log::set_max_level(::log::LevelFilter::Trace);
        });
        TRACED.with(|t| *t.borrow_mut() = targets.iter().map(|s| (*s).to_owned()).collect());
        TraceOff
    }

    #[test]
    fn a_logger_taking_any_of_the_librarys_targets_at_trace_is_seen() {
        let _none = trace_on(&[]);
        assert!(!frames_logged());
        for target in [
            "tungstenite",
            "tungstenite::protocol",
            "tungstenite::protocol::frame",
            "tokio_tungstenite",
        ] {
            let _on = trace_on(&[target]);
            assert!(frames_logged(), "{target}");
        }
        let _others = trace_on(&["tradesmart", "hyper"]);
        assert!(!frames_logged());
    }

    #[test]
    fn the_warning_is_logged_once_and_only_when_frames_are_logged() {
        let (logs, _guard) = capture_logs();
        // A `log` logger that would take the warning's target: with a `tracing` dispatcher set it gets nothing (the
        // warning goes through `tracing` only, so a program bridging `log` into `tracing` sees it once).
        let _log = trace_on(&["tradesmart.stream"]);
        let warned = AtomicBool::new(false);
        warn_once_with(&warned, || false, || true);
        assert!(logs.text().is_empty(), "{}", logs.text());
        warn_once_with(&warned, || true, || true);
        warn_once_with(&warned, || true, || true);
        assert_eq!(
            logged(&logs.text(), "WARN", "tradesmart.stream"),
            [WARNING.to_owned()],
            "{}",
            logs.text()
        );
        assert!(records().is_empty(), "{:?}", records());
        assert!(!WARNING.contains("***"), "{WARNING}");
    }

    /// A program with only a `log` logger (`env_logger`, no `tracing` subscriber) gets the warning through `log`, on
    /// `tradesmart.stream` at WARN, once.
    #[test]
    fn without_a_tracing_dispatcher_the_warning_goes_to_the_log_logger() {
        let (logs, _guard) = capture_logs();
        let _log = trace_on(&["tradesmart.stream"]);
        let warned = AtomicBool::new(false);
        warn_once_with(&warned, || false, || false);
        assert!(records().is_empty(), "{:?}", records());
        warn_once_with(&warned, || true, || false);
        warn_once_with(&warned, || true, || false);
        assert_eq!(
            records(),
            [(
                "tradesmart.stream".to_owned(),
                ::log::Level::Warn,
                WARNING.to_owned()
            )]
        );
        // Not through `tracing` as well: a `tracing` subscriber with `tracing`'s own `log` feature would repeat it.
        assert!(logs.text().is_empty(), "{}", logs.text());
    }

    /// The choice is made on the thread that logs: a subscriber another thread installed for itself (a scoped
    /// `set_default` / `with_default`, which still marks a dispatcher as set for the whole process) does not take the
    /// warning away from this thread's `log` logger; a subscriber on this thread that takes WARN does.
    #[test]
    fn a_subscriber_on_another_thread_does_not_take_the_warning_from_this_one() {
        install_global_dispatcher(); // the test binary's process-wide dispatcher, which enables nothing
        let _log = trace_on(&["tradesmart.stream"]);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let other = std::thread::spawn(move || {
            let (_logs, _guard) = capture_logs();
            ready_tx.send(()).unwrap();
            let _ = done_rx.recv();
        });
        ready_rx.recv().unwrap();
        assert!(tracing::dispatcher::has_been_set());
        assert!(!tracing_takes_warning());
        let warned = AtomicBool::new(false);
        warn_once_with(&warned, || true, tracing_takes_warning);
        done_tx.send(()).unwrap();
        other.join().unwrap();
        assert_eq!(
            records(),
            [(
                "tradesmart.stream".to_owned(),
                ::log::Level::Warn,
                WARNING.to_owned()
            )]
        );
        let (_logs, _guard) = capture_logs();
        assert!(tracing_takes_warning());
    }
}
