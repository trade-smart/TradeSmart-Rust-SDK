//! The option models (Black-76, Black-Scholes-Merton), the implied-volatility solver and the expiry-day rules,
//! following the Python SDK's `greeks.py` operation for operation (no fused multiply-add, the same order of every sum
//! and product), so the results agree with it to the vectors' tolerances.

use std::fmt;
use std::str::FromStr;

use super::normal::{cdf, pdf};
use super::records_gen::Greeks;
use crate::core::fields::py_strip;
use crate::error::Error;

/// The default risk-free rate: 6.5 % a year, continuously compounded.
pub const DEFAULT_RATE: f64 = 0.065;

/// The default dividend yield (annual, continuous): used by Black-Scholes-Merton (and by the futures carry of the
/// clients' `option_greeks`); the Black-76 formulas ignore it.
pub const DEFAULT_DIVIDEND_YIELD: f64 = 0.0;

/// One minute, in years of 365 days: the floor applied to the time to expiry inside the formulas.
pub const MIN_YEARS: f64 = 1.0 / (365.0 * 24.0 * 60.0);

/// Thirty minutes, in years of 365 days: below this a live result has the status `near_expiry`.
pub const NEAR_EXPIRY_YEARS: f64 = 30.0 / (365.0 * 24.0 * 60.0);

const DAYS_PER_YEAR: f64 = 365.0;
const D_CLAMP: f64 = 40.0;
const IV_LOW: f64 = 1e-4;
const IV_HIGH: f64 = 5.0;
const IV_PRICE_TOL: f64 = 1e-8;
const IV_MAX_ITER: usize = 200;
const IV_START: f64 = 0.3;

const STATUS_OK: &str = "ok";
const STATUS_NEAR_EXPIRY: &str = "near_expiry";
const STATUS_EXPIRED: &str = "expired";
const STATUS_NO_PRICE: &str = "no_price";
const STATUS_INTRINSIC: &str = "price_at_or_below_intrinsic";

/// The option model of [`implied_volatility`] and [`greeks_from_price`].
///
/// Parsed from `black76` or `bsm` (surrounding white space ignored, any letter case); any other text is an
/// [`Error::Value`]. Prints as that name.
///
/// ```
/// use tradesmart::greeks::Model;
///
/// let model: Model = " BSM ".parse()?;
/// assert_eq!(model, Model::Bsm);
/// assert!("heston".parse::<Model>().is_err_and(|e| e.is_value()));
/// # Ok::<(), tradesmart::Error>(())
/// ```
///
/// The enum is `#[non_exhaustive]`: a later version may add a model, so a `match` outside this crate needs a
/// wildcard arm.
///
/// ```
/// use tradesmart::greeks::Model;
///
/// let name = match Model::Bsm {
///     Model::Black76 => "futures",
///     Model::Bsm => "spot",
///     _ => "other",
/// };
/// assert_eq!(name, "spot");
/// ```
///
/// ```compile_fail,E0004
/// use tradesmart::greeks::Model;
///
/// let name = match Model::Bsm {
///     Model::Black76 => "futures",
///     Model::Bsm => "spot",
/// };
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Model {
    /// Black-76 on the underlying future's price (the default): the dividend yield does not enter the model, as a
    /// futures price already reflects dividends.
    #[default]
    Black76,
    /// Black-Scholes-Merton on the spot price with a continuous annual dividend yield.
    Bsm,
}

impl Model {
    /// The model's name: `black76` or `bsm`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Black76 => "black76",
            Self::Bsm => "bsm",
        }
    }
}

impl fmt::Display for Model {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Model {
    type Err = Error;

    /// `black76` or `bsm`, trimmed, any letter case; anything else is an [`Error::Value`] (the text is not repeated in
    /// the message).
    fn from_str(s: &str) -> Result<Self, Error> {
        match py_strip(s).to_lowercase().as_str() {
            "black76" => Ok(Self::Black76),
            "bsm" => Ok(Self::Bsm),
            _ => Err(Error::value("model must be 'black76' or 'bsm'")),
        }
    }
}

/// The optional parameters of [`implied_volatility`]: the model (default [`Model::Black76`]) and the dividend yield
/// (default [`DEFAULT_DIVIDEND_YIELD`], used by [`Model::Bsm`] only).
///
/// ```
/// use tradesmart::greeks::{IvOptions, Model};
///
/// let options = IvOptions::default().model(Model::Bsm).dividend_yield(0.012);
/// # let _ = options;
/// ```
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct IvOptions {
    /// The model; `underlying` is the future's price for [`Model::Black76`] and the spot price for [`Model::Bsm`].
    pub model: Model,
    /// The continuous annual dividend yield of [`Model::Bsm`] (0.012 is 1.2 %); it must be finite.
    pub dividend_yield: f64,
}

impl IvOptions {
    /// Sets [`IvOptions::model`].
    #[must_use]
    pub fn model(mut self, model: Model) -> Self {
        self.model = model;
        self
    }

