//! Transport failures (contract §5.1, §5.2; vector `transport_failures.json`): what one attempt failed
//! with, how far it got, and the error the caller gets. A [`TransportFailure`] keeps no error value and no text from
//! hyper, rustls, the operating system or the server (any of them can hold a URL, a header or a body): only the
//! failure kind, the phase and the SDK's own facts (a closed pool, the body cap).
//!
//! # The failure-kind table
//!
//! The pool returns the phase and the source ([`SendFailure`]); **the phase alone decides whether the request may
//! have been sent** (only [`Phase::AfterHandOff`]; the hand-off hook can run and hyper still hand the request back,
//! [`Phase::NotHandedOff`]). [`signal_of`] reads the source, first match wins:
//!
//! | # | Source | Signal |
//! |---|---|---|
//! | 1 | the pool's own: no slot in time, pool closed, a URI it cannot send, no tokio runtime, connect over the connect timeout | `PoolTimeout`, `PoolClosed`, `InvalidUri`, `NoRuntime`, `ConnectTimeout` |
//! | 2 | the SDK's own after the hand-off: one wait over the read timeout, the response over its deadline (6 × read timeout), the body over its cap | `SdkReadTimeout`, `SdkDeadline`, `TooLarge` |
//! | 3a | an `io::Error` holding the connector's [`UnsupportedProxy`] (an `HTTPS_PROXY` that is not `http://`) | `UnsupportedProxy` |
//! | 3 | an `io::Error` holding a `rustls::Error` (TLS) | `Tls` |
//! | 4 | `io::ErrorKind::TimedOut` | `Timeout` |
//! | 5 | `io::ErrorKind::{ConnectionReset, ConnectionAborted, BrokenPipe, UnexpectedEof, NotConnected}` | `Lost` |
//! | 6 | any other `io::Error` (refused, DNS, the proxy tunnel, ...) | `Other` |
//! | 7 | hyper `is_timeout()` | `Timeout` |
//! | 8 | hyper `is_parse()` (a malformed or too large head included), `is_parse_status()` | `Parse` |
//! | 9 | hyper `is_incomplete_message()` (closed before a whole response) | `Incomplete` |
//! | 10 | hyper `is_canceled()`, `is_closed()`, `is_body_write_aborted()` | `ConnectionClosed` |
//! | 11 | any other hyper error: the first `io::Error` of its source chain by rows 3–6, else | `Other` |
//!
//! [`classify`] turns phase and signal into the `transport_failures.json` kind:
//!
//! | Phase | Signal | Kind | Sent? |
//! |---|---|---|---|
//! | `PoolWait`, `Connect`, `NotHandedOff` | `PoolClosed` / `InvalidUri` / `NoRuntime` / `UnsupportedProxy` | other: closed client / build failure / no runtime / unusable proxy setting (never retried) | no |
//! | `PoolWait` | any other | `pool_timeout` | no |
//! | `Connect`, `NotHandedOff` | `ConnectTimeout`, `Timeout` | `connect_timeout` | no |
//! | `Connect`, `NotHandedOff` | any other (refused, DNS, TLS, the proxy tunnel, the HTTP/1.1 handshake, a request hyper handed back unsent) | `connect_error` | no |
//! | `AfterHandOff` | `SdkReadTimeout`, `SdkDeadline` | `read_timeout`, the SDK's own timeout | maybe |
//! | `AfterHandOff` | `TooLarge` | other: never retried (the same reply would come back); a read gets a `NetworkError` that `FailureKind::of_error` also reads as other | maybe |
//! | `AfterHandOff` | `Timeout`, `ConnectTimeout` | `read_timeout` | maybe |
//! | `AfterHandOff` | `Parse` | `remote_protocol_error` | maybe |
//! | `AfterHandOff` | `Incomplete`, `ConnectionClosed`, `Lost` | `connection_reset` | maybe |
//! | `AfterHandOff` | `Tls`, `PoolTimeout`, `Other`, and the "nothing sent" signals above should one appear here: anything unmappable | network | maybe |
//!
//! Never produced, kept for the vector: `write_timeout` (the read timeout covers writing the request: the wait for
//! the response head starts at the hand-off) and `decoding_error` (no compression is asked for, so nothing is
//! decoded). The vector's `hook_exception`, `hook_sdk_error` and `keyboard_interrupt` have no kind: there is no
//! caller hook or injected transport, and a cancellation is a dropped future.
//!
//! [`TransportFailure::to_error`]: before the hand-off, a closed client, a build failure, no runtime or an unusable
//! `HTTPS_PROXY` → `ConfigurationError` (nothing sent; the proxy message names the setting, never its value); after
//! the hand-off on a state-changing call → **`OrderStatusUnknownError` for every kind**, the
//! unmappable ones included (the safer outcome), its `source()` the SDK's own timeout when that ended the attempt;
//! otherwise `pool_timeout`, `connect_timeout`, `read_timeout`, `write_timeout` → `RequestTimeoutError` and the rest
//! → `NetworkError` (a body over the cap: `"<Endpoint>: the response is longer than N bytes"`, as Python 2.3.0).

