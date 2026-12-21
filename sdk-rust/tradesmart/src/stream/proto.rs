//! The sans-IO stream protocol (contract §9.1, §9.2): the outbound frames, the acceptance of the connect
//! acknowledgement and the stream's fixed limits. Nothing here does I/O, and no frame is
//! ever logged: the connect frame carries the token (contract §13).

use std::time::Duration;

use crate::core::redact::redact_and_clean;
use crate::error::{ApiError, Error};
use crate::raw::{RawObject, RawValue};
use crate::stream::ConnectAck;

/// The subscription limit per connection (contract §9.4): distinct touchline keys plus distinct depth keys.
pub(crate) const MAX_SUBSCRIPTIONS: usize = 1000;

/// The closing-handshake bound (`CLOSE_TIMEOUT`, contract §9.7).
pub(crate) const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// The largest inbound message (and frame) the stream reads: 1 MiB, the limit of the Go and Java SDKs and Python's
/// `websockets` default. The largest message of `ws_messages.json` (a depth acknowledgement) is about 1 KiB, so this is
/// a margin of three orders of magnitude; a larger message drops the connection, which then reconnects.
pub(crate) const MAX_MESSAGE_SIZE: usize = 1 << 20;

/// The longest part of the server's `s` shown in a rejection (Python 2.3.0's `VALUE_LIMIT`).
const STATUS_LIMIT: usize = 500;

/// One outbound JSON object from key and value pairs, in order (compact; strings escaped as `json.dumps` does).
fn frame(pairs: &[(&str, &str)]) -> String {
    let mut object = RawObject::new();
    for (key, value) in pairs {
        object.insert((*key).to_owned(), RawValue::String((*value).to_owned()));
    }
    object.to_json_string()
}

/// The connect message (§9.1 step 3). It carries the token: never log it.
pub(crate) fn connect_frame(uid: &str, access_token: &str) -> String {
    frame(&[
        ("t", "a"),
        ("uid", uid),
        ("actid", uid),
        ("source", "API"),
        ("accesstoken", access_token),
    ])
}

/// A touchline or depth (un)subscription: `{"t":<t>,"k":"EXCH|TOKEN#..."}`.
pub(crate) fn keyed_frame<'a>(t: &str, keys: impl IntoIterator<Item = &'a String>) -> String {
    let mut joined = String::new();
    for (i, key) in keys.into_iter().enumerate() {
        if i > 0 {
            joined.push('#');
        }
        joined.push_str(key);
    }
    frame(&[("t", t), ("k", &joined)])
}

/// Subscribes to order updates.
pub(crate) fn orders_frame(actid: &str) -> String {
    frame(&[("t", "o"), ("actid", actid)])
}

/// Unsubscribes from order updates.
pub(crate) fn unsubscribe_orders_frame() -> String {
    frame(&[("t", "uo")])
}

/// Subscribes to position updates.
pub(crate) fn positions_frame(uid: &str) -> String {
    frame(&[("t", "p"), ("uid", uid)])
}

/// Unsubscribes from position updates.
pub(crate) fn unsubscribe_positions_frame() -> String {
    frame(&[("t", "up")])
}

/// The heartbeat (§9.5).
pub(crate) fn heartbeat_frame() -> String {
    frame(&[("t", "h")])
}

/// Whether the `s` of an `ak` accepts the connection (§9.1 step 5, vectors `ws_connect_ack.json`): trimmed as
/// Python's `str.strip()`, it equals `ok` in any letter case. The docs say `Ok`; the live server sends `OK`.
pub(crate) fn ack_accepted(status: &str) -> bool {
    let trimmed = crate::core::fields::py_strip(status);
    trimmed
        .chars()
        .flat_map(char::to_lowercase)
        .eq("ok".chars())
}

/// The outcome of an `ak`: `Ok` when accepted, else `Error::Authentication` with endpoint `WebSocket`, whose message
/// shows the server's `s` redacted, cleaned and cut to 500 characters, then `note`, the stream's environment note
/// (contract §4.2).
pub(crate) fn ack_verdict(ack: &ConnectAck, note: &str) -> Result<(), Error> {
    let status = ack.status.as_deref();
    if status.is_some_and(ack_accepted) {
        return Ok(());
    }
    let shown = status.map_or_else(
        || "None".to_owned(),
        |s| redact_and_clean(s, Some(STATUS_LIMIT)),
    );
    Err(Error::authentication(ApiError::new(
        &format!("WebSocket authentication rejected (s={shown}){note}"),
        "WebSocket",
        None,
        None,
        None,
        Some(ack.raw()),
    )))
}

