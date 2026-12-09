//! `request_names.json`: the name rules of `request()` (canonical spelling, state-changing flag, rate group) through
//! [`canonical_request_name`], and the body it sends (uid appended when absent, values converted, key order kept)
//! through [`encode_jdata`]. The success words and the required ack field of each case belong to the classification
//! modules; allow-empty, the expected shape and the whole call through the client to the engine's tests.
//!
//! One case cannot be written in Rust and is skipped (pinned in `skips::SKIPS`): a null value, which a [`Value`] cannot
//! hold (the compiler refuses what Python's `TypeError` refuses at run time).
//!
//! [`Value`]: crate::payload::Value

use super::jdata_encoding::vector_payload;
use super::skips;
use crate::core::jdata::encode_jdata;
use crate::core::request_names::canonical_request_name;
use crate::raw::RawValue;
use crate::testsupport::{load_vectors, object, string};

#[test]
fn every_case() {
    let vectors = load_vectors("request_names.json");
    assert_eq!(
        vectors.cases.len(),
        36,
        "a case was added or removed: check this test"
    );
    let mut run = 0;
    for case in &vectors.cases {
        let input = object(&case.input);
        let expected = object(&case.expected);
        let name = &case.name;
        let endpoint = string(input.get("endpoint").unwrap());
        let error = expected.get("error").map(string);

        if let Some(reason) = skips::reach("request_names.json", name) {
            assert_eq!(error, Some("TypeError"), "{name}: {reason}");
            assert!(
                vector_payload(input.get("payload").unwrap()).is_none(),
                "{name}"
            );
            continue;
        }
        let got = canonical_request_name(endpoint);
        if error == Some("ConfigurationError") {
            let err = got.unwrap_err();
            assert!(err.is_configuration(), "{name}: {err:?}");
            let shown = format!("{err} {err:?}");
            assert!(!shown.contains(endpoint.trim()), "{name}: {shown}");
            run += 1;
            continue;
        }
        assert_eq!(error, None, "{name}: unexpected error kind in the vector");
        let got = got.unwrap_or_else(|e| panic!("{name}: {e:?}"));

        let mut payload = vector_payload(input.get("payload").unwrap()).unwrap();
        if payload.get("uid").is_none() {
            payload.push("uid", "TEST123");
        }
        let mut body = Vec::new();
        encode_jdata(&payload, &mut body).unwrap_or_else(|e| panic!("{name}: {e:?}"));

        assert_eq!(
            got.endpoint,
            string(expected.get("endpoint").unwrap()),
            "{name}"
        );
        let flag = input.get("state_changing") == Some(&RawValue::Bool(true));
        assert_eq!(
            RawValue::Bool(flag || got.state_changing),
            *expected.get("state_changing").unwrap(),
            "{name}"
        );
        let want_group = match expected.get("rate_group").unwrap() {
            RawValue::Null => None,
            other => Some(string(other)),
        };
        assert_eq!(got.rate_group.map(|g| g.name()), want_group, "{name}");
        assert_eq!(
            String::from_utf8(body).unwrap(),
            string(expected.get("body").unwrap()),
            "{name}"
        );
        run += 1;
    }
    assert_eq!(run, 35);
    skips::finish("request_names.json");
}
