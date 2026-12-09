//! Edge cases beyond the shared vectors.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use super::*;
use crate::Buildup;
use chrono::{FixedOffset, TimeZone};
use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive;

fn d(n: i64) -> Decimal {
    Decimal::from_i64(n).unwrap()
}

fn row(strike: i64, kind: &str, oi: Option<i64>) -> ChainRow {
    ChainRow {
        strike: d(strike),
        option_type: kind.to_owned(),
        tradingsymbol: String::new(),
        token: String::new(),
        last_price: None,
        open_interest: oi.map(d),
        volume: None,
        close: None,
        bid: None,
        ask: None,
        previous_open_interest: None,
        updated_at: None,
    }
}

fn snap(rows: Vec<ChainRow>) -> OptionChainSnapshot {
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
fn pcr_by_parses_oi_and_volume_and_refuses_the_rest() {
    assert_eq!(" OI ".parse::<PcrBy>().unwrap(), PcrBy::OpenInterest);
    assert_eq!("Volume".parse::<PcrBy>().unwrap(), PcrBy::Volume);
    assert_eq!(PcrBy::default(), PcrBy::OpenInterest);
    let err = "x".parse::<PcrBy>().unwrap_err();
    assert!(err.is_value());
    assert!(
        err.to_string()
            .contains("by must be 'oi' or 'volume', not 'x'"),
        "{err}"
    );
}

#[test]
fn pcr_is_none_when_the_call_total_is_zero() {
    let s = snap(vec![row(100, "PE", Some(5)), row(100, "CE", Some(0))]);
    assert_eq!(s.pcr(PcrBy::OpenInterest), None);
}

#[test]
fn pcr_has_28_significant_digits() {
    let s = snap(vec![row(100, "PE", Some(4)), row(100, "CE", Some(3))]);
    assert_eq!(
        s.pcr(PcrBy::OpenInterest).unwrap().to_string(),
        "1.333333333333333333333333333"
    );
}

#[test]
fn max_pain_without_open_interest_is_none() {
    assert_eq!(snap(vec![row(100, "CE", None)]).max_pain(), None);
}

#[test]
fn max_pain_ties_go_to_the_lowest_strike() {
    let s = snap(vec![row(100, "CE", Some(0)), row(120, "PE", Some(0))]);
    assert_eq!(s.max_pain().unwrap().strike, d(100));
}

#[test]
fn buildup_from_snapshot_with_nan_is_neutral() {
    let r = buildup_from_snapshot(&[("lp".into(), "NaN".into())]);
    assert_eq!(r.state, Buildup::Neutral);
    assert_eq!((r.price_change, r.oi_change), (None, None));
    assert_eq!(r.basis, "previous_close_and_previous_oi");
}

#[test]
fn analytics_strips_text_as_pythons_str_strip() {
    // Python's `str.strip()` also removes U+001C..U+001F, which `str::trim` keeps.
    let f = |k: &str, v: &str| (k.to_owned(), v.to_owned());
    let r = buildup_from_snapshot(&[
        f("lp", "\u{1f}123.5"),
        f("c", "100\u{1c}"),
        f("oi", "\u{1d}9"),
        f("poi", "3\u{1e}"),
    ]);
    assert_eq!(r.price_change, Some(Decimal::new(235, 1)));
    assert_eq!(r.oi_change, Some(d(6)));
    assert_eq!(r.state, Buildup::LongBuildup);
    assert_eq!(
        "\u{1f}volume\u{1c}".parse::<PcrBy>().unwrap(),
        PcrBy::Volume
    );
}

#[test]
fn buildup_from_snapshot_uses_the_last_of_a_repeated_key() {
    let f = |k: &str, v: &str| (k.to_owned(), v.to_owned());
    let r = buildup_from_snapshot(&[
        f("lp", "1"),
        f("lp", " 7 "),
        f("c", "5"),
        f("oi", "9"),
        f("poi", "3"),
    ]);
    assert_eq!(r.price_change, Some(d(2)));
    assert_eq!(r.state, Buildup::LongBuildup);
}

fn ratio(puts: &str, calls: &str) -> Option<String> {
    let mut p = row(100, "PE", None);
    p.open_interest = Some(puts.parse().unwrap());
    let mut c = row(100, "CE", None);
    c.open_interest = Some(calls.parse().unwrap());
    snap(vec![p, c])
        .pcr(PcrBy::OpenInterest)
        .map(|r| r.to_string())
}

/// Python's `Decimal` division (28 significant digits, half-even), digit for digit, for ratios of 0.1 or more.
#[test]
fn pcr_quotient_is_exact_at_28_significant_digits() {
    let cases = [
        ("16", "11", "1.454545454545454545454545455"),
        ("17", "11", "1.545454545454545454545454545"),
        ("135.5", "113", "1.199115044247787610619469027"),
        ("2", "3", "0.6666666666666666666666666667"),
        ("7", "3", "2.333333333333333333333333333"),
        ("0.5", "0.3", "1.666666666666666666666666667"),
        ("1", "7", "0.1428571428571428571428571429"),
        ("100", "7", "14.28571428571428571428571429"),
        ("1", "4", "0.25"),
        ("3000", "3000", "1"),
    ];
    for (puts, calls, want) in cases {
        assert_eq!(ratio(puts, calls).as_deref(), Some(want), "{puts}/{calls}");
    }
}

/// Below 0.1 Python keeps 28 significant digits (29 decimal places); a `Decimal` holds 28 places, so the best value at
/// scale 28 under half-even is returned.
#[test]
fn pcr_below_a_tenth_keeps_at_most_28_decimal_places() {
    assert_eq!(
        ratio("1", "12").as_deref(),
        Some("0.0833333333333333333333333333")
    );
    assert_eq!(
        ratio("1", "30").as_deref(),
        Some("0.0333333333333333333333333333")
    );
}

/// A put sum with a 29-digit mantissa over a small call sum: the 28 leading digits are kept and rounded half-even
/// from the exact remainder, as Python's `Decimal` division does.
#[test]
fn pcr_quotient_of_a_29_digit_mantissa_keeps_28_significant_digits() {
    assert_eq!(
        ratio("10.000000000000000000000000000", "1").as_deref(),
        Some("10.00000000000000000000000000")
    );
    assert_eq!(
        ratio("123456789.01234567890123456789", "1").as_deref(),
        Some("123456789.0123456789012345679")
    );
}

/// Ratios of 1e28 or more that fit a `Decimal` are returned; the expected values are Python's, compared numerically.
#[test]
fn pcr_quotient_of_1e28_or_more_that_fits_a_decimal_is_returned() {
    let cases = [
        (
            "19999999999999999999999999999",
            "2",
            "1.000000000000000000000000000E+28",
        ),
        ("1000000000000000000000000000", "0.02", "5E+28"),
        // A tie goes to the even digit; a remainder past the tie rounds up.
        (
            "10000000000000000000000000005",
            "1",
            "1.000000000000000000000000000E+28",
        ),
        (
            "10000000000000000000000000015",
            "1",
            "1.000000000000000000000000002E+28",
        ),
        (
            "30000000000000000000000000016",
            "3",
            "1.000000000000000000000000001E+28",
        ),
        (
            "30000000000000000000000000014",
            "3",
            "1.000000000000000000000000000E+28",
        ),
    ];
    for (puts, calls, python) in cases {
        let want = Decimal::from_scientific(python).unwrap();
        let got = ratio(puts, calls).map(|r| r.parse::<Decimal>().unwrap());
        assert_eq!(got, Some(want), "{puts}/{calls}");
    }
}

#[test]
fn pcr_quotient_too_large_for_a_decimal_is_none() {
    assert_eq!(ratio("79228162514264337593543950335", "0.0000001"), None);
    assert_eq!(ratio("79228162514264337593543950335", "1"), None);
}