use std::fmt;
use std::io;

use super::pool::{Phase, SendErrorSource, SendFailure};
use super::proxy::UnsupportedProxy;
use crate::core::retry::FailureKind;
use crate::core::success_words::check_hint;
use crate::error::{Error, OrderStatusUnknownError};

/// The error text of a call on a closed client.
pub(crate) const CLOSED_MESSAGE: &str = "client is closed; create a new client";

/// A failed attempt: what went wrong and how far the request got. Holds no error value or text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TransportFailure {
    /// What went wrong; the read-retry decision (`RetryPolicy::retry_delay`) takes it as is ([`FailureKind::Other`],
    /// never retried, for a closed client, a build failure, no runtime, an unusable proxy and a body over the cap).
    pub(crate) kind: FailureKind,
    /// How far the request got; [`Phase::AfterHandOff`] alone means it may have been sent.
    pub(crate) phase: Phase,
    detail: Detail,
}

/// The SDK's own facts about a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Detail {
    None,
    /// The pool (the client) was closed.
    Closed,
    /// No tokio runtime to run the connection on.
    NoRuntime,
    /// The request could not be built (the reason names no value).
    Build(&'static str),
    /// The body passed this cap (bytes).
    TooLarge(usize),
    /// The SDK's own read timeout or total deadline ended the attempt after the hand-off.
    SdkTimeout,
    /// The `HTTPS_PROXY` setting cannot be used.
    UnsupportedProxy,
}

/// One failure source as the table reads it (see the module documentation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Signal {
    PoolTimeout,
    PoolClosed,
    InvalidUri,
    NoRuntime,
    ConnectTimeout,
    SdkReadTimeout,
    SdkDeadline,
    TooLarge(usize),
    Timeout,
    Parse,
    Incomplete,
    ConnectionClosed,
    Lost,
    Tls,
    UnsupportedProxy,
    Other,
}

/// The SDK's own timeout after the hand-off, the `source()` of a write's unknown outcome. It holds
/// no secret.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SdkTimeout;

impl fmt::Display for SdkTimeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the SDK's read timeout elapsed")
    }
}

impl std::error::Error for SdkTimeout {}

/// The signal of a pool failure source (table rows 1–11).
pub(crate) fn signal_of(error: &SendErrorSource) -> Signal {
    match error {
        SendErrorSource::PoolTimeout => Signal::PoolTimeout,
        SendErrorSource::Closed => Signal::PoolClosed,
        SendErrorSource::InvalidUri => Signal::InvalidUri,
        SendErrorSource::NoRuntime => Signal::NoRuntime,
        SendErrorSource::ConnectTimeout => Signal::ConnectTimeout,
        SendErrorSource::ReadTimeout => Signal::SdkReadTimeout,
        SendErrorSource::Deadline => Signal::SdkDeadline,
        SendErrorSource::TooLarge(cap) => Signal::TooLarge(*cap),
        SendErrorSource::Io(e) => io_signal(e),
        SendErrorSource::Hyper(e) => hyper_signal(e),
    }
}

/// Rows 3–6: an I/O error.
pub(crate) fn io_signal(error: &io::Error) -> Signal {
    if let Some(inner) = error.get_ref() {
        if inner.downcast_ref::<UnsupportedProxy>().is_some() {
            return Signal::UnsupportedProxy;
        }
        if inner.downcast_ref::<rustls::Error>().is_some() {
            return Signal::Tls;
        }
    }
    match error.kind() {
        io::ErrorKind::TimedOut => Signal::Timeout,
        io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::UnexpectedEof
        | io::ErrorKind::NotConnected => Signal::Lost,
        _ => Signal::Other,
    }
}

