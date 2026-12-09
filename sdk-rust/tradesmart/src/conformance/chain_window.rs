//! `chain_window.json`: the live option chain's window (`cases`: the pivot nearest the centre, ties to the lower, then
//! `count` listed strikes at or below it and `count` above it) and the automatic-recentre distance rule
//! (`recenter_cases`: at least 2 listed strikes from the current pivot). Every case of both lists runs; the
//! 5-second rule is time-based and tested with the stream (`stream::live_chain_tests`).

use rust_decimal::Decimal;

use super::skips;
use crate::core::decimal::parse_decimal_text;
use crate::core::json::parse_json;
use crate::raw::{RawObject, RawValue};
use crate::stream::chain_window::{recenter_target, select_window};
use crate::testsupport::{object, spec_path, string};

/// The vector file's root object.
fn root() -> RawObject {
    let path = spec_path("conformance/chain_window.json");
    let bytes = std::fs::read(&path).unwrap();
    object(&parse_json(&bytes).unwrap()).clone()
}

/// The cases of `list`.
fn cases<'a>(root: &'a RawObject, list: &str) -> Vec<&'a RawObject> {
    match root.get(list) {
        Some(RawValue::Array(items)) => items.iter().map(object).collect(),
        other => panic!("{list} is {other:?}"),
    }
}

fn decimal(v: &RawValue) -> Decimal {
    parse_decimal_text(string(v)).unwrap()
}

fn decimals(v: &RawValue) -> Vec<Decimal> {
    match v {
        RawValue::Array(items) => items.iter().map(decimal).collect(),
        other => panic!("not a list: {other:?}"),
    }
}

#[test]
fn every_window_case() {
    let root = root();
    let cases = cases(&root, "cases");
    assert_eq!(
        cases.len(),
        19,
        "a case was added or removed: check this test"
    );
    for case in cases {
        let name = string(case.get("name").unwrap());
        skips::ran("chain_window.json", name);
        let strikes = decimals(case.get("strikes").unwrap());
        let centre = decimal(case.get("centre").unwrap());
        let count = match case.get("count") {
            Some(RawValue::Number(n)) => n.as_str().parse::<usize>().unwrap(),
            other => panic!("{name}: count {other:?}"),
        };
        let expect = decimals(case.get("expect").unwrap());
        // Compared as decimal numbers: `24100.0` is the strike `24100`.
        assert_eq!(select_window(&strikes, centre, count), expect, "{name}");
    }
    skips::finish("chain_window.json");
}

#[test]
fn every_recenter_case() {
    let root = root();
    let cases = cases(&root, "recenter_cases");
    assert_eq!(
        cases.len(),
        15,
        "a case was added or removed: check this test"
    );
    for case in cases {
        let name = string(case.get("name").unwrap());
        skips::ran("chain_window.json", name);
        let strikes = decimals(case.get("strikes").unwrap());
        let centre = decimal(case.get("centre").unwrap());
        let underlying = decimal(case.get("underlying").unwrap());
        let want_move = matches!(case.get("expect_recenter"), Some(RawValue::Bool(true)));
        let want_centre = match case.get("expect_centre") {
            Some(RawValue::Null) | None => None,
            Some(v) => Some(decimal(v)),
        };
        let got = recenter_target(&strikes, centre, underlying);
        assert_eq!(got.is_some(), want_move, "{name}");
        assert_eq!(got, want_centre, "{name}");
    }
    skips::finish("chain_window.json");
}
