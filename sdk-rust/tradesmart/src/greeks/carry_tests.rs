//! Edges of the carry forward that the shared vectors do not cover.

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, TimeZone, Utc};

use super::carry::{adjusted_forward, option_forward, years_between};
use crate::time_input::IST;

fn day(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

fn now() -> DateTime<Utc> {
    IST.with_ymd_and_hms(2026, 11, 12, 10, 0, 0)
        .unwrap()
        .to_utc()
}

#[test]
fn an_overflowing_factor_is_an_error_naming_the_inputs() {
    let err = adjusted_forward(24200.0, -1e6, 1.0, 0.0, 0.0).unwrap_err();
    assert!(err.is_value());
    assert_eq!(
        err.to_string(),
        "rate - dividend_yield is out of range: exp(-(rate - dividend_yield) * (future_years - option_years)) \
         overflows a float (rate=-1000000.0, dividend_yield=0.0, future_years=1.0, option_years=0.0)"
    );
    for (rate, years, q) in [
        (f64::NEG_INFINITY, 1.0, 0.0),
        (0.065, 1.0, f64::INFINITY),
        (-0.5, f64::INFINITY, 0.0),
    ] {
        let err = adjusted_forward(100.0, rate, years, 0.0, q).unwrap_err();
        assert!(err.is_value(), "rate {rate}, years {years}, q {q}");
    }
}

#[test]
fn an_overflow_message_writes_the_inputs_in_pythons_text() {
    // Python's repr: an exponent with a sign and two digits (`-1e+20`, `5e-05`), as deviations.md says.
    let err = adjusted_forward(24200.0, -1e20, 0.2, 5e-5, 0.0).unwrap_err();
    assert_eq!(
        err.to_string(),
        "rate - dividend_yield is out of range: exp(-(rate - dividend_yield) * (future_years - option_years)) \
         overflows a float (rate=-1e+20, dividend_yield=0.0, future_years=0.2, option_years=5e-05)"
    );
    let err = adjusted_forward(24200.0, 0.0, 1e300, 0.0, f64::INFINITY).unwrap_err();
    assert!(
        err.to_string()
            .ends_with("(rate=0.0, dividend_yield=inf, future_years=1e+300, option_years=0.0)"),
        "{err}"
    );
}

#[test]
fn an_underflowing_factor_gives_zero_and_nan_passes_through() {
    assert_eq!(adjusted_forward(24200.0, 1e6, 0.2, 0.1, 0.0).unwrap(), 0.0);
    assert!(
        adjusted_forward(f64::NAN, 0.065, 1.0, 0.0, 0.0)
            .unwrap()
            .is_nan()
    );
    // inf * 0 is NaN, not an overflow.
    assert!(
        adjusted_forward(100.0, f64::INFINITY, 0.25, 0.25, 0.0)
            .unwrap()
            .is_nan()
    );
}

#[test]
fn an_expiry_time_overrides_the_close_for_both_expiries() {
    let (option, future) = (day(2026, 11, 26), day(2026, 12, 31));
    let close = NaiveTime::from_hms_opt(15, 30, 0);
    let on_nse = option_forward("NSE", option, future, 24200.0, 0.065, 0.0, now(), close).unwrap();
    let on_nfo = option_forward("NFO", option, future, 24200.0, 0.065, 0.0, now(), None).unwrap();
    assert_eq!(on_nse, on_nfo);
}

#[test]
fn an_exchange_without_a_close_and_no_expiry_time_is_refused_even_for_a_same_expiry_future() {
    let (option, future) = (day(2026, 11, 26), day(2026, 12, 31));
    for f in [future, option] {
        let err = option_forward("NSE", option, f, 24200.0, 0.065, 0.0, now(), None).unwrap_err();
        assert!(err.is_value());
        assert_eq!(
            err.to_string(),
            "unknown exchange 'NSE': pass expiry_time explicitly"
        );
    }
}

#[test]
fn mcx_in_any_letter_case_is_never_carried() {
    let got = option_forward(
        " mcx ",
        day(2026, 11, 26),
        day(2026, 12, 31),
        24200.5,
        0.5,
        0.0,
        now(),
        None,
    );
    assert_eq!(got.unwrap(), 24200.5);
}

#[test]
fn years_between_is_on_a_365_day_basis() {
    let start = now();
    assert_eq!(years_between(start, start + Duration::days(365)), 1.0);
    assert_eq!(
        years_between(start, start - Duration::seconds(1)),
        -1.0 / (365.0 * 86_400.0)
    );
    // A span too long for microseconds still counts.
    let far = start + Duration::days(365 * 200_000);
    assert!(years_between(start, far) > 190_000.0);
}