/// Rows 7–11: a hyper error.
fn hyper_signal(error: &hyper::Error) -> Signal {
    if error.is_timeout() {
        return Signal::Timeout;
    }
    if error.is_parse() || error.is_parse_status() {
        return Signal::Parse;
    }
    if error.is_incomplete_message() {
        return Signal::Incomplete;
    }
    if error.is_canceled() || error.is_closed() || error.is_body_write_aborted() {
        return Signal::ConnectionClosed;
    }
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if let Some(io) = cause.downcast_ref::<io::Error>() {
            return io_signal(io);
        }
        source = cause.source();
    }
    Signal::Other
}

/// The kind of a failure in `phase` with `signal` (the second table).
fn classify(phase: Phase, signal: Signal) -> (FailureKind, Detail) {
    use FailureKind as K;
    // The SDK's own "nothing was sent" facts, only while nothing was sent: after the hand-off they fall through to
    // the unmappable row (network; an unknown outcome for a write).
    if phase != Phase::AfterHandOff {
        match signal {
            Signal::PoolClosed => return (K::Other, Detail::Closed),
            Signal::InvalidUri => return (K::Other, Detail::Build("invalid URL")),
            Signal::NoRuntime => return (K::Other, Detail::NoRuntime),
            Signal::UnsupportedProxy => return (K::Other, Detail::UnsupportedProxy),
            _ => {}
        }
    }
    match phase {
        Phase::PoolWait => (K::PoolTimeout, Detail::None),
        Phase::Connect | Phase::NotHandedOff => match signal {
            Signal::ConnectTimeout | Signal::Timeout => (K::ConnectTimeout, Detail::None),
            _ => (K::ConnectError, Detail::None),
        },
        Phase::AfterHandOff => match signal {
            Signal::SdkReadTimeout | Signal::SdkDeadline => (K::ReadTimeout, Detail::SdkTimeout),
            // Never retried (the same reply would come back): the kind itself says so.
            Signal::TooLarge(cap) => (K::Other, Detail::TooLarge(cap)),
            Signal::Timeout | Signal::ConnectTimeout => (K::ReadTimeout, Detail::None),
            Signal::Parse => (K::RemoteProtocolError, Detail::None),
            Signal::Incomplete | Signal::ConnectionClosed | Signal::Lost => {
                (K::ConnectionReset, Detail::None)
            }
            Signal::Tls
            | Signal::PoolTimeout
            | Signal::Other
            | Signal::PoolClosed
            | Signal::InvalidUri
            | Signal::NoRuntime
            | Signal::UnsupportedProxy => (K::Network, Detail::None),
        },
    }
}

/// The `transport_failures.json` word of a send-time kind (`network`, `other`, ... for the rest).
pub(crate) fn vector_name(kind: FailureKind) -> &'static str {
    match kind {
        FailureKind::ConnectError => "connect_error",
        FailureKind::ConnectTimeout => "connect_timeout",
        FailureKind::PoolTimeout => "pool_timeout",
        FailureKind::ReadTimeout => "read_timeout",
        FailureKind::WriteTimeout => "write_timeout",
        FailureKind::ConnectionReset => "connection_reset",
        FailureKind::RemoteProtocolError => "remote_protocol_error",
        FailureKind::DecodingError => "decoding_error",
        FailureKind::Network => "network",
        FailureKind::RequestTimeout => "request_timeout",
        FailureKind::ServerRateLimit => "server_rate_limit",
        FailureKind::Server => "server",
        FailureKind::Other => "other",
    }
}

/// The kind as the messages say it: `network error` for the unclassified one.
fn what(kind: FailureKind) -> &'static str {
    match kind {
        FailureKind::Network => "network error",
        other => vector_name(other),
    }
}

impl TransportFailure {
    /// A failure of `kind` in `phase` (the in-memory transport of the tests builds these).
    #[cfg(test)]
    pub(crate) fn new(kind: FailureKind, phase: Phase) -> Self {
        Self {
            kind,
            phase,
            detail: Detail::None,
        }
    }

    /// The failure of a pool send, by the tables above.
    pub(crate) fn from_send(failure: &SendFailure) -> Self {
        Self::from_parts(failure.phase, signal_of(&failure.error))
    }

    fn from_parts(phase: Phase, signal: Signal) -> Self {
        let (kind, detail) = classify(phase, signal);
        Self {
            kind,
            phase,
            detail,
        }
    }

