//! `greeks_prices.json` through [`black76`] (`model` `black76`, `underlying` is the forward) and [`black_scholes`]
//! (`model` `bsm`, `underlying` is the spot, `dividend_yield` absent is 0): every value within abs 1e-9 + rel 1e-9,
//! `null` as `None`, the status and `years_to_expiry`; a `ValueError` case is an [`Error::Value`](crate::Error).

use super::greeks_check::{check_greeks, num, num_or, tolerance};
use super::skips;
use crate::greeks::{black_scholes, black76};
use crate::testsupport::{load_vectors, object, string};

#[test]
fn every_case() {
    let vectors = load_vectors("greeks_prices.json");
    assert_eq!(
        vectors.cases.len(),
        72,
        "a case was added or removed: check this test"
    );
    let tol = tolerance(&vectors);
    assert_eq!(tol, (1e-9, 1e-9), "the file's tolerance");
    let mut errors = 0;
    for case in &vectors.cases {
        skips::ran("greeks_prices.json", &case.name);
        let name = case.name.as_str();
        let i = object(&case.input);
        let expected = object(&case.expected);
        let option_type = string(i.get("option_type").unwrap());
        let (underlying, strike, years, rate, volatility) = (
            num(i, "underlying"),
            num(i, "strike"),
            num(i, "years"),
            num(i, "rate"),
            num(i, "volatility"),
        );
        let got = match string(i.get("model").unwrap()) {
            "black76" => {
                assert!(i.get("dividend_yield").is_none(), "{name}");
                black76(underlying, strike, years, rate, volatility, option_type)
            }
            "bsm" => black_scholes(
                underlying,
                strike,
                years,
                rate,
                volatility,
                option_type,
                num_or(i, "dividend_yield", 0.0),
            ),
            other => panic!("{name}: model {other:?}"),
        };
        match expected.get("error") {
            Some(kind) => {
                assert_eq!(string(kind), "ValueError", "{name}");
                let err = got.err().unwrap_or_else(|| panic!("{name}: no error"));
                assert_eq!(err.contract_name(), "ValueError", "{name}: {err:?}");
                errors += 1;
            }
            None => {
                let got = got.unwrap_or_else(|e| panic!("{name}: {e}"));
                check_greeks(name, &got, expected, tol);
            }
        }
    }
    assert_eq!(errors, 6);
    skips::finish("greeks_prices.json");
}
