//! `rejection_texts.json`: every case through [`rejection_kind`]. Its cases are `{name, text, expected_kind}` (no
//! `input` / `expected`), so this module reads the file itself; `text` null is `None`.

use super::skips;
use crate::core::json::parse_json;
use crate::core::rejection::{RejectionKind, rejection_kind};
use crate::raw::RawValue;
use crate::testsupport::{object, spec_path, string};

#[test]
fn every_case() {
    let path = spec_path("conformance/rejection_texts.json");
    let bytes = std::fs::read(&path).unwrap();
    let root = parse_json(&bytes).unwrap();
    let cases = match object(&root).get("cases") {
        Some(RawValue::Array(cases)) => cases,
        other => panic!("cases is {other:?}"),
    };
    assert_eq!(
        cases.len(),
        25,
        "rejection_texts.json changed its case count: check this test"
    );
    for case in cases {
        let case = object(case);
        let name = string(case.get("name").unwrap());
        skips::ran("rejection_texts.json", name);
        let text = match case.get("text") {
            Some(RawValue::Null) => None,
            Some(v) => Some(string(v)),
            None => panic!("{name}: no text"),
        };
        let want = match case.get("expected_kind") {
            Some(RawValue::Null) => None,
            Some(v) => Some(string(v)),
            None => panic!("{name}: no expected_kind"),
        };
        let got = rejection_kind(text);
        assert_eq!(got.map(RejectionKind::as_str), want, "{name}: {text:?}");
    }
    skips::finish("rejection_texts.json");
}