    /// Sets [`IvOptions::dividend_yield`].
    #[must_use]
    pub fn dividend_yield(mut self, dividend_yield: f64) -> Self {
        self.dividend_yield = dividend_yield;
        self
    }
}

/// The optional parameters of [`greeks_from_price`]: the model (default [`Model::Black76`]), the dividend yield
/// (default [`DEFAULT_DIVIDEND_YIELD`], used by [`Model::Bsm`] only) and the option's tick size (default 0, unknown).
///
/// ```
/// use tradesmart::greeks::{FromPriceOptions, Model};
///
/// let options = FromPriceOptions::default().model(Model::Black76).tick_size(0.05);
/// # let _ = options;
/// ```
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FromPriceOptions {
    /// The model; `underlying` is the future's price for [`Model::Black76`] and the spot price for [`Model::Bsm`].
    pub model: Model,
    /// The continuous annual dividend yield of [`Model::Bsm`] (0.012 is 1.2 %); it must be finite.
    pub dividend_yield: f64,
    /// The option's tick size (0 when unknown; a negative one counts as 0); it must be finite. A price within half a
    /// tick of the discounted intrinsic value has no implied volatility.
    pub tick_size: f64,
}

impl FromPriceOptions {
    /// Sets [`FromPriceOptions::model`].
    #[must_use]
    pub fn model(mut self, model: Model) -> Self {
        self.model = model;
        self
    }

    /// Sets [`FromPriceOptions::dividend_yield`].
    #[must_use]
    pub fn dividend_yield(mut self, dividend_yield: f64) -> Self {
        self.dividend_yield = dividend_yield;
        self
    }