    /// A request that could not be built (`reason` names no value): nothing was sent.
    pub(crate) fn build(reason: &'static str) -> Self {
        Self {
            kind: FailureKind::Other,
            phase: Phase::Connect,
            detail: Detail::Build(reason),
        }
    }

    /// Whether the request may have reached the server: only after the hand-off.
    pub(crate) fn sent(&self) -> bool {
        self.phase == Phase::AfterHandOff
    }

    /// The body cap a response passed, if that is the failure.
    pub(crate) fn too_large(&self) -> Option<usize> {
        match self.detail {
            Detail::TooLarge(cap) => Some(cap),
            _ => None,
        }
    }

    /// The error the caller of `endpoint` gets (see the module documentation). Messages name the endpoint and the
    /// kind only.
    pub(crate) fn to_error(self, state_changing: bool, endpoint: &str) -> Error {
        // Configuration errors only while nothing was sent; after the hand-off a write is always unknown.
        if !self.sent() {
            match self.detail {
                Detail::Closed => return Error::configuration(CLOSED_MESSAGE),
                Detail::NoRuntime => {
                    return Error::configuration(&format!(
                        "{endpoint}: no tokio runtime to send the request on; call it inside a tokio runtime or \
                         use the blocking client; nothing was sent"
                    ));
                }
                Detail::Build(reason) => {
                    return Error::configuration(&format!(
                        "{endpoint}: the request could not be built ({reason}); check the access token and \
                         user_agent; nothing was sent"
                    ));
                }
                Detail::UnsupportedProxy => {
                    return Error::configuration(&format!(
                        "{endpoint}: the HTTPS_PROXY setting is not an http:// proxy URL; nothing was sent"
                    ));
                }
                Detail::None | Detail::TooLarge(_) | Detail::SdkTimeout => {}
            }
        }
        if state_changing && self.sent() {
            let hint = check_hint(endpoint);
            let message = match self.detail {
                Detail::TooLarge(cap) => format!(
                    "the response is longer than {cap} bytes; the request may have been executed, check {hint} \
                     before retrying"
                ),
                _ => format!(
                    "{} after the request may have been sent; check {hint} before retrying",
                    what(self.kind)
                ),
            };
            let unknown = OrderStatusUnknownError::new(endpoint, &message, None, None);
            let unknown = if self.detail == Detail::SdkTimeout {
                unknown.with_source(SdkTimeout)
            } else {
                unknown
            };
            return Error::order_status_unknown(unknown);
        }
        match (self.kind, self.detail) {
            (_, Detail::TooLarge(cap)) => Error::network_not_retried(&format!(
                "{endpoint}: the response is longer than {cap} bytes"
            )),
            (FailureKind::PoolTimeout, _) => Error::request_timeout(&format!(
                "{endpoint}: timed out waiting for a free connection; nothing was sent"
            )),
            (FailureKind::ConnectTimeout, _) => {
                Error::request_timeout(&format!("{endpoint}: connect timed out"))
            }
            (FailureKind::ConnectError, _) => {
                Error::network(&format!("{endpoint}: could not connect (connect_error)"))
            }
            (
                FailureKind::ReadTimeout | FailureKind::WriteTimeout | FailureKind::RequestTimeout,
                _,
            ) => Error::request_timeout(&format!("{endpoint}: request timed out")),
            (FailureKind::Network, _) => Error::network(&format!("{endpoint}: network error")),
            (kind, _) => Error::network(&format!("{endpoint}: network error ({})", what(kind))),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )]

    use std::io;

    use super::{Detail, Signal, TransportFailure, classify, io_signal, vector_name};
    use crate::config::ClientConfig;
    use crate::core::retry::{FailureKind, RetryPolicy};
    use crate::net::pool::Phase;
    use crate::net::proxy::UnsupportedProxy;
    use crate::raw::RawValue;
    use crate::testsupport::{load_vectors, object, string};

    use FailureKind as K;
    use Phase as P;
    use Signal as S;

