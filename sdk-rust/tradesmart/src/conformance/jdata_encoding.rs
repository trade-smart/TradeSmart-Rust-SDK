//! `jdata_encoding.json`: the request body byte for byte, through [`encode_jdata`]; also the nested bodies of
//! `oco_requests.json` encoded as payloads.
//!
//! Two cases cannot be written in Rust and are skipped (pinned in `skips::SKIPS`): a lone surrogate in a key or value.
//! Rust strings are always valid UTF-8, so the `string_unicode` refusal has no input that could reach it.

use super::skips;
use crate::core::decimal::parse_decimal_text;
use crate::core::jdata::encode_jdata;
use crate::payload::{Payload, Value};
use crate::raw::{RawObject, RawValue};
use crate::testsupport::{load_vectors, object, string};

/// A vector value as a request [`Value`]: an object becomes a [`Payload`] in the file's key order, a list a
/// [`Value::List`], a number an integer or a decimal read from its exact text; `None` for a JSON `null` anywhere
/// (a Rust [`Value`] has no null).
pub(super) fn vector_value(v: &RawValue) -> Option<Value> {
    Some(match v {
        RawValue::String(s) => Value::from(s.as_str()),
        RawValue::Bool(b) => Value::from(*b),
        RawValue::Number(n) => match n.as_str().parse::<i64>() {
            Ok(i) => Value::from(i),
            Err(_) => Value::from(parse_decimal_text(n.as_str()).unwrap()),
        },
        RawValue::Array(items) => {
            Value::List(items.iter().map(vector_value).collect::<Option<_>>()?)
        }
        RawValue::Object(o) => Value::Object(vector_object(o)?),
        RawValue::Null => return None,
    })
}

/// A vector object as a [`Payload`] in the file's key order.
fn vector_object(o: &RawObject) -> Option<Payload> {
    let mut p = Payload::new();
    for (key, value) in o.iter() {
        p.push(key, vector_value(value)?);
    }
    Some(p)
}

/// A vector's `input.payload` (a list of `[key, value]` pairs) as a [`Payload`]; `None` when a value is null.
pub(super) fn vector_payload(v: &RawValue) -> Option<Payload> {
    let RawValue::Array(pairs) = v else {
        panic!("payload is not a list of pairs: {v:?}");
    };
    let mut p = Payload::new();
    for pair in pairs {
        let RawValue::Array(kv) = pair else {
            panic!("payload item is not a pair: {pair:?}");
        };
        assert_eq!(kv.len(), 2, "payload item is not a pair: {pair:?}");
        p.push(string(&kv[0]), vector_value(&kv[1])?);
    }
    Some(p)
}

fn encode(p: &Payload) -> Vec<u8> {
    let mut out = Vec::new();
    encode_jdata(p, &mut out).unwrap_or_else(|e| panic!("encode: {e:?}"));
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn every_case() {
    let vectors = load_vectors("jdata_encoding.json");
    assert_eq!(
        vectors.cases.len(),
        29,
        "a case was added or removed: check this test"
    );
    let mut run = 0;
    for case in &vectors.cases {
        let expected = object(&case.expected);
        if let Some(reason) = skips::reach("jdata_encoding.json", &case.name) {
            // Pinned: the skipped case is still the refusal it was.
            assert_eq!(
                expected.get("error"),
                Some(&RawValue::String("RequestValidationError".to_owned())),
                "{}: {reason}",
                case.name
            );
            continue;
        }
        let input = object(&case.input);
        let payload = vector_payload(input.get("payload").unwrap())
            .unwrap_or_else(|| panic!("{}: a null value", case.name));
        let got = encode(&payload);
        let want = string(expected.get("body").unwrap());
        assert_eq!(String::from_utf8_lossy(&got), want, "{}", case.name);
        assert_eq!(
            hex(&got),
            string(expected.get("utf8_hex").unwrap()),
            "{}",
            case.name
        );
        run += 1;
    }
    assert_eq!(run, 27);
    skips::finish("jdata_encoding.json");
}

#[test]
fn the_oco_request_bodies_encode_in_their_own_key_order() {
    let vectors = load_vectors("oco_requests.json");
    let mut bodies = 0;
    for case in &vectors.cases {
        let Some(RawValue::Object(payload)) = object(&case.expected).get("payload") else {
            continue; // a validation case
        };
        bodies += 1;
        let got = encode(&vector_object(payload).unwrap());
        // The file's object as compact JSON in its own key order, then the three replacements.
        let want = format!(
            "jData={}",
            payload
                .to_json_string()
                .replace('%', "%25")
                .replace('&', "%26")
                .replace('+', "%2B")
        );
        assert_eq!(String::from_utf8(got).unwrap(), want, "{}", case.name);
    }
    assert_eq!(bodies, 22, "oco_requests.json payload cases");
}
