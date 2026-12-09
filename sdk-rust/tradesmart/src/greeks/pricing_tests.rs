//! The Greeks beyond the conformance vectors: every input at the edges stays finite or `None` and never panics, the
//! error messages, the option and model words, the normal law.

use std::panic::catch_unwind;

use super::normal::{cdf, erfc};
use super::pricing::py_float;
use super::*;
use crate::error::Error;

/// Every `Some` field and `years_to_expiry` of `g` is finite; `None` where `why` names the case.
fn assert_finite(g: &Greeks, why: &str) {
    for (field, v) in [
        ("price", g.price),
        ("iv", g.iv),
        ("delta", g.delta),
        ("gamma", g.gamma),
        ("theta", g.theta),
        ("vega", g.vega),
        ("rho", g.rho),
        ("years_to_expiry", Some(g.years_to_expiry)),
    ] {
        if let Some(v) = v {
            assert!(v.is_finite(), "{why}: {field} = {v}");
        }
    }
}

/// One call under `catch_unwind`: a panic fails the case, an error must be a `ValueError`, a result must be finite.
/// Returns whether the call succeeded.
fn check_call<T>(why: &str, call: impl FnOnce() -> Result<T, Error>, finite: impl Fn(&T)) -> bool {
    let result = catch_unwind(std::panic::AssertUnwindSafe(call))
        .unwrap_or_else(|_| panic!("{why}: panicked"));
    match result {
        Ok(v) => {
            finite(&v);
            true
        }
        Err(e) => {
            assert!(e.is_value(), "{why}: {e:?} is not a ValueError");
            assert_eq!(e.contract_name(), "ValueError", "{why}");
            false
        }
    }
}

/// All four functions at one point; `price` is the traded price of the two price functions.
#[allow(clippy::too_many_arguments)]
fn all_four(
    u: f64,
    k: f64,
    years: f64,
    rate: f64,
    vol: f64,
    q: f64,
    price: f64,
    option_type: &str,
) -> usize {
    let why = format!(
        "u={u:e} k={k:e} years={years:e} rate={rate:e} vol={vol:e} q={q:e} price={price:e} {option_type}"
    );
    let greeks = |g: &Greeks| assert_finite(g, &why);
    let mut ok = 0;
    ok += usize::from(check_call(
        &format!("black76 {why}"),
        || black76(u, k, years, rate, vol, option_type),
        greeks,
    ));
    ok += usize::from(check_call(
        &format!("black_scholes {why}"),
        || black_scholes(u, k, years, rate, vol, option_type, q),
        greeks,
    ));
    for model in [Model::Black76, Model::Bsm] {
        ok += usize::from(check_call(
            &format!("implied_volatility {model} {why}"),
            || {
                let options = IvOptions::default().model(model).dividend_yield(q);
                implied_volatility(price, u, k, years, rate, option_type, options)
            },
            |iv: &Option<f64>| {
                if let Some(iv) = iv {
                    assert!(iv.is_finite(), "{why}: iv = {iv}");
                }
            },
        ));
        ok += usize::from(check_call(
            &format!("greeks_from_price {model} {why}"),
            || {
                let options = FromPriceOptions::default()
                    .model(model)
                    .dividend_yield(q)
                    .tick_size(0.05);
                greeks_from_price(Some(price), Some(u), k, years, rate, option_type, options)
            },
            greeks,
        ));
    }
    ok
}

