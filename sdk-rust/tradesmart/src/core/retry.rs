//! Read retries (contract §5.1): which failures of a read are retried, how often, and the delay before each retry;
//! and the `Retry-After` header of a server 429. Sans-IO: the client engine sleeps, the transport
//! maps its failures to a [`FailureKind`].
//!
//! | Item | Rule |
//! |---|---|
//! | Retried | a read whose attempt failed with a transport failure (connect, pool or read/write timeout, reset, protocol, decoding), a `NetworkError`, a `RequestTimeoutError`, a server 429 `RateLimitError` or a `ServerError` |
//! | Never retried | a state-changing call (contract §5.2), every other error, the client's own rate-limit refusal (§3.4) |
//! | Count | `max_retries` retries (default 2: three attempts) |
//! | Delay | with a `retry_after`: `min(cap, retry_after)`, no jitter; else `min(cap, base · 2^attempt) · (0.5 + U/2)`, `U` uniform in [0, 1), `attempt` 0-based |

use std::hash::{BuildHasher, Hasher, RandomState};
use std::time::Duration;

use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};

use crate::config::ClientConfig;
use crate::core::decimal::parse_decimal_text;
use crate::core::fields::py_strip;
use crate::error::Error;

/// What one attempt of a call failed with, as far as the read-retry decision (§5.1) is concerned. The first group
/// is the send-time kinds of `transport_failures.json` that a Rust client can meet (it has no caller hook or
/// injected transport, and a caller's cancellation is a dropped future, so the vectors' `hook_exception`,
/// `hook_sdk_error` and `keyboard_interrupt` have no kind); the transport maps its failures to them. The
/// second group is the error classes of `retry_schedule.json` for a failure that is not a send-time one, such as a
/// classified response ([`FailureKind::of_error`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailureKind {
    /// A refused connection, a DNS or a TLS failure before sending: nothing reached the server.
    ConnectError,
    /// A connect that timed out: nothing reached the server.
    ConnectTimeout,
    /// A connection slot that did not come free in time: nothing was sent.
    PoolTimeout,
    /// A response that did not arrive in time: the request may have been executed.
    ReadTimeout,
    /// A request that could not be written in time: it may have been executed.
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "a contract failure kind hyper never reports apart; tests and vectors name it"
        )
    )]
    WriteTimeout,
    /// A connection reset by the peer: the request may have been executed.
    ConnectionReset,
    /// A server that broke the HTTP protocol: the request may have been executed.
    RemoteProtocolError,
    /// A response body that could not be decoded: the request may have been executed.
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "a contract failure kind hyper never reports apart; tests and vectors name it"
        )
    )]
    DecodingError,
    /// A `NetworkError` not classified more precisely.
    Network,
    /// A `RequestTimeoutError` not classified more precisely.
    RequestTimeout,
    /// A server HTTP 429 `RateLimitError` (the client's own limiter refuses before the attempt: [`Self::Other`]).
    ServerRateLimit,
    /// A `ServerError` (HTTP 5xx on a read).
    Server,
    /// Any other failure (an API error, a parse error, the client's own rate-limit refusal, ...): never retried.
    Other,
}

impl FailureKind {
    /// The kind of an SDK error that is not a send-time failure: a `NetworkError`, a `RequestTimeoutError`, a
    /// `ServerError` and a server 429 `RateLimitError` (one with an HTTP status) are retried kinds; every other error,
    /// the client limiter's `RateLimitError` (no HTTP status) included, is [`Self::Other`], and so is a `NetworkError`
    /// marked not retried (a response over the body cap, which the same request would meet again).
    pub(crate) fn of_error(err: &Error) -> Self {
        match err {
            Error::Network(e) if !e.retryable => Self::Other,
            Error::Network(_) => Self::Network,
            Error::RequestTimeout(_) => Self::RequestTimeout,
            Error::Server(_) => Self::Server,
            Error::RateLimit(e) if e.api.http_status.is_some() => Self::ServerRateLimit,
            _ => Self::Other,
        }
    }

    /// Whether a read that failed with this kind may be retried (attempts permitting).
    pub(crate) fn retried(self) -> bool {
        !matches!(self, Self::Other)
    }
}

/// The read-retry schedule of one client: settings only, safe for concurrent use.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RetryPolicy {
    /// How many times a read is retried (`ClientConfig::max_retries`).
    max_retries: u32,
    /// `ClientConfig::backoff_base`.
    base: Duration,
    /// `ClientConfig::backoff_cap`.
    cap: Duration,
    /// A uniform integer in `[0, n)` for `n > 0` (the back-off jitter; tests pin it).
    jitter: fn(u64) -> u64,
}

