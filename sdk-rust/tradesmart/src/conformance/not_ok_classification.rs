//! `not_ok_classification.json`: every case through [`classify`] — the error class (by
//! [`Error::contract_name`]), `emsg` and message of an API error, or the value returned. The helpers here also serve
//! `success_words.json`, whose cases have the same `expected` form.

use super::skips;
use crate::core::classify::{Classified, Expect, classify};
use crate::core::json::parse_json;
use crate::error::Error;
use crate::raw::{RawObject, RawValue};
use crate::testsupport::{load_vectors, object, string};

#[test]
fn every_case() {
    let vectors = load_vectors("not_ok_classification.json");
    assert_eq!(
        vectors.cases.len(),
        98,
        "not_ok_classification.json changed its case count: check this test"
    );
    for case in &vectors.cases {
        skips::ran("not_ok_classification.json", &case.name);
        let input = object(&case.input);
        let endpoint = field_str(input, "endpoint");
        let status = field_status(input);
        let body = field_str(input, "body");
        let state_changing = field_bool(input, "state_changing");
        let allow_empty = field_bool(input, "allow_empty");
        let expect = field_expect(input);
        let got = classify(
            endpoint,
            status,
            body.as_bytes(),
            state_changing,
            expect,
            allow_empty,
        );
        check_classified(
            &case.name,
            got,
            object(&case.expected),
            endpoint,
            status,
            body,
        );
    }
    skips::finish("not_ok_classification.json");
}

/// A string field of a vector input.
pub(super) fn field_str<'a>(input: &'a RawObject, key: &str) -> &'a str {
    string(
        input
            .get(key)
            .unwrap_or_else(|| panic!("vector input has no {key}")),
    )
}

/// A boolean field of a vector input.
pub(super) fn field_bool(input: &RawObject, key: &str) -> bool {
    match input.get(key) {
        Some(RawValue::Bool(b)) => *b,
        other => panic!("vector field {key} is {other:?}, want a boolean"),
    }
}

/// The `http_status` of a vector input.
pub(super) fn field_status(input: &RawObject) -> u16 {
    match input.get("http_status") {
        Some(RawValue::Number(n)) => n.as_str().parse().unwrap(),
        other => panic!("http_status is {other:?}, want a number"),
    }
}

/// The `expect` of a vector input.
pub(super) fn field_expect(input: &RawObject) -> Expect {
    match field_str(input, "expect") {
        "object" => Expect::Object,
        "list" => Expect::List,
        other => panic!("unknown expect {other}"),
    }
}

/// Compares a classification with a vector's expected object: `{"returns": <JSON>}` or `{"error": <class name>,
/// "emsg": <string or null>, "message": <text>}` (emsg and message only for API errors).
pub(super) fn check_classified(
    name: &str,
    got: Classified,
    expected: &RawObject,
    endpoint: &str,
    status: u16,
    body: &str,
) {
    if let Some(want) = expected.get("returns") {
        let body_is_object = matches!(parse_json(body.as_bytes()), Ok(RawValue::Object(_)));
        match got {
            // A Not_Ok "no data" reply is the empty signal, never a parsed value.
            Classified::Empty => {
                assert!(
                    body_is_object && *want == RawValue::Array(Vec::new()),
                    "{name}: got the empty signal, want {want:?}"
                );
            }
            Classified::Ok(value) => {
                assert!(
                    !(body_is_object && matches!(want, RawValue::Array(_))),
                    "{name}: a Not_Ok \"no data\" reply must be Classified::Empty, got Ok({value:?})"
                );
                assert!(
                    same_tree(&value, want),
                    "{name}: returned {value:?}, want {want:?}"
                );
            }
            Classified::Failed(e) => panic!("{name}: error {e:?}, want the value {want:?}"),
        }
        return;
    }
    let want_name = string(
        expected
            .get("error")
            .unwrap_or_else(|| panic!("{name}: neither returns nor error")),
    );
    let err = match got {
        Classified::Failed(e) => e,
        other => panic!("{name}: got {other:?}, want a {want_name}"),
    };
    assert_eq!(
        err.contract_name(),
        want_name,
        "{name}: error {err:?}, want a {want_name}"
    );
    let want_message = expected.get("message");
    let want_emsg = expected.get("emsg");
    let Some(api) = err.as_api() else {
        assert!(
            want_message.is_none() && want_emsg.is_none(),
            "{name}: the vector pins emsg/message, but {want_name} is not an API error"
        );
        check_non_api(name, &err, endpoint, status);
        return;
    };
    let want_message = string(want_message.unwrap_or_else(|| panic!("{name}: no message")));
    assert_eq!(api.message, want_message, "{name}: message");
    assert_eq!(err.to_string(), want_message, "{name}: Display");
    let want_emsg = match want_emsg.unwrap_or_else(|| panic!("{name}: no emsg")) {
        RawValue::Null => None,
        v => Some(string(v)),
    };
    assert_eq!(api.emsg.as_deref(), want_emsg, "{name}: emsg");
    assert_eq!(api.endpoint, endpoint, "{name}: endpoint");
    assert_eq!(api.http_status, Some(status), "{name}: http_status");
    if let Error::RateLimit(e) = &err {
        assert_eq!(e.retry_after, None, "{name}: the caller sets Retry-After");
    }
}

/// The attributes of an `OrderStatusUnknownError` or a `ResponseParseError` from a response.
fn check_non_api(name: &str, err: &Error, endpoint: &str, status: u16) {
    match err {
        Error::OrderStatusUnknown(e) => {
            assert_eq!(e.endpoint, endpoint, "{name}: endpoint");
            assert_eq!(e.http_status, Some(status), "{name}: http_status");
            assert!(e.body.is_some(), "{name}: a response arrived, so a body");
            let hint = if endpoint.contains("GTT") || endpoint.contains("OCO") {
                "check pending_gtts() before retrying"
            } else {
                "check orders() before retrying"
            };
            assert!(
                e.message.contains(hint),
                "{name}: message {:?} lacks {hint:?}",
                e.message
            );
            assert!(
                e.message.contains(&format!("(HTTP {status})")),
                "{name}: message {:?} lacks the status",
                e.message
            );
        }
        Error::ResponseParse(e) => {
            assert_eq!(e.endpoint, endpoint, "{name}: endpoint");
            assert_eq!(e.http_status, Some(status), "{name}: http_status");
            assert!(
                e.message.starts_with(&format!("{endpoint}: ")),
                "{name}: message {:?}",
                e.message
            );
        }
        other => panic!("{name}: unexpected non-API error {other:?}"),
    }
}

/// Whether two JSON trees are equal, ignoring the key order of objects (the vectors list keys sorted; a body keeps
/// its wire order).
pub(super) fn same_tree(a: &RawValue, b: &RawValue) -> bool {
    match (a, b) {
        (RawValue::Object(x), RawValue::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(key, xv)| y.get(key).is_some_and(|yv| same_tree(xv, yv)))
        }
        (RawValue::Array(x), RawValue::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(xv, yv)| same_tree(xv, yv))
        }
        _ => a == b,
    }
}
