//! The cost-of-carry forward and the year fractions it uses (contract §10.2 and §10.3; vectors `carry_forward.json`):
//! pure functions, no I/O and no state. Floating point by design: they feed the Greeks, which take and return floats.
//! Expiry instants come from [`expiry_instant`](crate::stream::chain_window::expiry_instant).
//!
//! The helpers behind `option_greeks`; they are not part of the public API.

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveTime, Utc};

use super::pricing::py_float;
use crate::error::Error;
use crate::stream::chain_window::{expiry_instant, normal};

/// The seconds of a 365-day year.
const SECONDS_PER_YEAR: f64 = 365.0 * 86_400.0;

/// The exchange whose options are written on the future itself: Black-76 on the future's price, no carry.
const OPTIONS_ON_FUTURES: &str = "MCX";

/// The year fraction from `start` to `end` on a 365-day basis; negative when `end` is earlier.
pub(crate) fn years_between(start: DateTime<Utc>, end: DateTime<Utc>) -> f64 {
    let span = end - start;
    let seconds = span
        .num_microseconds()
        .map_or_else(|| span.num_seconds() as f64, |us| us as f64 / 1e6);
    seconds / SECONDS_PER_YEAR
}

/// The expiry instant (IST) of a contract of `exchange` expiring on `date`: at `at` (a time of day in IST) when given,
/// else at the exchange's close.
///
/// # Errors
///
/// [`Error::Value`] for an exchange without a known close and no `at` (the message names the code, trimmed).
pub(crate) fn contract_expiry(
    exchange: &str,
    date: NaiveDate,
    at: Option<NaiveTime>,
) -> Result<DateTime<FixedOffset>, Error> {
    expiry_instant(exchange, date, at).ok_or_else(|| {
        Error::value(format!(
            "unknown exchange '{}': pass expiry_time explicitly",
            exchange.trim()
        ))
    })
}

/// Brings a future's price to the option's expiry: `F * exp(-(r - q) * (Tf - To))`, where `q` (`dividend_yield`) is the
/// index's dividend yield, or the foreign interest rate of a currency pair.
///
/// An `Ok` value is not always finite: a finite factor times a large price can overflow (a price of `1e300` times a
/// factor of `1e10` is `+inf`), so the caller checks the value before using it as a price.
///
/// # Errors
///
/// [`Error::Value`] for a carry factor too large for a float (an absurd but finite rate or yield, or an exponent of
/// `+inf`). A factor that underflows to 0 gives 0; NaN inputs give NaN.
pub(crate) fn adjusted_forward(
    future_price: f64,
    rate: f64,
    future_years: f64,
    option_years: f64,
    dividend_yield: f64,
) -> Result<f64, Error> {
    let factor = (-(rate - dividend_yield) * (future_years - option_years)).exp();
    if factor.is_infinite() {
        return Err(Error::value(format!(
            "rate - dividend_yield is out of range: exp(-(rate - dividend_yield) * (future_years - option_years)) \
             overflows a float (rate={}, dividend_yield={}, future_years={}, option_years={})",
            py_float(rate),
            py_float(dividend_yield),
            py_float(future_years),
            py_float(option_years)
        )));
    }
    Ok(future_price * factor)
}

/// The Black-76 forward of an option from the price of a future: carried to the option's expiry
/// ([`adjusted_forward`], the year fractions from `now` to each expiry instant) on every exchange except MCX (options on
/// the future itself), and used as it is for a future of the option's own expiry date, whatever the dividend yield.
/// `expiry_time` (a time of day in IST) overrides the exchange close for both expiries.
///
/// As with [`adjusted_forward`], an `Ok` value can be infinite (or NaN for a NaN price): the caller checks it.
///
/// # Errors
///
/// [`Error::Value`] for an exchange without a known close and no `expiry_time` (the option's expiry instant is refused
/// whatever the future), or an overflowing carry factor.
#[allow(clippy::too_many_arguments)]
pub(crate) fn option_forward(
    exchange: &str,
    option_expiry: NaiveDate,
    future_expiry: NaiveDate,
    future_price: f64,
    rate: f64,
    dividend_yield: f64,
    now: DateTime<Utc>,
    expiry_time: Option<NaiveTime>,
) -> Result<f64, Error> {
    let option_instant = contract_expiry(exchange, option_expiry, expiry_time)?.to_utc();
    if option_expiry == future_expiry || normal(exchange) == OPTIONS_ON_FUTURES {
        return Ok(future_price);
    }
    let future_instant = contract_expiry(exchange, future_expiry, expiry_time)?.to_utc();
    adjusted_forward(
        future_price,
        rate,
        years_between(now, future_instant),
        years_between(now, option_instant),
        dividend_yield,
    )
}