    /// Every row of the failure-kind table at the top of this file: phase, signal → kind, detail.
    const TABLE: &[(Phase, Signal, FailureKind, Detail)] = &[
        // Waiting for a slot: nothing handed to hyper.
        (P::PoolWait, S::PoolTimeout, K::PoolTimeout, Detail::None),
        (P::PoolWait, S::PoolClosed, K::Other, Detail::Closed),
        (P::PoolWait, S::Other, K::PoolTimeout, Detail::None),
        // Building and opening the connection: nothing handed to hyper.
        (
            P::Connect,
            S::InvalidUri,
            K::Other,
            Detail::Build("invalid URL"),
        ),
        (P::Connect, S::NoRuntime, K::Other, Detail::NoRuntime),
        (P::Connect, S::PoolClosed, K::Other, Detail::Closed),
        (
            P::Connect,
            S::ConnectTimeout,
            K::ConnectTimeout,
            Detail::None,
        ),
        (P::Connect, S::Timeout, K::ConnectTimeout, Detail::None),
        (P::Connect, S::Lost, K::ConnectError, Detail::None),
        (P::Connect, S::Tls, K::ConnectError, Detail::None),
        (P::Connect, S::Parse, K::ConnectError, Detail::None),
        (P::Connect, S::Incomplete, K::ConnectError, Detail::None),
        (
            P::Connect,
            S::ConnectionClosed,
            K::ConnectError,
            Detail::None,
        ),
        (P::Connect, S::Other, K::ConnectError, Detail::None),
        // hyper handed the request back unsent.
        (
            P::NotHandedOff,
            S::ConnectionClosed,
            K::ConnectError,
            Detail::None,
        ),
        (
            P::NotHandedOff,
            S::Incomplete,
            K::ConnectError,
            Detail::None,
        ),
        (P::NotHandedOff, S::Lost, K::ConnectError, Detail::None),
        (P::NotHandedOff, S::Other, K::ConnectError, Detail::None),
        (P::NotHandedOff, S::Timeout, K::ConnectTimeout, Detail::None),
        (
            P::NotHandedOff,
            S::ConnectTimeout,
            K::ConnectTimeout,
            Detail::None,
        ),
        (P::NotHandedOff, S::Tls, K::ConnectError, Detail::None),
        (P::NotHandedOff, S::Parse, K::ConnectError, Detail::None),
        // An unusable HTTPS_PROXY setting: refused before any connection, never retried.
        (
            P::Connect,
            S::UnsupportedProxy,
            K::Other,
            Detail::UnsupportedProxy,
        ),
        // After the hand-off: the request may have reached the server.
        (
            P::AfterHandOff,
            S::SdkReadTimeout,
            K::ReadTimeout,
            Detail::SdkTimeout,
        ),
        (
            P::AfterHandOff,
            S::SdkDeadline,
            K::ReadTimeout,
            Detail::SdkTimeout,
        ),
        (
            P::AfterHandOff,
            S::TooLarge(7),
            K::Other,
            Detail::TooLarge(7),
        ),
        (P::AfterHandOff, S::Timeout, K::ReadTimeout, Detail::None),
        (
            P::AfterHandOff,
            S::ConnectTimeout,
            K::ReadTimeout,
            Detail::None,
        ),
        (
            P::AfterHandOff,
            S::Parse,
            K::RemoteProtocolError,
            Detail::None,
        ),
        (
            P::AfterHandOff,
            S::Incomplete,
            K::ConnectionReset,
            Detail::None,
        ),
        (
            P::AfterHandOff,
            S::ConnectionClosed,
            K::ConnectionReset,
            Detail::None,
        ),
        (P::AfterHandOff, S::Lost, K::ConnectionReset, Detail::None),
        (P::AfterHandOff, S::Tls, K::Network, Detail::None),
        (P::AfterHandOff, S::PoolTimeout, K::Network, Detail::None),
        (P::AfterHandOff, S::Other, K::Network, Detail::None),
        // The pool's own "nothing sent" facts cannot happen after the hand-off; should one appear there, it is an
        // unmappable failure: network, and an unknown outcome for a write.
        (P::AfterHandOff, S::PoolClosed, K::Network, Detail::None),
        (P::AfterHandOff, S::InvalidUri, K::Network, Detail::None),
        (P::AfterHandOff, S::NoRuntime, K::Network, Detail::None),
        (
            P::AfterHandOff,
            S::UnsupportedProxy,
            K::Network,
            Detail::None,
        ),
    ];

    #[test]
    fn every_row_of_the_failure_kind_table() {
        for &(phase, signal, kind, detail) in TABLE {
            assert_eq!(
                classify(phase, signal),
                (kind, detail),
                "{phase:?} {signal:?}"
            );
        }
    }