    /// Sets [`FromPriceOptions::tick_size`].
    #[must_use]
    pub fn tick_size(mut self, tick_size: f64) -> Self {
        self.tick_size = tick_size;
        self
    }
}

/// Black-76 price and Greeks of a European option on a future (`forward` is the future's price).
///
/// `delta` and `gamma` are with respect to the future's price; `rho` holds it fixed. `years <= 0` gives the
/// at-expiry result (status `expired`). `option_type` is `CE`, `CALL`, `PE` or `PUT` (trimmed, any letter case).
///
/// # Errors
///
/// [`Error::Value`] for another option type, a `forward`, `strike` or `volatility` that is not a positive finite
/// number, a `years` or `rate` that is not finite, or a `rate` so large that `exp(-rate * years)` overflows.
///
/// ```
/// use tradesmart::greeks::black76;
///
/// let g = black76(24_000.0, 24_000.0, 7.0 / 365.0, 0.065, 0.15, "CE")?;
/// assert_eq!(g.status, "ok");
/// assert!(g.delta.is_some_and(|d| d > 0.5 && d < 0.6));
/// # Ok::<(), tradesmart::Error>(())
/// ```
pub fn black76(
    forward: f64,
    strike: f64,
    years: f64,
    rate: f64,
    volatility: f64,
    option_type: &str,
) -> Result<Greeks, Error> {
    let is_call = parse_option_type(option_type)?;
    validate(forward, strike, years, rate, 0.0)?;
    require_positive("volatility", volatility)?;
    model_greeks(
        forward, strike, years, rate, volatility, is_call, 0.0, false,
    )
}

/// Black-Scholes-Merton price and Greeks on the spot price with a continuous annual `dividend_yield`
/// ([`DEFAULT_DIVIDEND_YIELD`] is 0).
///
/// `years <= 0` gives the at-expiry result (status `expired`). `option_type` is `CE`, `CALL`, `PE` or `PUT`
/// (trimmed, any letter case).
///
/// # Errors
///
/// [`Error::Value`] for another option type, a `spot`, `strike` or `volatility` that is not a positive finite number,
/// a `years`, `rate` or `dividend_yield` that is not finite, or a rate or yield so large that its discount factor
/// overflows.
///
/// ```
/// use tradesmart::greeks::black_scholes;
///
/// let g = black_scholes(42.0, 40.0, 0.5, 0.1, 0.2, "CE", 0.0)?;
/// assert!(g.price.is_some_and(|p| (p - 4.7594).abs() < 1e-4));
/// # Ok::<(), tradesmart::Error>(())
/// ```
pub fn black_scholes(
    spot: f64,
    strike: f64,
    years: f64,
    rate: f64,
    volatility: f64,
    option_type: &str,
    dividend_yield: f64,
) -> Result<Greeks, Error> {
    let is_call = parse_option_type(option_type)?;
    validate(spot, strike, years, rate, dividend_yield)?;
    require_positive("volatility", volatility)?;
    model_greeks(
        spot,
        strike,
        years,
        rate,
        volatility,
        is_call,
        dividend_yield,
        true,
    )
}

/// The volatility (0.01 % to 500 %) that reproduces `option_price` within 1e-8, or `None`.
///
/// `underlying` is the future's price for [`Model::Black76`] and the spot price for [`Model::Bsm`]. `None` for a
/// non-positive or non-finite price, an expired option (`years <= 0`) or a price no volatility in range reproduces: a
/// price at or below the intrinsic value, or one above what any volatility up to 500 % gives (typically a stale last
/// price on expiry day).
///
/// # Errors
///
/// [`Error::Value`] for an invalid option type, an `underlying` or `strike` that is not a positive finite number, a
/// `years`, `rate` or dividend yield that is not finite, or a rate or yield so large that its discount factor
/// overflows.
///
/// ```
/// use tradesmart::greeks::{IvOptions, black76, implied_volatility};
///
/// let price = black76(100.0, 100.0, 0.25, 0.065, 0.3, "PE")?.price.unwrap_or_default();
/// let iv = implied_volatility(price, 100.0, 100.0, 0.25, 0.065, "PE", IvOptions::default())?;
/// assert!(iv.is_some_and(|v| (v - 0.3).abs() < 1e-6));
/// # Ok::<(), tradesmart::Error>(())
/// ```
pub fn implied_volatility(
    option_price: f64,
    underlying: f64,
    strike: f64,
    years: f64,
    rate: f64,
    option_type: &str,
    options: IvOptions,
) -> Result<Option<f64>, Error> {
    let is_call = parse_option_type(option_type)?;
    let bsm = options.model == Model::Bsm;
    let q = options.dividend_yield;
    validate(underlying, strike, years, rate, q)?;
    if !(option_price.is_finite() && option_price > 0.0) || years <= 0.0 {
        return Ok(None);
    }
    let t = py_max(years, MIN_YEARS);
    let sigma = solve_iv(option_price, |vol| {
        value(underlying, strike, t, rate, vol, is_call, q, bsm).map(|v| (v.price, v.vega))
    })?;
    Ok(sigma.and_then(finite))
}

/// The implied volatility and Greeks of a traded option price, with the expiry-day rules, in this order:
///
/// - no (or a non-positive or non-finite) `underlying`: status `no_price`, every value `None`;
/// - `years <= 0`: status `expired`, `price` the intrinsic value, the at-expiry Greeks;
/// - no (or a non-positive or non-finite) `option_price`: status `no_price`;
/// - a price at or below the model's discounted intrinsic value plus half a tick, or one no volatility reproduces
///   (also a price above what any volatility up to 500 % gives): status `price_at_or_below_intrinsic`, `iv` `None`
///   and the at-expiry Greeks for the option's moneyness;
/// - otherwise `ok` (`near_expiry` under 30 minutes) with the Greeks at the solved volatility and `price` the traded
///   price.
///
/// `underlying` is the future's price for [`Model::Black76`] and the spot price for [`Model::Bsm`] (the dividend
/// yield applies to [`Model::Bsm`] only).
///
/// # Errors
///
/// [`Error::Value`] for an invalid option type, a `strike` that is not a positive finite number, a `years`, `rate`,
/// dividend yield or tick size that is not finite, or a rate or yield so large that its discount factor overflows.
///
/// ```
/// use tradesmart::greeks::{FromPriceOptions, greeks_from_price};
///
/// let g = greeks_from_price(Some(12.5), Some(24_010.0), 24_000.0, 2.0 / 365.0, 0.065, "PE", FromPriceOptions::default())?;
/// assert_eq!(g.status, "ok");
/// assert_eq!(g.price, Some(12.5));
/// let none = greeks_from_price(Some(12.5), None, 24_000.0, 2.0 / 365.0, 0.065, "PE", FromPriceOptions::default())?;
/// assert_eq!(none.status, "no_price");
/// # Ok::<(), tradesmart::Error>(())
/// ```
pub fn greeks_from_price(
    option_price: Option<f64>,
    underlying: Option<f64>,
    strike: f64,
    years: f64,
    rate: f64,
    option_type: &str,
    options: FromPriceOptions,
) -> Result<Greeks, Error> {
    let is_call = parse_option_type(option_type)?;
    let bsm = options.model == Model::Bsm;
    let q = options.dividend_yield;
    require_positive("strike", strike)?;
    require_finite("years", years)?;
    require_finite("rate", rate)?;
    require_finite("dividend_yield", q)?;
    require_finite("tick_size", options.tick_size)?;
    let no_price = || Greeks {
        price: None,
        iv: None,
        delta: None,
        gamma: None,
        theta: None,
        vega: None,
        rho: None,
        status: STATUS_NO_PRICE.to_owned(),
        years_to_expiry: years,
    };
    let Some(u) = underlying.filter(|u| u.is_finite() && *u > 0.0) else {
        return Ok(no_price());
    };
    if years <= 0.0 {
        return Ok(expired(u, strike, is_call, years));
    }
    let Some(price) = option_price.filter(|p| p.is_finite() && *p > 0.0) else {
        return Ok(no_price());
    };
    let t = py_max(years, MIN_YEARS);
    let disc_k = discount("rate", rate, t)?;
    let disc_u = if bsm {
        discount("dividend_yield", q, t)?
    } else {
        disc_k
    };
    let forward_value = u * disc_u - strike * disc_k;
    let intrinsic = if is_call {
        py_max(forward_value, 0.0)
    } else {
        py_max(-forward_value, 0.0)
    };
    let mut iv = None;
    if price > intrinsic + py_max(options.tick_size, 0.0) / 2.0 {
        let iv_options = IvOptions::default().model(options.model).dividend_yield(q);
        iv = implied_volatility(price, u, strike, years, rate, option_type, iv_options)?;
    }
    let Some(iv) = iv else {
        return Ok(at_expiry(
            u,
            strike,
            is_call,
            years,
            price,
            STATUS_INTRINSIC,
        ));
    };
    let result = model_greeks(u, strike, years, rate, iv, is_call, q, bsm)?;
    Ok(Greeks {
        price: Some(price),
        ..result
    })
}

// ---- checks ----

/// Whether `option_type` is a call: `CE`/`CALL` or `PE`/`PUT` after trimming, any letter case. The message never
/// repeats the text.
fn parse_option_type(option_type: &str) -> Result<bool, Error> {
    match py_strip(option_type).to_uppercase().as_str() {
        "CE" | "CALL" => Ok(true),
        "PE" | "PUT" => Ok(false),
        _ => Err(Error::value(
            "option_type must be 'CE'/'CALL' or 'PE'/'PUT'",
        )),
    }
}

/// Refuses a value that is not a positive finite number; the message names it but never holds it (a price).
fn require_positive(name: &str, value: f64) -> Result<(), Error> {
    if value.is_finite() && value > 0.0 {
        Ok(())
    } else {
        Err(Error::value(format!(
            "{name} must be a positive finite number"
        )))
    }
}

/// Refuses a value that is not finite (the message holds it: `nan`, `inf` or `-inf`).
fn require_finite(name: &str, value: f64) -> Result<(), Error> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(Error::value(format!(
            "{name} must be a finite number, got {}",
            py_float(value)
        )))
    }
}