impl RetryPolicy {
    /// The schedule of a validated configuration, with a random jitter.
    pub(crate) fn new(config: &ClientConfig) -> Self {
        Self {
            max_retries: config.max_retries,
            base: config.backoff_base,
            cap: config.backoff_cap,
            jitter: random_below,
        }
    }

    /// The same schedule with a pinned jitter (tests only).
    #[cfg(test)]
    pub(crate) fn with_jitter(mut self, jitter: fn(u64) -> u64) -> Self {
        self.jitter = jitter;
        self
    }

    /// Whether a call whose attempt `attempt` (0-based: the first call is attempt 0) failed with `kind` is tried
    /// again, and after how long: `None` for no retry. A state-changing call is never retried (contract §5.2), so a
    /// caller cannot retry one by mistake; a read is retried while `attempt < max_retries` and `kind` is retried.
    ///
    /// The delay is `retry_after` capped at `backoff_cap`, with no jitter, when it is known (a negative or non-finite
    /// value cannot be a `Duration`: the header reader gives zero, "now", for a negative one and nothing for a
    /// non-finite one); else `min(cap, base · 2^attempt) · (0.5 + U/2)` with `U` uniform in [0, 1), that is at least
    /// half of `min(cap, base · 2^attempt)` (rounded up to the nanosecond) and below it.
    pub(crate) fn retry_delay(
        &self,
        attempt: u32,
        retry_after: Option<Duration>,
        kind: FailureKind,
        state_changing: bool,
    ) -> Option<Duration> {
        if state_changing || attempt >= self.max_retries || !kind.retried() {
            return None;
        }
        if let Some(after) = retry_after {
            return Some(after.min(self.cap));
        }
        let ceiling = 1u32
            .checked_shl(attempt)
            .and_then(|factor| self.base.checked_mul(factor))
            .map_or(self.cap, |backoff| backoff.min(self.cap));
        let ceiling = u64::try_from(ceiling.as_nanos()).unwrap_or(u64::MAX);
        let low = ceiling - ceiling / 2;
        let span = ceiling - low;
        let jitter = match span.checked_sub(1) {
            Some(highest) => (self.jitter)(span).min(highest),
            None => 0,
        };
        Some(Duration::from_nanos(low + jitter))
    }
}

/// A uniform-enough integer in `[0, n)` (`0` for `n == 0`) for the back-off jitter, not for security: a SipHash of
/// `n` under a fresh [`RandomState`], whose keys the standard library seeds from the OS once per thread and then
/// changes for every new state. No dependency and no shared state.
pub(crate) fn random_below(n: u64) -> u64 {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(n);
    hasher.finish().checked_rem(n).unwrap_or(0)
}

/// The `Retry-After` header of a response (contract §5.1): only on an HTTP 429, and only as a number of seconds
/// (Python's `float()` of the stripped text: an optional sign, digits with an optional point, an optional exponent).
/// An HTTP date, `nan`, `inf`, a number too large for a double, any other text or a missing header give `None`. A
/// negative number is zero (a `Duration` cannot be negative; the delay is "now" either way); a finite number beyond
/// the `Duration` range saturates (the delay caps it anyway). Exact to the nanosecond while the value fits a
/// [`Decimal`].
pub(crate) fn retry_after_header(http_status: u16, header: Option<&str>) -> Option<Duration> {
    if http_status != 429 {
        return None;
    }
    let text = py_strip(header?);
    if let Some(seconds) = parse_decimal_text(text) {
        return Some(duration_from_seconds(seconds));
    }
    // Beyond a Decimal's range or precision (or not a number at all): the double that Python reads decides.
    let seconds: f64 = text.parse().ok()?;
    if !seconds.is_finite() {
        return None;
    }
    if seconds <= 0.0 {
        return Some(Duration::ZERO);
    }
    Some(Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX))
}