/// A duration in seconds as Python prints a float: `10.0`, `0.5`, `1.25`.
pub(crate) fn seconds_text(d: Duration) -> String {
    let whole = d.as_secs();
    let nanos = d.subsec_nanos();
    if nanos == 0 {
        return format!("{whole}.0");
    }
    let digits = format!("{nanos:09}");
    format!("{whole}.{}", digits.trim_end_matches('0'))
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

    #[test]
    fn the_outbound_frames_are_exact() {
        assert_eq!(
            connect_frame("TEST123", "tok\"en"),
            r#"{"t":"a","uid":"TEST123","actid":"TEST123","source":"API","accesstoken":"tok\"en"}"#
        );
        let keys = ["NSE|22".to_owned(), "NFO|43650".to_owned()];
        assert_eq!(
            keyed_frame("t", &keys),
            r#"{"t":"t","k":"NSE|22#NFO|43650"}"#
        );
        assert_eq!(keyed_frame("ud", &keys[..1]), r#"{"t":"ud","k":"NSE|22"}"#);
        assert_eq!(orders_frame("TEST123"), r#"{"t":"o","actid":"TEST123"}"#);
        assert_eq!(unsubscribe_orders_frame(), r#"{"t":"uo"}"#);
        assert_eq!(positions_frame("TEST123"), r#"{"t":"p","uid":"TEST123"}"#);
        assert_eq!(unsubscribe_positions_frame(), r#"{"t":"up"}"#);
        assert_eq!(heartbeat_frame(), r#"{"t":"h"}"#);
    }

    #[test]
    fn the_ack_is_accepted_trimmed_in_any_case() {
        for s in ["Ok", "OK", "ok", " Ok ", "oK", "\tok\n", "o\u{212a}"] {
            assert!(ack_accepted(s), "{s:?}");
        }
        for s in ["Not_Ok", "", "Okay", "Ok.", "O k", "o"] {
            assert!(!ack_accepted(s), "{s:?}");
        }
    }

    fn ack(frame: &str) -> ConnectAck {
        ConnectAck::from_wire(frame).unwrap()
    }

    #[test]
    fn a_rejection_is_an_authentication_error_with_the_status_cleaned() {
        assert!(ack_verdict(&ack(r#"{"t":"ak","s":"OK"}"#), "").is_ok());
        let frame = format!(r#"{{"t":"ak","s":"Not\u001b_Ok{}"}}"#, '\u{202e}');
        let err = ack_verdict(&ack(&frame), "").unwrap_err();
        assert!(err.is_authentication(), "{err:?}");
        assert_eq!(
            err.to_string(),
            "WebSocket authentication rejected (s=Not _Ok )"
        );
        let api = err.as_api().unwrap();
        assert_eq!(api.endpoint, "WebSocket");
        assert_eq!(api.http_status, None);
        assert!(api.raw.is_some());
        let err = ack_verdict(&ack(r#"{"t":"ak"}"#), "").unwrap_err();
        assert_eq!(
            err.to_string(),
            "WebSocket authentication rejected (s=None)"
        );
    }

    #[test]
    fn a_long_or_secret_status_is_cut_and_redacted() {
        let long = "x".repeat(600);
        let err = ack_verdict(&ack(&format!(r#"{{"t":"ak","s":"{long}"}}"#)), "").unwrap_err();
        let shown = err.to_string();
        assert!(shown.ends_with("…)"), "{shown}");
        assert_eq!(shown.chars().filter(|c| *c == 'x').count(), 500);
        let err =
            ack_verdict(&ack(r#"{"t":"ak","s":"Bearer abcdefghijklmnop1234"}"#), "").unwrap_err();
        assert!(!err.to_string().contains("abcdefghijklmnop1234"), "{err}");
    }

    #[test]
    fn seconds_print_as_python_floats() {
        assert_eq!(seconds_text(Duration::from_secs(10)), "10.0");
        assert_eq!(seconds_text(Duration::from_millis(500)), "0.5");
        assert_eq!(seconds_text(Duration::from_millis(1250)), "1.25");
        assert_eq!(seconds_text(Duration::from_secs(60)), "60.0");
    }
}