fn validate(underlying: f64, strike: f64, years: f64, rate: f64, q: f64) -> Result<(), Error> {
    require_positive("underlying price", underlying)?;
    require_positive("strike", strike)?;
    require_finite("years", years)?;
    require_finite("rate", rate)?;
    require_finite("dividend_yield", q)
}

/// `exp(-value * years)`; a factor too large for an `f64` (an absurd but finite rate or yield) is an
/// [`Error::Value`]. One that underflows to 0 is kept.
fn discount(name: &str, value: f64, years: f64) -> Result<f64, Error> {
    let factor = (-value * years).exp();
    if factor.is_infinite() {
        return Err(Error::value(format!(
            "{name} is out of range: exp(-{name} * years) overflows a float ({name}={}, years={})",
            py_float(value),
            py_float(years)
        )));
    }
    Ok(factor)
}

/// Python's `repr` of a float: the shortest round-trip digits, an exponent below 1e-4 and from 1e16 on, written with
/// a sign and at least two digits (`1e+300`, `1.5e-07`), and `nan`, `inf`, `-inf`.
pub(super) fn py_float(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.to_owned();
    }
    // Rust's `Debug` switches to an exponent at the same magnitudes as Python's `repr`; only the exponent's form
    // differs (`1e300`, `1.5e-7`).
    let text = format!("{value:?}");
    match text.split_once('e') {
        Some((mantissa, exponent)) => {
            let (sign, digits) = match exponent.strip_prefix('-') {
                Some(digits) => ('-', digits),
                None => ('+', exponent),
            };
            format!("{mantissa}e{sign}{digits:0>2}")
        }
        None => text,
    }
}

