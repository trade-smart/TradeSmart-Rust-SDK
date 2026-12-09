//! `oco_requests.json`: every case through `place_oco`, `modify_oco` and `cancel_oco` over the in-memory transport:
//! the endpoint and the exact body bytes, or the `Error::RequestValidation` with the vector's `loc`, nothing sent and
//! no outcome line.
//!
//! The expected body is built from the **literal bytes** of the case's `expected.payload` in the vector file (the
//! insignificant whitespace removed, then the `jData=` form of contract §3.2), never by re-serialising the parsed
//! object, so the file's own key order and digits are what the body is compared with.
//!
//! Three cases cannot be written in Rust and are skipped (pinned in `skips::SKIPS`): a boolean quantity or trigger value
//! and an integer alert id.

use super::order_validation::{
    argument_values, check_refused, fixture, run, strings, vector_client,
};
use super::skips;
use crate::client::AsyncTradeSmart;
use crate::client::params::ParamsBuilder;
use crate::error::Error;
use crate::raw::{RawObject, RawValue};
use crate::testsupport::{capture_logs, load_vectors, object, spec_path, string};

/// The literal text of every `"payload": {...}` object in the vector file, in file order, each with the name of the
/// case it belongs to (the next `"name"` after it).
fn literal_payloads() -> Vec<(String, String)> {
    let path = spec_path("conformance/oco_requests.json");
    let text = std::fs::read_to_string(&path).unwrap();
    let mut out = Vec::new();
    let mut rest = text.as_str();
    while let Some(at) = rest.find("\"payload\": {") {
        let start = at + "\"payload\": ".len();
        let end = start + balanced_object_len(&rest[start..]);
        let literal = rest[start..end].to_owned();
        let after = &rest[end..];
        let name_at = after.find("\"name\": \"").unwrap() + "\"name\": \"".len();
        let name_len = after[name_at..].find('"').unwrap();
        out.push((after[name_at..name_at + name_len].to_owned(), literal));
        rest = &rest[end..];
    }
    out
}

/// The length of the JSON object at the start of `s` (strings and their escapes respected).
fn balanced_object_len(s: &str) -> usize {
    let (mut depth, mut in_string, mut escaped) = (0usize, false, false);
    for (i, c) in s.char_indices() {
        if in_string {
            match (escaped, c) {
                (true, _) => escaped = false,
                (false, '\\') => escaped = true,
                (false, '"') => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '{' | '[' => depth += 1,
            '}' | ']' => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
    }
    panic!("unbalanced object");
}

/// `literal` without the whitespace outside its strings.
fn compact(literal: &str) -> String {
    let (mut out, mut in_string, mut escaped) = (String::new(), false, false);
    for c in literal.chars() {
        if in_string {
            out.push(c);
            match (escaped, c) {
                (true, _) => escaped = false,
                (false, '\\') => escaped = true,
                (false, '"') => in_string = false,
                _ => {}
            }
        } else if c == '"' {
            in_string = true;
            out.push(c);
        } else if !c.is_ascii_whitespace() {
            out.push(c);
        }
    }
    out
}

/// The `jData=` body of a compact JSON text (contract §3.2: `%`, `&` and `+` escaped, in that order).
fn jdata(json: &str) -> String {
    format!(
        "jData={}",
        json.replace('%', "%25")
            .replace('&', "%26")
            .replace('+', "%2B")
    )
}

/// The success reply of `method`.
fn success_reply(method: &str) -> String {
    fixture(match method {
        "place_oco" => "place_oco_success.json",
        "modify_oco" => "modify_oco_success.json",
        "cancel_oco" => "cancel_oco_success.json",
        other => panic!("no method is named {other:?}"),
    })
}

/// Runs the vector call `method` with `params` (and the alert id `alert_id`) on `c`.
async fn call(
    c: &AsyncTradeSmart,
    method: &str,
    alert_id: &str,
    params: &RawObject,
) -> Result<(), Error> {
    let b = ParamsBuilder::from_vector(params);
    match method {
        "place_oco" => c.place_oco(b.place_oco()).await.map(drop),
        "modify_oco" => c.modify_oco(alert_id, b.modify_oco()).await.map(drop),
        "cancel_oco" => c.cancel_oco(alert_id).await.map(drop),
        other => panic!("no method is named {other:?}"),
    }
}

#[test]
fn every_oco_requests_case() {
    let vectors = load_vectors("oco_requests.json");
    assert_eq!(
        vectors.cases.len(),
        46,
        "a case was added or removed: check this test"
    );
    let literals = literal_payloads();
    assert_eq!(literals.len(), 22, "payload literals");
    let (mut bodies, mut refusals, mut skipped) = (0, 0, 0);
    for case in &vectors.cases {
        let input = object(&case.input);
        let expected = object(&case.expected);
        if let Some(reason) = skips::reach("oco_requests.json", &case.name) {
            assert_eq!(
                expected.get("error"),
                Some(&RawValue::String("RequestValidationError".to_owned())),
                "{}: {reason}",
                case.name
            );
            skipped += 1;
            continue;
        }
        let method = string(input.get("method").unwrap());
        let uid = string(input.get("uid").unwrap());
        let alert_id = input.get("alert_id").map_or("", string);
        let params = object(input.get("params").unwrap());
        let (logs, _guard) = capture_logs();
        let (c, transport) = vector_client(uid, &success_reply(method));
        let result = run(call(&c, method, alert_id, params));
        if let Some(error) = expected.get("error") {
            assert_eq!(string(error), "RequestValidationError", "{}", case.name);
            let err = result.expect_err(&case.name);
            // The one error's path, in order (not sorted).
            let Error::RequestValidation(rve) = &err else {
                panic!("{}: {err:?}", case.name);
            };
            assert_eq!(rve.errors.len(), 1, "{}: {:?}", case.name, rve.errors);
            assert_eq!(
                rve.errors[0].loc,
                strings(expected.get("loc").unwrap()),
                "{}",
                case.name
            );
            check_refused(
                &case.name,
                &err,
                &[strings(expected.get("loc").unwrap())],
                &transport,
                &logs.text(),
                &argument_values(params),
            );
            refusals += 1;
            continue;
        }
        result.unwrap_or_else(|e| panic!("{}: {e:?}", case.name));
        let sent = transport.requests();
        assert_eq!(sent.len(), 1, "{}", case.name);
        let endpoint = string(expected.get("endpoint").unwrap());
        assert_eq!(
            sent[0].url,
            format!("http://127.0.0.1:1/api/{endpoint}"),
            "{}",
            case.name
        );
        let (literal_case, literal) = &literals[bodies];
        assert_eq!(literal_case, &case.name, "literal order");
        assert_eq!(sent[0].body, jdata(&compact(literal)), "{}", case.name);
        bodies += 1;
    }
    assert_eq!(skipped, skips::count("oco_requests.json"));
    assert_eq!((bodies, refusals), (22, 21));
    skips::finish("oco_requests.json");
}

#[test]
fn the_literal_reader_keeps_the_file_s_text() {
    assert_eq!(
        compact("{\n  \"a\": \"x y\",\n  \"b\": [ {\"c\": \"\\\" }\"} ]\n}"),
        r#"{"a":"x y","b":[{"c":"\" }"}]}"#
    );
    assert_eq!(
        jdata(r#"{"t":"a&b+c%d"}"#),
        r#"jData={"t":"a%26b%2Bc%25d"}"#
    );
}