/// `seconds` as a duration rounded to the nearest nanosecond (half to even): zero for a negative value, saturating at
/// [`Duration::MAX`].
pub(crate) fn duration_from_seconds(seconds: Decimal) -> Duration {
    if seconds.is_sign_negative() {
        return Duration::ZERO;
    }
    let whole = seconds.trunc();
    let Some(secs) = whole.to_u64() else {
        return Duration::MAX;
    };
    let nanos = seconds
        .checked_sub(whole)
        .and_then(|fraction| fraction.checked_mul(Decimal::from(1_000_000_000u32)))
        .map(|n| n.round_dp_with_strategy(0, RoundingStrategy::MidpointNearestEven))
        .and_then(|n| n.to_u64())
        .unwrap_or(0);
    Duration::from_secs(secs).saturating_add(Duration::from_nanos(nanos))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;
    use crate::error::{ApiError, RateLimitError, ResponseParseError};

    const ALL: [FailureKind; 13] = [
        FailureKind::ConnectError,
        FailureKind::ConnectTimeout,
        FailureKind::PoolTimeout,
        FailureKind::ReadTimeout,
        FailureKind::WriteTimeout,
        FailureKind::ConnectionReset,
        FailureKind::RemoteProtocolError,
        FailureKind::DecodingError,
        FailureKind::Network,
        FailureKind::RequestTimeout,
        FailureKind::ServerRateLimit,
        FailureKind::Server,
        FailureKind::Other,
    ];

    fn policy(change: impl FnOnce(&mut ClientConfig)) -> RetryPolicy {
        let mut config = ClientConfig::default();
        change(&mut config);
        RetryPolicy::new(&config)
    }

    fn api(status: Option<u16>) -> ApiError {
        ApiError::new("failed", "GetQuotes", status, None, None, None)
    }

    #[test]
    fn every_kind_but_other_is_retried() {
        for kind in ALL {
            assert_eq!(kind.retried(), kind != FailureKind::Other, "{kind:?}");
        }
    }

    #[test]
    fn the_kind_of_an_sdk_error() {
        let cases = [
            (Error::network("x"), FailureKind::Network),
            (Error::request_timeout("x"), FailureKind::RequestTimeout),
            (Error::server(api(Some(502))), FailureKind::Server),
            (
                Error::rate_limit(RateLimitError::new(api(Some(429)), None)),
                FailureKind::ServerRateLimit,
            ),
            // The client's own limiter: refused before the attempt, never retried (contract §3.4).
            (
                Error::rate_limit(RateLimitError::new(api(None), Some(Duration::from_secs(1)))),
                FailureKind::Other,
            ),
            (Error::api(api(Some(200))), FailureKind::Other),
            (Error::authentication(api(Some(401))), FailureKind::Other),
            (Error::not_found(api(Some(404))), FailureKind::Other),
            (Error::order_rejected(api(Some(200))), FailureKind::Other),
            (
                Error::response_parse(ResponseParseError::new("x", "GetQuotes", Some(200), "")),
                FailureKind::Other,
            ),
            (Error::configuration("x"), FailureKind::Other),
        ];
        for (err, want) in cases {
            assert_eq!(FailureKind::of_error(&err), want, "{err:?}");
        }
    }

    #[test]
    fn a_state_changing_call_is_never_retried() {
        let p = policy(|c| c.max_retries = 5);
        for kind in ALL {
            assert_eq!(p.retry_delay(0, None, kind, true), None, "{kind:?}");
            assert_eq!(
                p.retry_delay(0, Some(Duration::ZERO), kind, true),
                None,
                "{kind:?}"
            );
        }
    }

    #[test]
    fn a_read_is_retried_while_attempts_remain() {
        let p = policy(|_| {});
        assert!(
            p.retry_delay(0, None, FailureKind::ReadTimeout, false)
                .is_some()
        );
        assert!(
            p.retry_delay(1, None, FailureKind::ReadTimeout, false)
                .is_some()
        );
        assert_eq!(
            p.retry_delay(2, None, FailureKind::ReadTimeout, false),
            None
        );
        assert_eq!(p.retry_delay(0, None, FailureKind::Other, false), None);
        let p = policy(|c| c.max_retries = 0);
        assert_eq!(p.retry_delay(0, None, FailureKind::Network, false), None);
    }

    #[test]
    fn retry_after_is_capped_without_jitter() {
        let mut p = policy(|_| {});
        p.jitter = |n| n - 1;
        let d = |s| p.retry_delay(0, Some(s), FailureKind::ServerRateLimit, false);
        assert_eq!(d(Duration::from_secs(2)), Some(Duration::from_secs(2)));
        assert_eq!(d(Duration::ZERO), Some(Duration::ZERO));
        assert_eq!(d(Duration::from_secs(120)), Some(Duration::from_secs(8)));
        assert_eq!(d(Duration::MAX), Some(Duration::from_secs(8)));
    }

    #[test]
    fn the_backoff_doubles_up_to_the_cap() {
        let mut p = policy(|c| c.max_retries = u32::MAX);
        p.jitter = |_| 0;
        let low = |attempt| p.retry_delay(attempt, None, FailureKind::Network, false);
        assert_eq!(low(0), Some(Duration::from_millis(250)));
        assert_eq!(low(1), Some(Duration::from_millis(500)));
        assert_eq!(low(4), Some(Duration::from_secs(4)));
        assert_eq!(low(5), Some(Duration::from_secs(4)));
        // Far past any overflow of base * 2^attempt: the cap.
        assert_eq!(low(31), Some(Duration::from_secs(4)));
        assert_eq!(low(32), Some(Duration::from_secs(4)));
        assert_eq!(low(u32::MAX - 1), Some(Duration::from_secs(4)));
        p.jitter = |n| n - 1;
        let high = |attempt| p.retry_delay(attempt, None, FailureKind::Network, false);
        assert_eq!(high(0), Some(Duration::from_nanos(499_999_999)));
        assert_eq!(high(64), Some(Duration::from_nanos(7_999_999_999)));
    }

    #[test]
    fn an_odd_ceiling_keeps_the_lower_half_inclusive() {
        let mut p = policy(|c| {
            c.backoff_base = Duration::from_nanos(3);
            c.backoff_cap = Duration::from_nanos(3);
        });
        p.jitter = |_| 0;
        assert_eq!(
            p.retry_delay(0, None, FailureKind::Server, false),
            Some(Duration::from_nanos(2))
        );
        let mut p = policy(|c| {
            c.backoff_base = Duration::from_nanos(1);
            c.backoff_cap = Duration::from_nanos(1);
        });
        p.jitter = |_| panic!("no jitter for an empty span");
        assert_eq!(
            p.retry_delay(0, None, FailureKind::Server, false),
            Some(Duration::from_nanos(1))
        );
    }

    #[test]
    fn the_default_jitter_stays_in_its_range_and_varies() {
        let p = policy(|_| {});
        let mut seen = std::collections::HashSet::new();
        for _ in 0..1000 {
            let d = p.retry_delay(1, None, FailureKind::Network, false).unwrap();
            assert!(
                d >= Duration::from_millis(500) && d < Duration::from_secs(1),
                "{d:?}"
            );
            seen.insert(d);
        }
        assert!(seen.len() > 900, "only {} distinct delays", seen.len());
    }

    #[test]
    fn retry_after_header_reads_seconds_only_on_a_429() {
        let h = |s| retry_after_header(429, Some(s));
        assert_eq!(h("3"), Some(Duration::from_secs(3)));
        assert_eq!(h("+3"), Some(Duration::from_secs(3)));
        assert_eq!(h("\t1.5 \n"), Some(Duration::from_millis(1500)));
        assert_eq!(h("0.1"), Some(Duration::from_millis(100)));
        assert_eq!(h(".5"), Some(Duration::from_millis(500)));
        assert_eq!(h("2."), Some(Duration::from_secs(2)));
        assert_eq!(h("1e1"), Some(Duration::from_secs(10)));
        assert_eq!(h("1.0000000004"), Some(Duration::from_secs(1)));
        assert_eq!(h("1.0000000006"), Some(Duration::from_nanos(1_000_000_001)));
        assert_eq!(h("0.9999999999"), Some(Duration::from_secs(1)));
        // A negative value means "now": a Duration cannot be negative.
        assert_eq!(h("-5"), Some(Duration::ZERO));
        assert_eq!(h("-0"), Some(Duration::ZERO));
        // Finite but beyond any Duration: saturates (the delay caps it anyway).
        assert_eq!(h("1e30"), Some(Duration::MAX));
        assert_eq!(h("1e300"), Some(Duration::MAX));
        assert_eq!(h("-1e300"), Some(Duration::ZERO));
        assert_eq!(h("1e-300"), Some(Duration::ZERO));
        for bad in [
            "",
            " ",
            "nan",
            "NaN",
            "inf",
            "-inf",
            "Infinity",
            "1e500",
            "3 s",
            "1_0",
            "0x10",
            "Wed, 21 Oct 2026 07:28:00 GMT",
            "\u{0663}",
        ] {
            assert_eq!(h(bad), None, "{bad:?}");
        }
        assert_eq!(retry_after_header(429, None), None);
        assert_eq!(retry_after_header(503, Some("3")), None);
        assert_eq!(retry_after_header(200, Some("3")), None);
    }

    #[test]
    fn seconds_convert_to_the_nearest_nanosecond() {
        let s = |t: &str| duration_from_seconds(t.parse().unwrap());
        assert_eq!(s("2"), Duration::from_secs(2));
        assert_eq!(s("0.25"), Duration::from_millis(250));
        assert_eq!(s("-5"), Duration::ZERO);
        assert_eq!(s("0.0000000005"), Duration::ZERO);
        assert_eq!(s("0.0000000015"), Duration::from_nanos(2));
        assert_eq!(s("18446744073709551615.999999999"), Duration::MAX);
        assert_eq!(s("18446744073709551616"), Duration::MAX);
        assert_eq!(s("79228162514264337593543950335"), Duration::MAX);
    }
}
