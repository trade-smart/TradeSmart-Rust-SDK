//! `success_words.json`: every case through [`classify`]. The vectors give no state-changing flag: it is the
//! endpoint name's own (contract §5.2), as [`canonical_request_name`] gives it, and no case allows empty
//! (`request()` never does). `request_names.json` pins each endpoint's success word and acknowledgement field: the
//! table of [`success_rule`] must agree.

use super::not_ok_classification::{check_classified, field_expect, field_status, field_str};
use super::skips;
use crate::core::classify::classify;
use crate::core::request_names::canonical_request_name;
use crate::core::success_words::success_rule;
use crate::raw::RawValue;
use crate::testsupport::{load_vectors, object, string};

/// Whether the endpoint name itself changes state (contract §5.2).
fn state_changing(endpoint: &str) -> bool {
    canonical_request_name(endpoint)
        .unwrap_or_else(|e| panic!("{endpoint}: {e:?}"))
        .state_changing
}

#[test]
fn every_case() {
    let vectors = load_vectors("success_words.json");
    assert_eq!(
        vectors.cases.len(),
        234,
        "success_words.json changed its case count: check this test"
    );
    for case in &vectors.cases {
        skips::ran("success_words.json", &case.name);
        let input = object(&case.input);
        let endpoint = field_str(input, "endpoint");
        let status = field_status(input);
        let body = field_str(input, "body");
        let expect = field_expect(input);
        let got = classify(
            endpoint,
            status,
            body.as_bytes(),
            state_changing(endpoint),
            expect,
            false,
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
    skips::finish("success_words.json");
}

/// Every endpoint of `request_names.json` has exactly its `success_stats` word and its `requires_ack_id` field, and
/// a name that is always state-changing is marked so there.
#[test]
fn success_rules_match_request_names() {
    let vectors = load_vectors("request_names.json");
    let mut checked = 0;
    for case in &vectors.cases {
        let expected = object(&case.expected);
        if expected.get("error").is_some() {
            continue;
        }
        let endpoint = field_str(expected, "endpoint");
        let rule = success_rule(endpoint);
        let words = match expected.get("success_stats") {
            Some(RawValue::Array(words)) => words,
            other => panic!("{}: success_stats is {other:?}", case.name),
        };
        assert_eq!(words.len(), 1, "{}: one success word", case.name);
        assert_eq!(rule.word, string(&words[0]), "{}: success word", case.name);
        let want_ack = match expected.get("requires_ack_id") {
            Some(RawValue::Null) | None => None,
            Some(v) => Some(string(v)),
        };
        assert_eq!(rule.ack_field, want_ack, "{}: ack field", case.name);
        let marked = matches!(expected.get("state_changing"), Some(RawValue::Bool(true)));
        // request_names.json may mark a read state-changing on request (state_changing=true in its input); only a
        // name that is always state-changing must be marked.
        if state_changing(endpoint) {
            assert!(marked, "{}: {endpoint} is state-changing", case.name);
        }
        checked += 1;
    }
    assert!(checked > 0, "no request_names.json case checked");
}