/// The edges: years of a few seconds or `1e-9`, a strike `1e-6` or `1e6` times the underlying, volatility `4.999`,
/// rate `±1e300`, NaN or infinite inputs. Every field is finite or `None`, nothing panics, an error is only a
/// `ValueError`. Beyond those, points whose intermediate values do overflow or underflow (years `1e308`, volatility
/// `5e-324`, sizes `1e300`), so the `None` of a non-finite value is exercised too.
#[test]
fn greeks_stay_finite_at_the_edges() {
    let years = [1e-9, 3.0 / (365.0 * 24.0 * 3600.0), 0.0, -1.0, 1e308];
    let sizes = [1e-6, 1.0, 1e6, 1e300];
    let vols = [1e-4, 4.999, 5e-324];
    let rates = [0.0, 1e300, -1e300];
    let (mut calls, mut ok) = (0, 0);
    for &y in &years {
        for &u in &sizes {
            for &k in &sizes {
                for &vol in &vols {
                    for &rate in &rates {
                        for option_type in ["CE", "PE"] {
                            for &price in &sizes {
                                ok += all_four(u, k, y, rate, vol, rate, price, option_type);
                                calls += 6;
                            }
                        }
                    }
                }
            }
        }
    }
    // Most points succeed; a rate of -1e300 overflows its discount factor (a ValueError) once years > 0.
    assert!(ok > calls / 2, "{ok} of {calls} calls succeeded");

    // The dividend yield on its own, over the same grid, with an ordinary rate: 0 and `±1e300` (the loop above ties it
    // to the rate).
    let mut yield_ok = 0;
    for &y in &years {
        for &u in &sizes {
            for &k in &sizes {
                for &vol in &vols {
                    for q in [0.0, 1e300, -1e300] {
                        for option_type in ["CE", "PE"] {
                            for &price in &sizes {
                                yield_ok += all_four(u, k, y, 0.065, vol, q, price, option_type);
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(yield_ok > 0, "no dividend-yield point succeeded");

    // Every parameter non-finite in turn, the others ordinary.
    let base = [100.0, 100.0, 0.25, 0.065, 0.2, 0.0, 3.0];
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        for slot in 0..base.len() {
            let mut p = base;
            p[slot] = bad;
            for option_type in ["CE", "PE"] {
                all_four(p[0], p[1], p[2], p[3], p[4], p[5], p[6], option_type);
            }
        }
    }
    // The tick size and a missing price or underlying of greeks_from_price.
    for tick in [f64::NAN, f64::INFINITY, -1.0, 1e300] {
        check_call(
            "tick",
            || {
                let options = FromPriceOptions::default().tick_size(tick);
                greeks_from_price(Some(3.0), Some(100.0), 100.0, 0.25, 0.065, "CE", options)
            },
            |g: &Greeks| assert_finite(g, "tick"),
        );
    }
    for (price, u) in [
        (None, Some(100.0)),
        (Some(3.0), None),
        (None, None),
        (Some(f64::NAN), Some(f64::INFINITY)),
    ] {
        let g = greeks_from_price(
            price,
            u,
            100.0,
            0.25,
            0.065,
            "CE",
            FromPriceOptions::default(),
        )
        .unwrap();
        assert_eq!(g.status, "no_price");
        assert_finite(&g, "no price");
    }
}

#[test]
fn gamma_is_none_when_the_volatility_underflows() {
    // σ·√t underflows to 0: d1 takes its limit, gamma has no value, nothing is NaN.
    let g = black76(110.0, 100.0, 0.25, 0.065, 5e-324, "CE").unwrap();
    assert_eq!(g.gamma, None);
    assert_eq!(g.delta.map(f64::round), Some(1.0));
    assert_finite(&g, "underflow");
    let g = black76(100.0, 100.0, 0.25, 0.0, 5e-324, "PE").unwrap();
    assert_eq!(g.gamma, None);
    assert_finite(&g, "underflow at the money");
}

#[test]
fn the_status_follows_the_time_left() {
    let at = |years| black76(100.0, 100.0, years, 0.065, 0.2, "CE").unwrap();
    assert_eq!(at(0.25).status, "ok");
    assert_eq!(at(NEAR_EXPIRY_YEARS).status, "ok");
    assert_eq!(at(NEAR_EXPIRY_YEARS / 3.0).status, "near_expiry");
    // The formulas floor the time at one minute; the result reports the real time.
    let tiny = at(1e-9);
    assert_eq!(tiny.years_to_expiry, 1e-9);
    assert_eq!(tiny.price, at(MIN_YEARS).price);
    let expired = black76(105.0, 100.0, 0.0, 0.065, 0.2, "CE").unwrap();
    assert_eq!(expired.status, "expired");
    assert_eq!(expired.price, Some(5.0));
    assert_eq!(expired.delta, Some(1.0));
    assert_eq!(expired.iv, None);
}

#[test]
fn errors_carry_pythons_messages_without_a_price() {
    let message = |r: Result<Greeks, Error>| {
        let e = r.unwrap_err();
        assert!(e.is_value(), "{e:?}");
        e.to_string()
    };
    assert_eq!(
        message(black76(100.0, 100.0, 0.25, 0.065, 0.2, "XX")),
        "option_type must be 'CE'/'CALL' or 'PE'/'PUT'"
    );
    assert_eq!(
        message(black76(-3.5, 100.0, 0.25, 0.065, 0.2, "CE")),
        "underlying price must be a positive finite number"
    );
    assert_eq!(
        message(black_scholes(100.0, 0.0, 0.25, 0.065, 0.2, "CE", 0.0)),
        "strike must be a positive finite number"
    );
    assert_eq!(
        message(black76(100.0, 100.0, 0.25, 0.065, 0.0, "CE")),
        "volatility must be a positive finite number"
    );
    assert_eq!(
        message(black76(100.0, 100.0, f64::NAN, 0.065, 0.2, "CE")),
        "years must be a finite number, got nan"
    );
    assert_eq!(
        message(black76(100.0, 100.0, 0.25, f64::INFINITY, 0.2, "CE")),
        "rate must be a finite number, got inf"
    );
    assert_eq!(
        message(black_scholes(
            100.0,
            100.0,
            0.25,
            0.065,
            0.2,
            "CE",
            f64::NEG_INFINITY
        )),
        "dividend_yield must be a finite number, got -inf"
    );
    assert_eq!(
        message(black76(100.0, 100.0, 0.25, -1e6, 0.2, "PE")),
        "rate is out of range: exp(-rate * years) overflows a float (rate=-1000000.0, years=0.25)"
    );
    assert_eq!(
        message(black_scholes(100.0, 100.0, 1e-9, 0.065, 0.2, "CE", -1e300)),
        "dividend_yield is out of range: exp(-dividend_yield * years) overflows a float \
         (dividend_yield=-1e+300, years=1.902587519025875e-06)"
    );
    let options = FromPriceOptions::default().tick_size(f64::NAN);
    assert_eq!(
        message(greeks_from_price(
            Some(3.0),
            Some(100.0),
            100.0,
            0.25,
            0.065,
            "CE",
            options
        )),
        "tick_size must be a finite number, got nan"
    );
    let e =
        implied_volatility(3.0, 100.0, 100.0, 0.25, -1e6, "CE", IvOptions::default()).unwrap_err();
    assert!(e.to_string().starts_with("rate is out of range"), "{e}");
}

#[test]
fn option_types_and_models_are_read_trimmed_in_any_case() {
    for (text, call) in [
        (" ce ", true),
        ("Call", true),
        ("pe", false),
        ("PUT\t", false),
    ] {
        let g = black76(100.0, 90.0, 0.25, 0.065, 0.2, text).unwrap();
        assert_eq!(g.delta.is_some_and(|d| d > 0.0), call, "{text:?}");
    }
    for text in ["", "C", "CEE", "P E", "call option"] {
        assert!(
            black76(100.0, 90.0, 0.25, 0.065, 0.2, text).is_err(),
            "{text:?}"
        );
    }
    assert_eq!(" BSM ".parse::<Model>().unwrap(), Model::Bsm);
    assert_eq!("Black76\n".parse::<Model>().unwrap(), Model::Black76);
    let e = "heston".parse::<Model>().unwrap_err();
    assert!(e.is_value());
    assert_eq!(e.to_string(), "model must be 'black76' or 'bsm'");
    assert_eq!(Model::default(), Model::Black76);
    assert_eq!(Model::Bsm.to_string(), "bsm");
    assert_eq!(Model::Black76.as_str(), "black76");
}

#[test]
fn options_default_to_black76_without_yield_or_tick() {
    let iv = IvOptions::default();
    assert_eq!(
        (iv.model, iv.dividend_yield),
        (Model::Black76, DEFAULT_DIVIDEND_YIELD)
    );
    let fp = FromPriceOptions::default();
    assert_eq!(
        (fp.model, fp.dividend_yield, fp.tick_size),
        (Model::Black76, 0.0, 0.0)
    );
    let fp = fp.model(Model::Bsm).dividend_yield(0.01).tick_size(0.05);
    assert_eq!(
        (fp.model, fp.dividend_yield, fp.tick_size),
        (Model::Bsm, 0.01, 0.05)
    );
    assert_eq!(DEFAULT_RATE, 0.065);
    assert_eq!(MIN_YEARS, 1.0 / 525_600.0);
    assert_eq!(NEAR_EXPIRY_YEARS, 30.0 / 525_600.0);
}

#[test]
fn half_a_tick_above_intrinsic_has_no_implied_volatility() {
    // A deep in-the-money call priced just inside half a tick above its discounted intrinsic value.
    let (u, k, years, rate): (f64, f64, f64, f64) = (120.0, 100.0, 0.1, 0.065);
    let intrinsic = (u - k) * (-rate * years).exp();
    let options = FromPriceOptions::default().tick_size(0.1);
    let g = greeks_from_price(
        Some(intrinsic + 0.04),
        Some(u),
        k,
        years,
        rate,
        "CE",
        options,
    )
    .unwrap();
    assert_eq!(g.status, "price_at_or_below_intrinsic");
    assert_eq!((g.iv, g.delta, g.gamma), (None, Some(1.0), Some(0.0)));
    assert_eq!(g.price, Some(intrinsic + 0.04));
}

#[test]
fn py_float_writes_pythons_repr() {
    for (v, want) in [
        (0.25, "0.25"),
        (-1e6, "-1000000.0"),
        (1e300, "1e+300"),
        (-1e300, "-1e+300"),
        (1.5e-7, "1.5e-07"),
        (1e-5, "1e-05"),
        (0.0001, "0.0001"),
        (1e15, "1000000000000000.0"),
        (1e16, "1e+16"),
        (5e-324, "5e-324"),
        (0.0, "0.0"),
        (f64::NAN, "nan"),
        (f64::INFINITY, "inf"),
        (f64::NEG_INFINITY, "-inf"),
    ] {
        assert_eq!(py_float(v), want, "{v:?}");
    }
}

#[test]
fn erfc_matches_the_reference_in_every_branch() {
    // Python's math.erfc, one value per branch of the msun routine.
    for (x, want) in [
        (0.0, 1.0),
        (1e-20, 1.0),
        (0.1, 0.8875370839817152),
        (0.5, 0.4795001221869535),
        (-0.5, 1.5204998778130465),
        (1.0, 0.15729920705028513),
        (-1.0, 1.8427007929497148),
        (2.0, 0.004677734981047266),
        (-2.0, 1.9953222650189528),
        (5.0, 1.537459794428035e-12),
        (-5.0, 1.9999999999984626),
        (27.0, 5.2370464393526e-319),
        (30.0, 0.0),
        (-7.0, 2.0),
        (f64::INFINITY, 0.0),
        (f64::NEG_INFINITY, 2.0),
    ] {
        let got = erfc(x);
        assert!(
            (got - want).abs() <= 1e-15 * want.abs().max(1e-300),
            "erfc({x}) = {got:e}, want {want:e}"
        );
    }
    assert!(erfc(f64::NAN).is_nan());
    assert_eq!(cdf(0.0), 0.5);
    assert!((cdf(1.959963984540054) - 0.975).abs() < 1e-15);
}