// ---- helpers ----

/// `Some(value)`, or `None` when it is NaN or infinite.
fn finite(value: f64) -> Option<f64> {
    value.is_finite().then_some(value)
}

/// Python's `max(a, b)`: `a` unless `b > a` (so a NaN `a` is kept).
fn py_max(a: f64, b: f64) -> f64 {
    if b > a { b } else { a }
}

/// Python's `max(-40, min(40, d))`: a NaN `d` gives 40.
fn clamp(d: f64) -> f64 {
    let m = if d < D_CLAMP { d } else { D_CLAMP };
    py_max(-D_CLAMP, m)
}

fn live_status(years: f64) -> &'static str {
    if years < NEAR_EXPIRY_YEARS {
        STATUS_NEAR_EXPIRY
    } else {
        STATUS_OK
    }
}

/// The at-expiry values: delta 1/0 (call) or 0/-1 (put) by moneyness, 0.5/-0.5 at the money; gamma, theta, vega and
/// rho 0.
fn at_expiry(
    underlying: f64,
    strike: f64,
    is_call: bool,
    years: f64,
    price: f64,
    status: &str,
) -> Greeks {
    let delta = if underlying > strike {
        if is_call { 1.0 } else { 0.0 }
    } else if underlying < strike {
        if is_call { 0.0 } else { -1.0 }
    } else if is_call {
        0.5
    } else {
        -0.5
    };
    Greeks {
        price: finite(price),
        iv: None,
        delta: Some(delta),
        gamma: Some(0.0),
        theta: Some(0.0),
        vega: Some(0.0),
        rho: Some(0.0),
        status: status.to_owned(),
        years_to_expiry: years,
    }
}

fn expired(underlying: f64, strike: f64, is_call: bool, years: f64) -> Greeks {
    let intrinsic = if is_call {
        py_max(underlying - strike, 0.0)
    } else {
        py_max(strike - underlying, 0.0)
    };
    at_expiry(
        underlying,
        strike,
        is_call,
        years,
        intrinsic,
        STATUS_EXPIRED,
    )
}

// ---- core maths ----

/// The price, delta, gamma, annual theta, raw vega and raw rho at one volatility.
struct Valuation {
    price: f64,
    delta: f64,
    gamma: f64,
    theta: f64,
    vega: f64,
    rho: f64,
}

/// Prices the option for `t > 0` (already floored). Black-76 is BSM with a carry of zero: the underlying is
/// discounted at `rate` and rho holds the future fixed. Should `σ√t` or `U·σ√t` underflow to 0, `d1` takes its limit
/// (±40, or 0) and gamma becomes NaN (reported as `None`): never a division by zero.
#[allow(clippy::too_many_arguments)] // Python's `_value`, argument for argument
fn value(
    underlying: f64,
    strike: f64,
    t: f64,
    rate: f64,
    vol: f64,
    is_call: bool,
    q: f64,
    bsm: bool,
) -> Result<Valuation, Error> {
    let sqrt_t = t.sqrt();
    let sig_t = vol * sqrt_t;
    let disc_k = discount("rate", rate, t)?;
    let (yield_, disc_u) = if bsm {
        (q, discount("dividend_yield", q, t)?)
    } else {
        (rate, disc_k)
    };
    let drift = (underlying / strike).ln() + (rate - yield_ + 0.5 * vol * vol) * t;
    // d1 as σ√t → 0; NaN counts as non-zero, as Python's truth test.
    let limit = if drift == 0.0 {
        0.0
    } else {
        D_CLAMP.copysign(drift)
    };
    let d1 = if sig_t > 0.0 {
        clamp(drift / sig_t)
    } else {
        limit
    };
    let d2 = clamp(d1 - sig_t);
    let pdf_d1 = pdf(d1);
    let u_disc = underlying * disc_u;
    let k_disc = strike * disc_k;
    let decay = -u_disc * pdf_d1 * vol / (2.0 * sqrt_t);
    let (mut price, delta, theta, mut rho) = if is_call {
        let (nd1, nd2) = (cdf(d1), cdf(d2));
        (
            u_disc * nd1 - k_disc * nd2,
            disc_u * nd1,
            decay - rate * k_disc * nd2 + yield_ * u_disc * nd1,
            k_disc * t * nd2,
        )
    } else {
        let (nmd1, nmd2) = (cdf(-d1), cdf(-d2));
        (
            k_disc * nmd2 - u_disc * nmd1,
            -disc_u * nmd1,
            decay + rate * k_disc * nmd2 - yield_ * u_disc * nmd1,
            -k_disc * t * nmd2,
        )
    };
    if !bsm {
        rho = -t * price;
    }
    price = py_max(price, 0.0);
    let gamma_denominator = underlying * sig_t;
    let gamma = if gamma_denominator > 0.0 {
        disc_u * pdf_d1 / gamma_denominator
    } else {
        f64::NAN
    };
    let vega = u_disc * pdf_d1 * sqrt_t;
    Ok(Valuation {
        price,
        delta,
        gamma,
        theta,
        vega,
        rho,
    })
}

