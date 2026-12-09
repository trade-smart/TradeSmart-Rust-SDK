//! `pcr.json` through [`pcr`]: the put-call ratio of a chain by open interest or volume, compared as decimal
//! numbers within the file's `decimal_abs` (1e-12); an absent ratio is `None`; an unknown `by` is `Error::Value`.

use std::str::FromStr;

use chrono::{FixedOffset, TimeZone};
use rust_decimal::Decimal;

use super::skips;
use crate::analytics::{ChainRow, OptionChainSnapshot, PcrBy, pcr};
use crate::core::decimal::parse_decimal_text;
use crate::raw::RawValue;
use crate::testsupport::{load_vectors, object, string};

/// A decimal from a vector value: a string or a JSON number; `null`, blank or non-finite text is `None`.
pub(super) fn dec(v: &RawValue) -> Option<Decimal> {
    match v {
        RawValue::String(s) => parse_decimal_text(s.trim()),
        RawValue::Number(n) => parse_decimal_text(n.as_str()),
        _ => None,
    }
}

/// The keys of a vector object, sorted, so a test can pin the exact shape of `expected`.
pub(super) fn sorted_keys(o: &crate::raw::RawObject) -> Vec<&str> {
    let mut keys: Vec<&str> = o.keys().collect();
    keys.sort_unstable();
    keys
}

/// The snapshot a case's `rows` describe (`strike`, `option_type`, `open_interest`, `volume`).
pub(super) fn snapshot(rows: &RawValue) -> OptionChainSnapshot {
    let RawValue::Array(items) = rows else {
        panic!("rows is not an array");
    };
    let rows = items
        .iter()
        .map(|item| {
            let o = object(item);
            let get = |k: &str| o.get(k).and_then(dec);
            ChainRow {
                strike: get("strike").expect("strike"),
                option_type: string(o.get("option_type").unwrap()).to_owned(),
                tradingsymbol: String::new(),
                token: String::new(),
                last_price: None,
                open_interest: get("open_interest"),
                volume: get("volume"),
                close: None,
                bid: None,
                ask: None,
                previous_open_interest: None,
                updated_at: None,
            }
        })
        .collect();
    OptionChainSnapshot {
        exchange: "NFO".to_owned(),
        tradingsymbol: "TEST".to_owned(),
        fetched_at: FixedOffset::east_opt(19_800)
            .unwrap()
            .timestamp_opt(0, 0)
            .unwrap(),
        rows,
        missing: Vec::new(),
    }
}

#[test]
fn every_case() {
    let vectors = load_vectors("pcr.json");
    assert_eq!(vectors.cases.len(), 14, "a case was added or removed");
    let Some(RawValue::Object(tol)) = &vectors.tolerance else {
        panic!("no tolerance");
    };
    let tol = dec(tol.get("decimal_abs").unwrap()).unwrap();
    assert_eq!(tol, Decimal::from_str("0.000000000001").unwrap());
    let mut errors = 0;
    for case in &vectors.cases {
        skips::ran("pcr.json", &case.name);
        let i = object(&case.input);
        let expected = object(&case.expected);
        let keys = sorted_keys(expected);
        assert!(
            keys == ["pcr"] || keys == ["error"],
            "{}: expected keys {keys:?}",
            case.name
        );
        let by = string(i.get("by").unwrap()).parse::<PcrBy>();
        if let Some(kind) = expected.get("error") {
            assert_eq!(string(kind), "ValueError", "{}", case.name);
            let err = by.expect_err(&case.name);
            assert_eq!(err.contract_name(), "ValueError", "{}", case.name);
            errors += 1;
            continue;
        }
        let by = by.unwrap();
        let snap = snapshot(i.get("rows").unwrap());
        let got = pcr(&snap, by);
        assert_eq!(got, snap.pcr(by), "{}: method differs", case.name);
        match dec(expected.get("pcr").unwrap()) {
            None => assert_eq!(got, None, "{}", case.name),
            Some(want) => {
                let got = got.unwrap_or_else(|| panic!("{}: no ratio", case.name));
                assert!((got - want).abs() <= tol, "{}: {got} vs {want}", case.name);
            }
        }
    }
    assert_eq!(errors, 1);
    skips::finish("pcr.json");
}
