//! `greeks_edge_cases.json` through [`greeks_from_price`]: every value within abs 1e-6 + rel 1e-6, `null` as `None`
//! (a `null` option price or underlying is `None`), the status and `years_to_expiry`. `model` is parsed as a
//! [`Model`] (`heston` is the [`Error::Value`](crate::Error) of the case).

use super::greeks_check::{check_greeks, num, opt_num, tolerance};
use super::skips;
use crate::error::Error;
use crate::greeks::{FromPriceOptions, Model, greeks_from_price};
use crate::testsupport::{load_vectors, object, string};

#[test]
fn every_case() {
    let vectors = load_vectors("greeks_edge_cases.json");
    assert_eq!(
        vectors.cases.len(),
        64,
        "a case was added or removed: check this test"
    );
    let tol = tolerance(&vectors);
    assert_eq!(tol, (1e-6, 1e-6), "the file's tolerance");
    let mut errors = 0;
    for case in &vectors.cases {
        skips::ran("greeks_edge_cases.json", &case.name);
        let name = case.name.as_str();
        let i = object(&case.input);
        let expected = object(&case.expected);
        let option_type = string(i.get("option_type").unwrap());
        let got = string(i.get("model").unwrap())
            .parse::<Model>()
            .and_then(|model| {
                let options = FromPriceOptions::default()
                    .model(model)
                    .dividend_yield(num(i, "dividend_yield"))
                    .tick_size(num(i, "tick_size"));
                greeks_from_price(
                    opt_num(i, "option_price"),
                    opt_num(i, "underlying"),
                    num(i, "strike"),
                    num(i, "years"),
                    num(i, "rate"),
                    option_type,
                    options,
                )
            });
        match expected.get("error") {
            Some(kind) => {
                assert_eq!(string(kind), "ValueError", "{name}");
                let err: Error = got.err().unwrap_or_else(|| panic!("{name}: no error"));
                assert_eq!(err.contract_name(), "ValueError", "{name}: {err:?}");
                errors += 1;
            }
            None => {
                let got = got.unwrap_or_else(|e| panic!("{name}: {e}"));
                check_greeks(name, &got, expected, tol);
            }
        }
    }
    assert_eq!(errors, 7);
    skips::finish("greeks_edge_cases.json");
}
