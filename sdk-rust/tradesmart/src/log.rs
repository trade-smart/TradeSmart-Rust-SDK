//! Logging through `tracing` (contract §13).
//!
//! Every event has one of the contract's five logger names as its `tracing` target, and the event macros
//! (`ts_trace!`, `ts_debug!`, `ts_info!`, `ts_warn!`, `ts_error!`) accept no other: their first argument must be
//! one of the identifiers `T_ROOT`, `T_TRANSPORT`, `T_ORDERS`, `T_STREAM`, `T_INSTRUMENTS` (any other token, a
//! string literal included, is a compile error), so no event can escape a user's `tradesmart*` filter. They accept
//! only already-safe values: the message must be a [`SafeText`] (made only by redacting and cleaning text) and
//! every field a [`SafeField`] (a [`SafeText`], an integer or a bool). So a token, key, checksum or code cannot
//! reach a subscriber by accident, nor can a control character forge a line; payloads, prices and symbols are
//! simply never passed. With no subscriber (or the target or level filtered out) an event costs a cached check:
//! the message and fields are built only inside `tracing`'s enabled branch.
// The callers are the transport, client, stream and instruments code that follows.
#![cfg_attr(not(test), allow(dead_code, unused_imports, unused_macros))]

use std::borrow::Cow;

use crate::core::redact::redact_clean;

/// The root logger name (contract §13).
pub(crate) const T_ROOT: &str = "tradesmart";
/// HTTP transport: connections, retries, rate-limit waits.
pub(crate) const T_TRANSPORT: &str = "tradesmart.transport";
/// The order outcome log (contract §5.6).
pub(crate) const T_ORDERS: &str = "tradesmart.orders";
/// The WebSocket stream.
pub(crate) const T_STREAM: &str = "tradesmart.stream";
/// The script master (instruments).
pub(crate) const T_INSTRUMENTS: &str = "tradesmart.instruments";

/// Text that went through the §13 redaction and the server-text cleaning (control and bidi characters become
/// spaces, then the text is redacted again): the only message type the event macros accept.
#[derive(Debug, Clone)]
pub(crate) struct SafeText<'a>(Cow<'a, str>);

impl<'a> SafeText<'a> {
    /// `text`, redacted and cleaned (borrowed when it holds no secret and no control character).
    pub(crate) fn new(text: &'a str) -> Self {
        Self(redact_clean(text))
    }

    /// An owned `text` (for example a `format!` result), redacted and cleaned.
    pub(crate) fn owned(text: String) -> SafeText<'static> {
        let safe = match redact_clean(&text) {
            Cow::Owned(r) => Some(r),
            Cow::Borrowed(_) => None,
        };
        SafeText(Cow::Owned(safe.unwrap_or(text)))
    }

    /// The safe text.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// A value that may be a field of a log event.
pub(crate) trait SafeField {
    /// The `tracing` value recorded.
    type Value<'a>: tracing::Value
    where
        Self: 'a;
    /// The value to record.
    fn field(&self) -> Self::Value<'_>;
}

impl SafeField for SafeText<'_> {
    type Value<'a>
        = &'a str
    where
        Self: 'a;
    fn field(&self) -> &str {
        self.as_str()
    }
}

macro_rules! impl_safe_number {
    ($($t:ty),*) => {$(
        impl SafeField for $t {
            type Value<'a> = $t where Self: 'a;
            fn field(&self) -> $t {
                *self
            }
        }
    )*};
}
impl_safe_number!(i64, u64, u32, u16, usize, bool);

// ts_target: start
/// The `tracing` target for one of the five names, given as its identifier (`T_ORDERS`). There is no other rule:
/// a string literal, a path or a misspelt name does not compile, so no event can leave the `tradesmart*` targets.
/// (A test compiles this macro, cut out between its markers, against good and stray targets.)
macro_rules! ts_target {
    (T_ROOT) => {
        $crate::log::T_ROOT
    };
    (T_TRANSPORT) => {
        $crate::log::T_TRANSPORT
    };
    (T_ORDERS) => {
        $crate::log::T_ORDERS
    };
    (T_STREAM) => {
        $crate::log::T_STREAM
    };
    (T_INSTRUMENTS) => {
        $crate::log::T_INSTRUMENTS
    };
}
// ts_target: end

/// One event at `$level` on the target `$target` (one of the five `T_*` identifiers, through `ts_target!`): the
/// message must be a [`SafeText`] and every `key = value` field a [`SafeField`], so only safe text reaches a
/// subscriber. Both are built only when a subscriber takes the event.
macro_rules! ts_event {
    ($level:expr, $target:ident, $msg:expr $(, $key:ident = $value:expr)* $(,)?) => {
        ::tracing::event!(
            target: $crate::log::ts_target!($target),
            $level,
            $( $key = $crate::log::SafeField::field(&$value), )*
            "{}",
            $crate::log::SafeText::as_str(&$msg)
        )
    };
}

