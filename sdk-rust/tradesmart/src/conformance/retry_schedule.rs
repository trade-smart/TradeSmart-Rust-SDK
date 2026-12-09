//! `retry_schedule.json`: the delay before a read's retry (the jitter pinned at both ends of its range), the retry
//! decision by error class through [`FailureKind::of_error`] and [`RetryPolicy::retry_delay`], and the `Retry-After`
//! header through [`retry_after_header`].
//!
//! A Rust [`Duration`] cannot be negative or non-finite, so two inputs reach the SDK in the only form a Rust caller has
//! for them: a delay case's `NaN` / `Infinity` retry-after is no retry-after at all (the vector expects the back-off
//! for it), and a negative number of seconds is zero ("now", the delay the vector expects for it). One header case
//! is adapted for the same reason (pinned in [`ADAPTED`]): Python keeps `-5` on the error, Rust has zero.

use super::skips;
use std::time::Duration;

use crate::config::ClientConfig;
use crate::core::decimal::parse_decimal_text;
use crate::core::retry::{FailureKind, RetryPolicy, duration_from_seconds, retry_after_header};
use crate::error::{ApiError, Error, RateLimitError, ResponseParseError};
use crate::raw::{RawObject, RawValue};
use crate::testsupport::{load_vectors, object, string};

/// The cases whose expected value a Rust `Duration` cannot hold, with what the SDK gives instead and why.
pub(super) const ADAPTED: [(&str, &str); 1] = [(
    "retry_after_header_negative_is_kept",
    "a Duration cannot be negative: -5 seconds is zero, the delay the contract gives a negative value",
)];

fn number<'a>(o: &'a RawObject, key: &str) -> &'a str {
    match o.get(key) {
        Some(RawValue::Number(n)) => n.as_str(),
        other => panic!("{key} is {other:?}, want a number"),
    }
}

fn seconds(o: &RawObject, key: &str) -> Duration {
    let text = number(o, key);
    duration_from_seconds(parse_decimal_text(text).unwrap_or_else(|| panic!("{key}: {text}")))
}

fn uint(o: &RawObject, key: &str) -> u32 {
    number(o, key).parse().unwrap()
}

fn boolean(o: &RawObject, key: &str) -> bool {
    match o.get(key) {
        Some(RawValue::Bool(b)) => *b,
        other => panic!("{key} is {other:?}, want a bool"),
    }
}

/// A delay case's retry-after: null, a number of seconds, or the strings `NaN` and `Infinity` (none in Rust).
fn retry_after(o: &RawObject) -> Option<Duration> {
    match o.get("retry_after").unwrap() {
        RawValue::Null => None,
        RawValue::String(s) => {
            assert!(s == "NaN" || s == "Infinity", "retry_after {s:?}");
            None
        }
        RawValue::Number(_) => Some(seconds(o, "retry_after")),
        other => panic!("retry_after is {other:?}"),
    }
}

/// An SDK error of the vector's class; a `RateLimitError` is a server 429.
fn error_of_class(class: &str) -> Error {
    let api = |status| ApiError::new("failed", "Limits", Some(status), None, None, None);
    match class {
        "APIError" => Error::api(api(200)),
        "AuthenticationError" => Error::authentication(api(401)),
        "NetworkError" => Error::network("connection refused"),
        "NotFoundError" => Error::not_found(api(404)),
        "RateLimitError" => Error::rate_limit(RateLimitError::new(api(429), None)),
        "RequestTimeoutError" => Error::request_timeout("read timed out"),
        "ResponseParseError" => Error::response_parse(ResponseParseError::new(
            "bad body",
            "Limits",
            Some(200),
            "x",
        )),
        "ServerError" => Error::server(api(502)),
        other => panic!("unknown error class {other:?}"),
    }
}

fn check_delay(name: &str, input: &RawObject, expected: &RawObject) {
    let attempt = uint(input, "attempt");
    let config = ClientConfig {
        backoff_base: seconds(input, "base"),
        backoff_cap: seconds(input, "cap"),
        max_retries: attempt + 1, // the delay cases are about the delay, not the count
        ..ClientConfig::default()
    };
    let low = seconds(expected, "min");
    let high = seconds(expected, "max");
    let lowest: fn(u64) -> u64 = |_| 0;
    let highest: fn(u64) -> u64 = |n| n - 1;
    for (which, jitter) in [("lowest", lowest), ("highest", highest)] {
        let policy = RetryPolicy::new(&config).with_jitter(jitter);
        let got = policy
            .retry_delay(
                attempt,
                retry_after(input),
                FailureKind::ConnectError,
                false,
            )
            .unwrap_or_else(|| panic!("{name}, {which} jitter: no retry"));
        if low == high {
            assert_eq!(got, low, "{name}, {which} jitter");
        } else {
            assert!(got >= low && got < high, "{name}, {which} jitter: {got:?}");
            if which == "lowest" {
                assert_eq!(got, low, "{name}: the lowest jitter is the minimum");
            }
        }
    }
}

fn check_should_retry(name: &str, input: &RawObject, expected: &RawObject) {
    let config = ClientConfig {
        max_retries: uint(input, "max_retries"),
        ..ClientConfig::default()
    };
    let kind = FailureKind::of_error(&error_of_class(string(input.get("error").unwrap())));
    let got = RetryPolicy::new(&config)
        .retry_delay(
            uint(input, "attempt"),
            None,
            kind,
            boolean(input, "state_changing"),
        )
        .is_some();
    assert_eq!(got, boolean(expected, "retry"), "{name}");
}

fn check_header(name: &str, input: &RawObject, expected: &RawObject) {
    let header = match input.get("header").unwrap() {
        RawValue::Null => None,
        v => Some(string(v)),
    };
    let status = u16::try_from(uint(input, "http_status")).unwrap();
    let got = retry_after_header(status, header);
    let want = match expected.get("retry_after").unwrap() {
        RawValue::Null => None,
        _ => Some(seconds(expected, "retry_after")),
    };
    if let Some((_, reason)) = ADAPTED.iter().find(|(n, _)| *n == name) {
        assert_eq!(number(expected, "retry_after"), "-5.0", "{name}");
        assert_eq!(got, Some(Duration::ZERO), "{name}: {reason}");
        return;
    }
    assert_eq!(got, want, "{name}");
}

#[test]
fn every_case() {
    let vectors = load_vectors("retry_schedule.json");
    assert_eq!(
        vectors.cases.len(),
        35,
        "a case was added or removed: check this test"
    );
    let mut run = [0; 3];
    for case in &vectors.cases {
        skips::ran("retry_schedule.json", &case.name);
        let input = object(&case.input);
        let expected = object(&case.expected);
        let name = case.name.as_str();
        match string(input.get("function").unwrap()) {
            "delay" => {
                check_delay(name, input, expected);
                run[0] += 1;
            }
            "should_retry" => {
                check_should_retry(name, input, expected);
                run[1] += 1;
            }
            "retry_after_header" => {
                check_header(name, input, expected);
                run[2] += 1;
            }
            other => panic!("{name}: unknown function {other:?}"),
        }
    }
    assert_eq!(run, [14, 12, 9]);
    skips::finish("retry_schedule.json");
}