    #[test]
    fn io_error_kinds_map_to_signals() {
        for (kind, signal) in [
            (io::ErrorKind::TimedOut, S::Timeout),
            (io::ErrorKind::ConnectionReset, S::Lost),
            (io::ErrorKind::ConnectionAborted, S::Lost),
            (io::ErrorKind::BrokenPipe, S::Lost),
            (io::ErrorKind::UnexpectedEof, S::Lost),
            (io::ErrorKind::NotConnected, S::Lost),
            (io::ErrorKind::ConnectionRefused, S::Other),
            (io::ErrorKind::InvalidData, S::Other),
            (io::ErrorKind::Other, S::Other),
        ] {
            assert_eq!(io_signal(&io::Error::from(kind)), signal, "{kind:?}");
        }
        let tls = io::Error::new(
            io::ErrorKind::InvalidData,
            rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer),
        );
        assert_eq!(io_signal(&tls), S::Tls);
        let proxy = io::Error::new(io::ErrorKind::InvalidInput, UnsupportedProxy);
        assert_eq!(io_signal(&proxy), S::UnsupportedProxy);
    }

    #[test]
    fn an_unusable_proxy_setting_is_a_configuration_error_that_names_no_value() {
        let f = TransportFailure::from_parts(P::Connect, S::UnsupportedProxy);
        assert!(!f.sent());
        assert!(!f.kind.retried());
        for state_changing in [true, false] {
            let err = f.to_error(state_changing, "PlaceOrder");
            assert!(err.is_configuration(), "{err:?}");
            assert_eq!(K::of_error(&err), K::Other);
            assert_eq!(
                err.to_string(),
                "PlaceOrder: the HTTPS_PROXY setting is not an http:// proxy URL; nothing was sent"
            );
        }
    }

    #[test]
    fn the_nothing_sent_facts_after_the_hand_off_are_an_unknown_outcome_for_a_write() {
        for signal in [
            S::PoolClosed,
            S::InvalidUri,
            S::NoRuntime,
            S::UnsupportedProxy,
        ] {
            let f = TransportFailure::from_parts(P::AfterHandOff, signal);
            assert!(
                f.to_error(true, "PlaceOrder").is_order_status_unknown(),
                "{signal:?}"
            );
            assert!(f.to_error(false, "Limits").is_network(), "{signal:?}");
        }
    }

    #[test]
    fn only_a_failure_after_the_hand_off_counts_as_sent() {
        for phase in [P::PoolWait, P::Connect, P::NotHandedOff] {
            assert!(!TransportFailure::new(K::ConnectError, phase).sent());
        }
        assert!(TransportFailure::new(K::Network, P::AfterHandOff).sent());
    }

    #[test]
    fn a_write_failure_after_the_hand_off_is_always_an_unknown_outcome() {
        for &(phase, signal, _, _) in TABLE {
            let f = TransportFailure::from_parts(phase, signal);
            let err = f.to_error(true, "PlaceOrder");
            if phase == P::AfterHandOff {
                assert!(
                    err.is_order_status_unknown(),
                    "{phase:?} {signal:?}: {err:?}"
                );
                assert!(
                    err.to_string().contains("check orders() before retrying"),
                    "{err}"
                );
            } else {
                assert!(
                    !err.is_order_status_unknown(),
                    "{phase:?} {signal:?}: {err:?}"
                );
            }
        }
        let gtt =
            TransportFailure::new(K::ReadTimeout, P::AfterHandOff).to_error(true, "PlaceGTTOrder");
        assert!(
            gtt.to_string()
                .contains("check pending_gtts() before retrying"),
            "{gtt}"
        );
    }

    #[test]
    fn a_read_maps_timeouts_to_request_timeout_and_the_rest_to_network() {
        for (kind, phase, timeout) in [
            (K::PoolTimeout, P::PoolWait, true),
            (K::ConnectTimeout, P::Connect, true),
            (K::ConnectError, P::Connect, false),
            (K::ConnectError, P::NotHandedOff, false),
            (K::ReadTimeout, P::AfterHandOff, true),
            (K::WriteTimeout, P::AfterHandOff, true),
            (K::ConnectionReset, P::AfterHandOff, false),
            (K::RemoteProtocolError, P::AfterHandOff, false),
            (K::DecodingError, P::AfterHandOff, false),
            (K::Network, P::AfterHandOff, false),
        ] {
            let err = TransportFailure::new(kind, phase).to_error(false, "Limits");
            assert_eq!(err.is_request_timeout(), timeout, "{kind:?}: {err:?}");
            assert_eq!(err.is_network(), !timeout, "{kind:?}: {err:?}");
            assert!(err.to_string().starts_with("Limits: "), "{err}");
            assert!(std::error::Error::source(&err).is_none());
        }
    }

    #[test]
    fn messages_name_the_endpoint_and_the_kind_only() {
        let cases = [
            (
                K::PoolTimeout,
                P::PoolWait,
                false,
                "Limits: timed out waiting for a free connection; nothing was sent",
            ),
            (
                K::PoolTimeout,
                P::PoolWait,
                true,
                "PlaceOrder: timed out waiting for a free connection; nothing was sent",
            ),
            (
                K::ConnectTimeout,
                P::Connect,
                true,
                "PlaceOrder: connect timed out",
            ),
            (
                K::ConnectError,
                P::Connect,
                true,
                "PlaceOrder: could not connect (connect_error)",
            ),
            (
                K::ReadTimeout,
                P::AfterHandOff,
                false,
                "Limits: request timed out",
            ),
            (
                K::ConnectionReset,
                P::AfterHandOff,
                false,
                "Limits: network error (connection_reset)",
            ),
            (
                K::ConnectionReset,
                P::AfterHandOff,
                true,
                "PlaceOrder: order status unknown: connection_reset after the request may have been sent; check orders() before retrying",
            ),
        ];
        for (kind, phase, state_changing, text) in cases {
            let endpoint = if state_changing {
                "PlaceOrder"
            } else {
                "Limits"
            };
            let err = TransportFailure::new(kind, phase).to_error(state_changing, endpoint);
            assert_eq!(err.to_string(), text);
        }
    }

    #[test]
    fn the_sdk_timeout_after_the_hand_off_is_the_source_of_a_write_unknown_only() {
        let f = TransportFailure::from_parts(P::AfterHandOff, S::SdkReadTimeout);
        let err = f.to_error(true, "PlaceOrder");
        let source = std::error::Error::source(&err).expect("a source");
        assert_eq!(source.to_string(), "the SDK's read timeout elapsed");
        assert!(std::error::Error::source(&f.to_error(false, "Limits")).is_none());
        let other =
            TransportFailure::new(K::ConnectionReset, P::AfterHandOff).to_error(true, "PlaceOrder");
        assert!(std::error::Error::source(&other).is_none());
    }

    #[test]
    fn a_body_over_the_cap_is_never_retried_and_names_the_cap() {
        let f = TransportFailure::from_parts(P::AfterHandOff, S::TooLarge(33_554_432));
        assert_eq!(f.too_large(), Some(33_554_432));
        assert_eq!(f.kind, K::Other, "one source of truth: the kind itself");
        let policy = RetryPolicy::new(&ClientConfig::default());
        assert_eq!(policy.retry_delay(0, None, f.kind, false), None);
        let read = f.to_error(false, "Limits");
        assert!(read.is_network());
        assert_eq!(
            read.to_string(),
            "Limits: the response is longer than 33554432 bytes"
        );
        // The error → kind mapping cannot retry it either, while another network error stays retried.
        assert_eq!(K::of_error(&read), K::Other);
        assert_eq!(policy.retry_delay(0, None, K::of_error(&read), false), None);
        let copy = read.clone();
        assert_eq!(K::of_error(&copy), K::Other);
        let reset =
            TransportFailure::new(K::ConnectionReset, P::AfterHandOff).to_error(false, "Limits");
        assert_eq!(K::of_error(&reset), K::Network);
        let write = f.to_error(true, "PlaceOrder");
        assert!(write.is_order_status_unknown());
        assert_eq!(
            write.to_string(),
            "PlaceOrder: order status unknown: the response is longer than 33554432 bytes; the request may have been executed, check orders() before retrying"
        );
    }

    #[test]
    fn closed_build_and_runtime_failures_are_configuration_errors_never_retried() {
        for signal in [S::PoolClosed, S::InvalidUri, S::NoRuntime] {
            let f = TransportFailure::from_parts(P::Connect, signal);
            assert!(!f.kind.retried(), "{signal:?}");
            assert!(!f.sent());
            for state_changing in [true, false] {
                let err = f.to_error(state_changing, "PlaceOrder");
                assert!(err.is_configuration(), "{signal:?}: {err:?}");
            }
        }
        let closed =
            TransportFailure::from_parts(P::PoolWait, S::PoolClosed).to_error(true, "PlaceOrder");
        assert_eq!(closed.to_string(), "client is closed; create a new client");
        let build = TransportFailure::build("invalid URL").to_error(true, "PlaceOrder");
        assert_eq!(
            build.to_string(),
            "PlaceOrder: the request could not be built (invalid URL); check the access token and user_agent; nothing was sent"
        );
    }

    #[test]
    fn vector_names_of_the_send_time_kinds() {
        for (kind, name) in [
            (K::ConnectError, "connect_error"),
            (K::ConnectTimeout, "connect_timeout"),
            (K::PoolTimeout, "pool_timeout"),
            (K::ReadTimeout, "read_timeout"),
            (K::WriteTimeout, "write_timeout"),
            (K::ConnectionReset, "connection_reset"),
            (K::RemoteProtocolError, "remote_protocol_error"),
            (K::DecodingError, "decoding_error"),
            (K::Network, "network"),
            (K::Other, "other"),
        ] {
            assert_eq!(vector_name(kind), name);
        }
    }

    /// `transport_failures.json` at the mapping level: every case whose failure is a Rust kind gives the expected
    /// error class, and the retry schedule sends exactly the vector's number of requests. The caller-hook and
    /// interrupt cases have no Rust kind (no caller hook or injected transport; a cancellation is a dropped future,
    /// which the engine's tests cover).
    #[test]
    fn transport_failures_vector_at_the_mapping_level() {
        let file = load_vectors("transport_failures.json");
        let policy = RetryPolicy::new(&ClientConfig::default());
        let mut checked = 0;
        let mut skipped = Vec::new();
        for case in &file.cases {
            let input = object(&case.input);
            let expected = object(&case.expected);
            let (endpoint, state_changing) = match string(input.get("call").unwrap()) {
                "place_order" => ("PlaceOrder", true),
                "cancel_order" => ("CancelOrder", true),
                "request_order_book_state_changing" => ("OrderBook", true),
                "place_gtt" => ("PlaceGTTOrder", true),
                "modify_gtt" => ("ModifyGTTOrder", true),
                "cancel_gtt" => ("CancelGTTOrder", true),
                "limits" => ("Limits", false),
                other => panic!("{}: unknown call {other}", case.name),
            };
            let failure = string(input.get("failure").unwrap());
            let (kind, phase) = match failure {
                "connect_error" => (K::ConnectError, P::Connect),
                "connect_timeout" => (K::ConnectTimeout, P::Connect),
                "pool_timeout" => (K::PoolTimeout, P::PoolWait),
                "read_timeout" => (K::ReadTimeout, P::AfterHandOff),
                "write_timeout" => (K::WriteTimeout, P::AfterHandOff),
                "connection_reset" => (K::ConnectionReset, P::AfterHandOff),
                "remote_protocol_error" => (K::RemoteProtocolError, P::AfterHandOff),
                "decoding_error" => (K::DecodingError, P::AfterHandOff),
                "hook_exception" | "hook_sdk_error" | "keyboard_interrupt" => {
                    skipped.push(case.name.clone());
                    continue;
                }
                other => panic!("{}: unknown failure {other}", case.name),
            };
            assert_eq!(vector_name(kind), failure);
            let f = TransportFailure::new(kind, phase);
            let err = f.to_error(state_changing, endpoint);
            let error = string(expected.get("error").unwrap());
            assert_eq!(err.contract_name(), error, "{}", case.name);
            let requests: u32 = match expected.get("requests").unwrap() {
                RawValue::Number(n) => n.as_str().parse().unwrap(),
                other => panic!("{other:?}"),
            };
            let mut attempts = 1;
            while policy
                .retry_delay(attempts - 1, None, f.kind, state_changing)
                .is_some()
            {
                attempts += 1;
            }
            assert_eq!(attempts, requests, "{}", case.name);
            if error == "OrderStatusUnknownError" && endpoint.contains("GTT") {
                assert!(err.to_string().contains("pending_gtts()"), "{}", case.name);
            }
            checked += 1;
        }
        assert_eq!(checked, 32, "{skipped:?}");
        assert_eq!(skipped.len(), 13, "{skipped:?}");
    }
}