#[allow(clippy::too_many_arguments)] // Python's `_model_greeks`, argument for argument
fn model_greeks(
    underlying: f64,
    strike: f64,
    years: f64,
    rate: f64,
    vol: f64,
    is_call: bool,
    q: f64,
    bsm: bool,
) -> Result<Greeks, Error> {
    if years <= 0.0 {
        return Ok(expired(underlying, strike, is_call, years));
    }
    let t = py_max(years, MIN_YEARS);
    let v = value(underlying, strike, t, rate, vol, is_call, q, bsm)?;
    Ok(Greeks {
        price: finite(v.price),
        iv: finite(vol),
        delta: finite(v.delta),
        gamma: finite(v.gamma),
        theta: finite(v.theta / DAYS_PER_YEAR),
        vega: finite(v.vega * 0.01),
        rho: finite(v.rho * 0.01),
        status: live_status(years).to_owned(),
        years_to_expiry: years,
    })
}

/// The bracketed Newton/bisection solver on [`IV_LOW`, `IV_HIGH`] (the price rises with the volatility): `None` when
/// no volatility in range reproduces `target` within [`IV_PRICE_TOL`]. `price_vega` gives the price and raw vega at a
/// volatility; its error (an overflowing discount factor) is returned as is.
fn solve_iv(
    target: f64,
    mut price_vega: impl FnMut(f64) -> Result<(f64, f64), Error>,
) -> Result<Option<f64>, Error> {
    let (mut lo, mut hi) = (IV_LOW, IV_HIGH);
    let f_lo = price_vega(lo)?.0 - target;
    if f_lo > IV_PRICE_TOL {
        return Ok(None); // below the cheapest price any volatility in range gives
    }
    if f_lo.abs() <= IV_PRICE_TOL {
        return Ok(Some(lo));
    }
    let f_hi = price_vega(hi)?.0 - target;
    if f_hi < -IV_PRICE_TOL {
        return Ok(None); // above the dearest price any volatility in range gives
    }
    if f_hi.abs() <= IV_PRICE_TOL {
        return Ok(Some(hi));
    }
    let mut sigma = IV_START;
    for _ in 0..IV_MAX_ITER {
        let (price, vega) = price_vega(sigma)?;
        let diff = price - target;
        if diff > 0.0 {
            hi = sigma;
        } else {
            lo = sigma;
        }
        let newton = if vega > 0.0 {
            sigma - diff / vega
        } else {
            f64::NAN
        };
        let converged = diff.abs() <= IV_PRICE_TOL;
        let inside = lo < newton && newton < hi;
        if converged && !inside {
            return Ok(Some(sigma));
        }
        if inside {
            if converged {
                // One polishing Newton step, kept only if it still re-prices within tolerance.
                let polished = price_vega(newton)?.0 - target;
                return Ok(Some(if polished.abs() <= IV_PRICE_TOL {
                    newton
                } else {
                    sigma
                }));
            }
            sigma = newton;
        } else {
            sigma = 0.5 * (lo + hi);
        }
        if hi - lo <= 1e-15 * hi {
            break;
        }
    }
    let last = price_vega(sigma)?.0 - target;
    Ok((last.abs() <= IV_PRICE_TOL).then_some(sigma))
}
