//! `contract_selection.json`: the option row of a trading symbol (`find_option`) and the future its Black-76 price is
//! taken from (`select_future`), contract §10.4. Exact: strings, the strike and tick size as decimal text with their
//! trailing zeros, the lot size, booleans and dates; `{"error": "ValueError"}` is an [`Error::Value`](crate::Error).

use chrono::NaiveDate;
use rust_decimal::Decimal;

use super::skips;
use crate::core::decimal::{parse_decimal_text, plain_decimal};
use crate::greeks::contracts::{
    OptionContract, OptionSide, UnderlyingFuture, find_option, select_future,
};
use crate::instruments::parse::parse_script_master;
use crate::instruments::rows::RowIndex;
use crate::models::Exchange;
use crate::raw::{RawObject, RawValue};
use crate::testsupport::{load_vectors, object, string};

/// The rows of a case as a [`RowIndex`]. Rows of a case do not share their columns (a case leaves a column out of
/// one row), so each row is parsed as a one-row file under its own header and the rows are joined in order.
fn index_of(rows: &RawValue) -> RowIndex {
    let RawValue::Array(rows) = rows else {
        panic!("rows is {rows:?}");
    };
    let mut parsed = Vec::new();
    for row in rows {
        let row = object(row);
        let mut text = String::new();
        for key in row.keys() {
            text.push_str(key);
            text.push('\t');
        }
        text.push('\n');
        for key in row.keys() {
            text.push_str(string(row.get(key).unwrap()));
            text.push('\t');
        }
        text.push('\n');
        parsed.extend(parse_script_master(text.as_bytes(), &Exchange::Nfo).unwrap());
    }
    RowIndex::build(parsed)
}

fn date(o: &RawObject, key: &str) -> NaiveDate {
    NaiveDate::parse_from_str(string(o.get(key).unwrap()), "%Y-%m-%d").unwrap()
}

/// The option a `select_future` case gives: only the fields the selection reads are set.
fn option_of(i: &RawObject) -> OptionContract {
    let o = object(i.get("option").unwrap());
    OptionContract {
        exchange: string(o.get("exchange").unwrap()).to_owned(),
        tradingsymbol: string(o.get("tradingsymbol").unwrap()).to_owned(),
        token: String::new(),
        symbol: string(o.get("symbol").unwrap()).to_owned(),
        expiry: date(o, "expiry"),
        option_type: OptionSide::Ce,
        strike: Decimal::ZERO,
        tick_size: None,
        lot_size: None,
    }
}

fn check_option(name: &str, got: &OptionContract, want: &RawObject) {
    let keys: Vec<&str> = want.keys().collect();
    let mut sorted = keys.clone();
    sorted.sort_unstable();
    assert_eq!(
        sorted,
        [
            "exchange",
            "expiry",
            "lot_size",
            "option_type",
            "strike",
            "symbol",
            "tick_size",
            "token",
            "tradingsymbol"
        ],
        "{name}: the expected keys"
    );
    let text = |k: &str| string(want.get(k).unwrap());
    assert_eq!(got.exchange, text("exchange"), "{name}: exchange");
    assert_eq!(got.tradingsymbol, text("tradingsymbol"), "{name}");
    assert_eq!(got.token, text("token"), "{name}: token");
    assert_eq!(got.symbol, text("symbol"), "{name}: symbol");
    assert_eq!(got.expiry, date(want, "expiry"), "{name}: expiry");
    let side = match got.option_type {
        OptionSide::Ce => "CE",
        OptionSide::Pe => "PE",
    };
    assert_eq!(side, text("option_type"), "{name}: option_type");
    // The strike and tick size keep their trailing zeros.
    assert_eq!(plain_decimal(&got.strike), text("strike"), "{name}: strike");
    match want.get("tick_size").unwrap() {
        RawValue::Null => assert_eq!(got.tick_size, None, "{name}: tick_size"),
        v => assert_eq!(
            got.tick_size.as_ref().map(plain_decimal).as_deref(),
            Some(string(v)),
            "{name}: tick_size"
        ),
    }
    match want.get("lot_size").unwrap() {
        RawValue::Null => assert_eq!(got.lot_size, None, "{name}: lot_size"),
        RawValue::Number(n) => {
            assert_eq!(got.lot_size, Some(n.as_str().parse().unwrap()), "{name}");
        }
        other => panic!("{name}: lot_size {other:?}"),
    }
}

fn check_future(name: &str, got: &UnderlyingFuture, want: &RawObject) {
    let mut keys: Vec<&str> = want.keys().collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["expiry", "same_expiry", "token", "tradingsymbol"],
        "{name}"
    );
    assert_eq!(
        got.tradingsymbol,
        string(want.get("tradingsymbol").unwrap()),
        "{name}"
    );
    assert_eq!(got.token, string(want.get("token").unwrap()), "{name}");
    assert_eq!(got.expiry, date(want, "expiry"), "{name}: expiry");
    let same = matches!(want.get("same_expiry"), Some(RawValue::Bool(true)));
    assert_eq!(got.same_expiry, same, "{name}: same_expiry");
}

#[test]
fn every_case() {
    let vectors = load_vectors("contract_selection.json");
    assert_eq!(
        vectors.cases.len(),
        66,
        "a case was added or removed: check this test"
    );
    // Exact comparisons: the file's tolerance is the empty object.
    assert_eq!(
        vectors.tolerance,
        Some(RawValue::Object(RawObject::new())),
        "the file's tolerance"
    );
    let (mut finds, mut selects, mut errors) = (0, 0, 0);
    for case in &vectors.cases {
        skips::ran("contract_selection.json", &case.name);
        let name = case.name.as_str();
        let input = object(&case.input);
        let want = object(&case.expected);
        let rows = index_of(input.get("rows").unwrap());
        let function = string(input.get("function").unwrap());
        let failure = want.get("error").map(|k| {
            assert_eq!(string(k), "ValueError", "{name}");
            errors += 1;
        });
        match function {
            "find_option" => {
                finds += 1;
                let got = find_option(&rows, string(input.get("tradingsymbol").unwrap()));
                if failure.is_some() {
                    let err = got.err().unwrap_or_else(|| panic!("{name}: no error"));
                    assert!(err.is_value(), "{name}: {err:?}");
                } else {
                    check_option(name, &got.unwrap_or_else(|e| panic!("{name}: {e}")), want);
                }
            }
            "select_future" => {
                selects += 1;
                let got = select_future(&rows, &option_of(input));
                if failure.is_some() {
                    let err = got.err().unwrap_or_else(|| panic!("{name}: no error"));
                    assert!(err.is_value(), "{name}: {err:?}");
                } else {
                    check_future(name, &got.unwrap_or_else(|e| panic!("{name}: {e}")), want);
                }
            }
            other => panic!("{name}: function {other}"),
        }
    }
    assert_eq!((finds, selects, errors), (37, 29, 26));
    skips::finish("contract_selection.json");
}

#[test]
fn decimal_text_helper_keeps_zeros() {
    // The strike comparison above relies on this.
    assert_eq!(
        plain_decimal(&parse_decimal_text("24000.00").unwrap()),
        "24000.00"
    );
}
