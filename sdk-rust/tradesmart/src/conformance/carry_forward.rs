//! `carry_forward.json`: a future's price carried to the option's expiry, `F * exp(-(r - q) * (Tf - To))`, and the
//! Black-76 forward of an option (carried on NFO, BFO, CDS and BCD; as it is on MCX or for a same-expiry future),
//! contract §10.3. Within abs 1e-9 and rel 1e-12; an absent `dividend_yield` is 0; an `option_forward` case takes
//! `now` from the case. `{"error": "ValueError"}` is an [`Error::Value`](crate::Error).

use chrono::{DateTime, NaiveDate, NaiveTime};

use super::greeks_check::{close, num, num_or, tolerance};
use super::skips;
use crate::greeks::carry::{adjusted_forward, option_forward};
use crate::raw::RawValue;
use crate::testsupport::{load_vectors, object, string};

fn date(text: &str) -> NaiveDate {
    NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap()
}

#[test]
fn every_case() {
    let vectors = load_vectors("carry_forward.json");
    assert_eq!(
        vectors.cases.len(),
        30,
        "a case was added or removed: check this test"
    );
    let tol = tolerance(&vectors);
    assert_eq!(tol, (1e-9, 1e-12), "the file's tolerance");
    let (mut carries, mut forwards, mut errors) = (0, 0, 0);
    for case in &vectors.cases {
        skips::ran("carry_forward.json", &case.name);
        let name = case.name.as_str();
        let i = object(&case.input);
        let want = object(&case.expected);
        let (price, rate) = (num(i, "future_price"), num(i, "rate"));
        let q = num_or(i, "dividend_yield", 0.0);
        let mut same_expected = None;
        let got = match string(i.get("function").unwrap()) {
            "carry_adjusted_forward" => {
                carries += 1;
                adjusted_forward(
                    price,
                    rate,
                    num(i, "future_years"),
                    num(i, "option_years"),
                    q,
                )
            }
            "option_forward" => {
                forwards += 1;
                let (option, future) = (
                    date(string(i.get("option_expiry").unwrap())),
                    date(string(i.get("future_expiry").unwrap())),
                );
                same_expected = Some(option == future);
                let now = DateTime::parse_from_rfc3339(string(i.get("now").unwrap())).unwrap();
                let at = match i.get("expiry_time").unwrap() {
                    RawValue::Null => None,
                    v => Some(NaiveTime::parse_from_str(string(v), "%H:%M").unwrap()),
                };
                option_forward(
                    string(i.get("exchange").unwrap()),
                    option,
                    future,
                    price,
                    rate,
                    q,
                    now.to_utc(),
                    at,
                )
            }
            other => panic!("{name}: function {other}"),
        };
        if let Some(kind) = want.get("error") {
            assert_eq!(string(kind), "ValueError", "{name}");
            let err = got.err().unwrap_or_else(|| panic!("{name}: no error"));
            assert!(err.is_value(), "{name}: {err:?}");
            errors += 1;
            continue;
        }
        let got = got.unwrap_or_else(|e| panic!("{name}: {e}"));
        let forward = num(want, "forward");
        assert!(got.is_finite(), "{name}: forward {got}");
        assert!(
            close(got, forward, tol),
            "{name}: forward {got:?}, want {forward:?}"
        );
        // A self-consistency check of the vector file only: the flag belongs to `select_future`, not to
        // `option_forward`; here it must agree with the case's own two expiry dates.
        if let Some(RawValue::Bool(same)) = want.get("same_expiry_future") {
            assert_eq!(Some(*same), same_expected, "{name}: same_expiry_future");
        }
    }
    assert_eq!((carries, forwards, errors), (14, 16, 3));
    skips::finish("carry_forward.json");
}
