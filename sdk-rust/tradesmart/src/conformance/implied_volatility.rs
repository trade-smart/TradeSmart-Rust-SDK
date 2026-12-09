//! `implied_volatility.json` through [`implied_volatility`]: the volatility within abs 1e-6 (`null` as `None`), and a
//! returned volatility re-prices the option ([`black76`] or [`black_scholes`] at that volatility) within 1e-8 of the
//! input price. `model` is parsed as a [`Model`] (`heston` is the [`Error::Value`](crate::Error) of the case);
//! `volatility_used` is informational.

use super::greeks_check::{check_value, close, num, num_or, tolerance};
use super::skips;
use crate::error::Error;
use crate::greeks::{IvOptions, Model, black_scholes, black76, implied_volatility};
use crate::testsupport::{load_vectors, object, string};

/// The price tolerance of the solver: a returned volatility re-prices within it.
const PRICE_TOLERANCE: (f64, f64) = (1e-8, 0.0);

#[test]
fn every_case() {
    let vectors = load_vectors("implied_volatility.json");
    assert_eq!(
        vectors.cases.len(),
        80,
        "a case was added or removed: check this test"
    );
    let tol = tolerance(&vectors);
    assert_eq!(tol, (1e-6, 0.0), "the file's tolerance");
    let (mut errors, mut repriced) = (0, 0);
    for case in &vectors.cases {
        skips::ran("implied_volatility.json", &case.name);
        let name = case.name.as_str();
        let i = object(&case.input);
        let expected = object(&case.expected);
        let mut keys: Vec<&str> = expected.keys().collect();
        keys.sort_unstable();
        assert!(
            keys == ["iv"] || keys == ["error"],
            "{name}: the expected keys are {keys:?}"
        );
        let option_type = string(i.get("option_type").unwrap());
        let (price, underlying, strike, years, rate) = (
            num(i, "option_price"),
            num(i, "underlying"),
            num(i, "strike"),
            num(i, "years"),
            num(i, "rate"),
        );
        let q = num_or(i, "dividend_yield", 0.0);
        let got = string(i.get("model").unwrap())
            .parse::<Model>()
            .and_then(|model| {
                let options = IvOptions::default().model(model).dividend_yield(q);
                implied_volatility(price, underlying, strike, years, rate, option_type, options)
                    .map(|iv| (model, iv))
            });
        if let Some(kind) = expected.get("error") {
            assert_eq!(string(kind), "ValueError", "{name}");
            let err: Error = got.err().unwrap_or_else(|| panic!("{name}: no error"));
            assert_eq!(err.contract_name(), "ValueError", "{name}: {err:?}");
            errors += 1;
            continue;
        }
        let (model, iv) = got.unwrap_or_else(|e| panic!("{name}: {e}"));
        check_value(name, "iv", iv, expected.get("iv").unwrap(), tol);
        let Some(iv) = iv else {
            continue;
        };
        let again = match model {
            Model::Black76 => black76(underlying, strike, years, rate, iv, option_type),
            Model::Bsm => black_scholes(underlying, strike, years, rate, iv, option_type, q),
        }
        .unwrap_or_else(|e| panic!("{name}: re-pricing: {e}"));
        let p = again.price.unwrap_or_else(|| panic!("{name}: no price"));
        assert!(
            close(p, price, PRICE_TOLERANCE),
            "{name}: re-priced at {p:?}, want {price:?}"
        );
        repriced += 1;
    }
    assert_eq!(errors, 5);
    assert!(repriced >= 60, "only {repriced} cases re-priced");
    skips::finish("implied_volatility.json");
}
