//! The shared conformance vectors (`specifications/conformance/*.json`), one module per vector file. Test code
//! only (`cfg(test)` in `lib.rs`).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod buildup;
mod carry_forward;
mod chain_holders;
mod chain_window;
mod checksum;
mod completeness;
mod config_defaults;
mod contract_selection;
mod environment;
mod expiry_instants;
mod greeks_edge_cases;
mod greeks_prices;
mod implied_volatility;
mod jdata_encoding;
mod max_pain;
mod not_ok_classification;
mod oco_requests;
mod oco_rows;
mod order_validation;
mod outcome_words;
mod pcr;
mod read_payloads;
mod rejection_texts;
mod request_names;
mod retry_schedule;
mod round_to_tick;
mod scrip_keys;
mod script_master_freshness;
mod script_master_parse;
mod skips;
mod slice_plan;
mod stream_backlog;
mod success_words;
mod time_conversion;
mod token_expiry;
mod token_file;
mod transport_failures;
mod ws_connect_ack;

/// What the three Greeks modules share: reading float inputs, the tolerance and comparing a [`Greeks`] result.
#[allow(clippy::float_arithmetic)] // comparing floats at a tolerance
pub(super) mod greeks_check {
    use std::collections::BTreeSet;

    use crate::greeks::Greeks;
    use crate::raw::{RawObject, RawValue};
    use crate::testsupport::{VectorFile, object, string};

    /// The fields of a [`Greeks`] result, as the vectors name them.
    const FIELDS: [&str; 9] = [
        "delta",
        "gamma",
        "iv",
        "price",
        "rho",
        "status",
        "theta",
        "vega",
        "years_to_expiry",
    ];

    /// A JSON number, or the string `NaN`, `Infinity` or `-Infinity` (a non-finite input).
    fn float_of(v: &RawValue, key: &str) -> f64 {
        match v {
            RawValue::Number(n) => n.as_str().parse().unwrap_or_else(|e| panic!("{key}: {e}")),
            RawValue::String(s) => match s.as_str() {
                "NaN" => f64::NAN,
                "Infinity" => f64::INFINITY,
                "-Infinity" => f64::NEG_INFINITY,
                other => panic!("{key}: {other:?} is not a number"),
            },
            other => panic!("{key} is {other:?}, want a number"),
        }
    }

    /// The input `key` as a float (it must be present and not null).
    pub(crate) fn num(o: &RawObject, key: &str) -> f64 {
        float_of(o.get(key).unwrap_or_else(|| panic!("no {key}")), key)
    }

    /// The input `key` as a float, `None` for null.
    pub(crate) fn opt_num(o: &RawObject, key: &str) -> Option<f64> {
        match o.get(key).unwrap_or_else(|| panic!("no {key}")) {
            RawValue::Null => None,
            v => Some(float_of(v, key)),
        }
    }

    /// The input `key` as a float, `default` when absent.
    pub(crate) fn num_or(o: &RawObject, key: &str, default: f64) -> f64 {
        o.get(key).map_or(default, |v| float_of(v, key))
    }

    /// The file's tolerance `(abs, rel)` (a missing `rel` is 0).
    pub(crate) fn tolerance(vectors: &VectorFile) -> (f64, f64) {
        let t = object(vectors.tolerance.as_ref().unwrap());
        (num(t, "abs"), num_or(t, "rel", 0.0))
    }

    /// `|got − want| ≤ abs + rel·|want|`.
    pub(crate) fn close(got: f64, want: f64, (abs, rel): (f64, f64)) -> bool {
        (got - want).abs() <= abs + rel * want.abs()
    }

    /// `got` against the expected number or null `want` of field `field`.
    pub(crate) fn check_value(
        name: &str,
        field: &str,
        got: Option<f64>,
        want: &RawValue,
        tol: (f64, f64),
    ) {
        match (got, want) {
            (None, RawValue::Null) => {}
            (Some(g), RawValue::Number(_)) => {
                let w = float_of(want, field);
                assert!(g.is_finite(), "{name}: {field} = {g} is not finite");
                assert!(close(g, w, tol), "{name}: {field} = {g:?}, want {w:?}");
            }
            (g, w) => panic!("{name}: {field} = {g:?}, want {w:?}"),
        }
    }

    /// Every field of `got` against `expected`, which must name exactly the [`Greeks`] fields.
    pub(crate) fn check_greeks(name: &str, got: &Greeks, expected: &RawObject, tol: (f64, f64)) {
        let keys: BTreeSet<&str> = expected.keys().collect();
        assert_eq!(keys, BTreeSet::from(FIELDS), "{name}: the expected fields");
        let want = |k: &str| expected.get(k).unwrap();
        check_value(name, "price", got.price, want("price"), tol);
        check_value(name, "iv", got.iv, want("iv"), tol);
        check_value(name, "delta", got.delta, want("delta"), tol);
        check_value(name, "gamma", got.gamma, want("gamma"), tol);
        check_value(name, "theta", got.theta, want("theta"), tol);
        check_value(name, "vega", got.vega, want("vega"), tol);
        check_value(name, "rho", got.rho, want("rho"), tol);
        check_value(
            name,
            "years_to_expiry",
            Some(got.years_to_expiry),
            want("years_to_expiry"),
            tol,
        );
        assert_eq!(got.status, string(want("status")), "{name}: status");
    }
}