/// A TRACE event.
macro_rules! ts_trace {
    ($target:ident, $($rest:tt)+) => { $crate::log::ts_event!(::tracing::Level::TRACE, $target, $($rest)+) };
}
/// A DEBUG event.
macro_rules! ts_debug {
    ($target:ident, $($rest:tt)+) => { $crate::log::ts_event!(::tracing::Level::DEBUG, $target, $($rest)+) };
}
/// An INFO event.
macro_rules! ts_info {
    ($target:ident, $($rest:tt)+) => { $crate::log::ts_event!(::tracing::Level::INFO, $target, $($rest)+) };
}
/// A WARN event.
macro_rules! ts_warn {
    ($target:ident, $($rest:tt)+) => { $crate::log::ts_event!(::tracing::Level::WARN, $target, $($rest)+) };
}
/// An ERROR event.
macro_rules! ts_error {
    ($target:ident, $($rest:tt)+) => { $crate::log::ts_event!(::tracing::Level::ERROR, $target, $($rest)+) };
}

pub(crate) use {ts_debug, ts_error, ts_event, ts_info, ts_target, ts_trace, ts_warn};

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// A writer into a shared buffer, for `tracing_subscriber::fmt`.
    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Buffer {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Buffer {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    /// Runs `f` with a subscriber that writes every event (target included) into the returned text.
    fn capture(f: impl FnOnce()) -> String {
        let buffer = Buffer::default();
        let writer = buffer.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .with_target(true)
            .with_max_level(tracing::Level::TRACE)
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        buffer.text()
    }

    #[test]
    fn the_targets_are_the_contract_logger_names() {
        assert_eq!(
            [T_ROOT, T_TRANSPORT, T_ORDERS, T_STREAM, T_INSTRUMENTS],
            [
                "tradesmart",
                "tradesmart.transport",
                "tradesmart.orders",
                "tradesmart.stream",
                "tradesmart.instruments"
            ]
        );
    }

    #[test]
    fn an_order_outcome_line_with_a_token_in_its_input_writes_no_token() {
        let line = "PlaceOrder accepted order_id=26113000000123 in 41 ms susertoken=abc123";
        let out = capture(|| {
            super::ts_info!(
                T_ORDERS,
                SafeText::new(line),
                header = SafeText::new("Authorization: Bearer abc123"),
                elapsed_ms = 41_u64
            );
        });
        assert!(!out.contains("abc123"), "{out}");
        assert!(out.contains(" INFO "), "{out}");
        assert!(out.contains("tradesmart.orders:"), "{out}");
        assert!(
            out.contains("PlaceOrder accepted order_id=26113000000123 in 41 ms susertoken=***"),
            "{out}"
        );
        assert!(
            out.contains(r#"header="Authorization: Bearer ***""#),
            "{out}"
        );
        assert!(out.contains("elapsed_ms=41"), "{out}");
    }

    #[test]
    fn each_level_macro_writes_its_level_on_its_target() {
        let out = capture(|| {
            super::ts_trace!(T_TRANSPORT, SafeText::new("t1"));
            super::ts_debug!(T_STREAM, SafeText::new("d1"));
            super::ts_warn!(
                T_ORDERS,
                SafeText::owned(format!(
                    "{}: order status unknown; check orders() before acting",
                    "PlaceOrder"
                ))
            );
            super::ts_error!(T_INSTRUMENTS, SafeText::owned("code=abc".to_owned()));
            super::ts_info!(T_ROOT, SafeText::new("r1"), ok = true, n = 3_usize);
        });
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 5, "{out}");
        assert!(lines[0].contains("TRACE tradesmart.transport: t1"), "{out}");
        assert!(lines[1].contains("DEBUG tradesmart.stream: d1"), "{out}");
        assert!(
            lines[2].contains("WARN tradesmart.orders: PlaceOrder: order status unknown; check orders() before acting"),
            "{out}"
        );
        assert!(
            lines[3].contains("ERROR tradesmart.instruments: code=***"),
            "{out}"
        );
        assert!(
            lines[4].contains("INFO tradesmart: r1 ok=true n=3"),
            "{out}"
        );
    }

    #[test]
    fn owned_text_is_redacted_too() {
        assert_eq!(
            SafeText::owned("secret_key=abc".to_owned()).as_str(),
            "secret_key=***"
        );
        assert_eq!(SafeText::owned("plain".to_owned()).as_str(), "plain");
        assert!(matches!(SafeText::new("plain").0, Cow::Borrowed("plain")));
    }

    #[test]
    fn safe_text_cleans_control_characters_then_redacts_again() {
        assert_eq!(SafeText::new("Bearer\u{1b}x").as_str(), "Bearer ***");
        assert_eq!(
            SafeText::owned("Bearer\u{1b}x".to_owned()).as_str(),
            "Bearer ***"
        );
        assert_eq!(
            SafeText::new("a\u{202e}b\u{9b}c\u{7f}d").as_str(),
            "a b c d"
        );
        // A newline in a message cannot forge a second log line.
        let out = capture(|| {
            super::ts_info!(
                T_ORDERS,
                SafeText::new(
                    "PlaceOrder accepted\n2026-12-07T00:00:00Z  INFO tradesmart.orders: forged Bearer\u{1b}tok"
                )
            );
        });
        assert_eq!(out.lines().count(), 1, "{out}");
        assert!(
            !out.contains("tok\n") && !out.contains("Bearer tok"),
            "{out}"
        );
        assert!(out.contains("PlaceOrder accepted 2026-12-07"), "{out}");
        assert!(out.contains("forged Bearer ***"), "{out}");
    }

    /// The lines of this file between the two markers: the `ts_target!` macro, alone.
    fn target_macro_source() -> &'static str {
        const SOURCE: &str = include_str!("log.rs");
        let (_, rest) = SOURCE
            .split_once("// ts_target: start")
            .expect("the start marker");
        let (body, _) = rest
            .split_once("// ts_target: end")
            .expect("the end marker");
        body
    }

    /// Compiles `call` (an expression) in a probe crate holding the `ts_target!` macro and a `log` module with the
    /// five names, with the rustc that builds this crate. `Ok` when it compiles, else its error output.
    fn compile_target_probe(call: &str) -> Result<(), String> {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("probe.rs");
        let probe = format!(
            "#![allow(dead_code, unused_macros)]\n\
             mod log {{\n\
                 pub const T_ROOT: &str = \"tradesmart\";\n\
                 pub const T_TRANSPORT: &str = \"tradesmart.transport\";\n\
                 pub const T_ORDERS: &str = \"tradesmart.orders\";\n\
                 pub const T_STREAM: &str = \"tradesmart.stream\";\n\
                 pub const T_INSTRUMENTS: &str = \"tradesmart.instruments\";\n\
             }}\n\
             {macro_source}\n\
             pub fn probe() -> &'static str {{ {call} }}\n",
            macro_source = target_macro_source()
        );
        std::fs::write(&src, probe).unwrap();
        let rustc = std::path::Path::new(env!("CARGO")).with_file_name("rustc");
        let out = std::process::Command::new(rustc)
            .args([
                "--edition",
                "2024",
                "--crate-type",
                "lib",
                "--emit",
                "metadata",
                "--crate-name",
                "probe",
            ])
            .arg("--out-dir")
            .arg(dir.path())
            .arg(&src)
            .output()
            .unwrap();
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).into_owned())
        }
    }

    #[test]
    fn the_target_macro_accepts_only_the_five_names_and_rejects_a_stray_literal_at_compile_time() {
        for name in [
            "T_ROOT",
            "T_TRANSPORT",
            "T_ORDERS",
            "T_STREAM",
            "T_INSTRUMENTS",
        ] {
            compile_target_probe(&format!("ts_target!({name})"))
                .unwrap_or_else(|e| panic!("{name} was refused:\n{e}"));
        }
        for stray in [
            r#"ts_target!("tradesmart.orders")"#,
            r#"ts_target!("tradesmart.order")"#,
            "ts_target!(T_ORDER)",
            "ts_target!(log::T_ORDERS)",
        ] {
            let err = compile_target_probe(stray)
                .err()
                .unwrap_or_else(|| panic!("{stray} compiled"));
            assert!(err.contains("no rules expected"), "{stray}:\n{err}");
        }
    }

    #[test]
    fn without_a_subscriber_the_message_and_fields_are_never_built() {
        let built = AtomicUsize::new(0);
        let make = |text: &'static str| {
            built.fetch_add(1, Ordering::SeqCst);
            SafeText::new(text)
        };
        super::ts_info!(T_ORDERS, make("PlaceOrder accepted"), note = make("x"));
        assert_eq!(built.load(Ordering::SeqCst), 0);
        // With a subscriber that takes the event, both are built.
        let _ =
            capture(|| super::ts_info!(T_ORDERS, make("PlaceOrder accepted"), note = make("x")));
        assert_eq!(built.load(Ordering::SeqCst), 2);
    }
}
