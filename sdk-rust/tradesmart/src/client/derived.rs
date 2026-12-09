//! The derived reads (contract §10.7, §11.3, §11.4): estimates the SDK computes from the client's own `quote`,
//! `option_chain` and `historical_data` calls (each through the call engine: its checks, rate limits and read retries)
//! and the script master, with [`greeks`](crate::greeks) and [`analytics`](crate::analytics). Reads only.
//!
//! The Greeks take and return `f64` (contract §10.8), so this file converts on purpose: a price becomes a float through
//! its decimal text (`str::parse`), never through arithmetic, and a float that is not finite is no price. The clock is
//! the client's (the script master's), read once per call.

use chrono::{DateTime, FixedOffset, NaiveTime, TimeZone, Utc};
use rust_decimal::Decimal;

use super::reads::exchange_code;
use super::{AsyncTradeSmart, HistoricalDataOptions, OptionGreeksOptions};
use crate::analytics::{BuildupReading, ChainRow, OptionChainSnapshot, classify_buildup};
use crate::core::decimal::plain_decimal;
use crate::error::Error;
use crate::greeks::carry::{contract_expiry, option_forward, years_between};
use crate::greeks::contracts::{OptionContract, UnderlyingFuture, find_option, select_future};
use crate::greeks::{
    DEFAULT_DIVIDEND_YIELD, DEFAULT_RATE, FromPriceOptions, Model, OptionGreeks, greeks_from_price,
};
use crate::models::{Exchange, OptionContract as ChainContract, Quote};
use crate::price::{Price, PriceNumber};
use crate::stream::chain_window::normal;
use crate::time_input::IST;

/// The basis of a REST buildup reading: the price since the previous close, the open interest since today's open.
const SINCE_OPEN: &str = "since_open";

impl AsyncTradeSmart {
    /// The implied volatility and Greeks of an option (estimates; see [`greeks`](crate::greeks)): Black-76 on the
    /// underlying future (selected from the script master and quoted, or [`OptionGreeksOptions::underlying_price`] as
    /// the future's price), or Black-Scholes-Merton with the dividend yield when
    /// [`OptionGreeksOptions::spot_price`] is given.
    ///
    /// The future is the one of the option's own expiry, else the nearest later, else the nearest earlier. One of
    /// another expiry is brought to the option's expiry (not on MCX, whose options are written on the future) as
    /// `F * exp(-(rate - dividend_yield) * (Tf - To))`: pass the index's dividend yield, or for a currency option the
    /// foreign interest rate, as the dividend yield (default 0). Prices not given are fetched with
    /// [`quote`](Self::quote): at most two `GetQuotes`, the future's first. A quote without a last price, or a forward
    /// too large for a float, gives the status `no_price`, not an error.
    ///
    /// After the expiry instant (the exchange's close in IST, or [`OptionGreeksOptions::expiry_time`]) the option is
    /// not quoted: the status is `expired` (the intrinsic value on the underlying), and if the future's quote is then
    /// refused for that contract (exactly `Error::Api`, `Error::NotFound` or `Error::ResponseParse`) the status is
    /// `no_price`. The script master is downloaded or reused as by [`instruments`](Self::instruments) and parsed once
    /// per file version.
    ///
    /// ```no_run
    /// use tradesmart::{AsyncTradeSmart, ClientConfig, Exchange, OptionGreeksOptions};
    ///
    /// # async fn run() -> Result<(), tradesmart::Error> {
    /// let client = AsyncTradeSmart::from_env(ClientConfig::default())?;
    /// let g = client
    ///     .option_greeks(Exchange::Nfo, "NIFTY29DEC26C24000", OptionGreeksOptions::default().dividend_yield(0.012))
    ///     .await?;
    /// println!("{}: iv {:?} delta {:?} on {:?}", g.status, g.iv, g.delta, g.underlying_tradingsymbol);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Before anything is read or sent: [`Error::Value`] for a rate or dividend yield that is not finite, a price
    /// whose text is outside the decimal grammar (naming `option_price`, `underlying_price` or `spot_price`), a
    /// malformed expiry time; then `Error::RequestValidation` on `exch` for an exchange that is not a member; then
    /// [`Error::Value`] for both a spot and an underlying price. After the script master is read: [`Error::Value`] for
    /// an option not in it or a malformed row, no usable future, or an exchange without a known close and no expiry
    /// time. After the quotes:
    /// [`Error::Value`] for a rate or yield so large that a discount or carry factor overflows. The download and the
    /// quotes fail as those calls fail.
    pub async fn option_greeks(
        &self,
        exchange: Exchange,
        tradingsymbol: &str,
        options: OptionGreeksOptions,
    ) -> Result<OptionGreeks, Error> {
        let inputs = check_greeks_inputs(&options)?;
        let code = exchange_code(&exchange)?.to_owned();
        if inputs.spot.is_some() && inputs.underlying.is_some() {
            return Err(Error::value(
                "pass spot_price (Black-Scholes-Merton) or underlying_price (Black-76), not both",
            ));
        }
        let plan = {
            let index = self.script_index(&exchange).await?;
            let option = find_option(&index, tradingsymbol)?;
            let (model, future) = match (inputs.spot, inputs.underlying) {
                (Some(_), _) => (Model::Bsm, None),
                (None, Some(_)) => (Model::Black76, None),
                (None, None) => (Model::Black76, Some(select_future(&index, &option)?)),
            };
            GreeksPlan {
                option,
                future,
                model,
            }
        };
        let now = self.scripts().now();
        let expiry = contract_expiry(&code, plan.option.expiry, inputs.expiry_time)?;
        let expired = expiry.to_utc() <= now;
        let mut underlying = match plan.model {
            Model::Bsm => inputs.spot.flatten(),
            Model::Black76 => inputs.underlying.flatten(),
        };
        if let Some(future) = &plan.future {
            underlying = match self.quote(exchange.clone(), &future.token).await {
                Ok(quote) => last_price(&quote),
                Err(e) if expired && is_contract_quote_failure(&e) => None,
                Err(e) => return Err(e),
            };
        }
        let option_price = match inputs.option {
            Some(given) => given,
            None if expired => None,
            None => last_price(&self.quote(exchange, &plan.option.token).await?),
        };
        greeks_result(
            &code,
            &plan,
            &inputs,
            Prices {
                option: option_price,
                underlying,
            },
            expiry,
            now,
        )
    }

    /// [`option_chain`](Self::option_chain) plus one [`quote`](Self::quote) per contract, one after another: the
    /// chain's last prices, open interest, volumes and closes at one moment, with
    /// [`pcr`](OptionChainSnapshot::pcr) and [`max_pain`](OptionChainSnapshot::max_pain) on the result.
    ///
    /// A contract whose quote is refused for that contract alone (exactly `Error::Api`, not one of its subtypes;
    /// `Error::NotFound`; `Error::ResponseParse`), or that has no token, no strike or an option type other than CE
    /// or PE (trimmed, any case), is listed in `missing` by its trading symbol, else its token, else
    /// `"<strike> <type>"` (`?` for an unknown part). Rows are sorted by strike, then CE before PE; the live-chain
    /// fields (`bid`, `ask`, `previous_open_interest`, `updated_at`) are `None`. The result's `exchange` is the code
    /// and `fetched_at` is in IST.
    ///
    /// It sends one `GetOptionChain` and one `GetQuotes` per contract (`4 * count` contracts, 101 requests at
    /// `count` 25), with no throttle beyond the client's rate limits. To watch a chain, use the stream's live option
    /// chain, which sends no REST request. Dropping the future stops the quotes: nothing is sent after the one in
    /// flight.
    ///
    /// # Errors
    ///
    /// As [`option_chain`](Self::option_chain) (`count` 1 to 50, else `Error::RequestValidation` on `cnt` and
    /// nothing sent); every quote error other than the contract-specific ones above (authentication, rate limit,
    /// server, transport) is returned, and no quote is sent after it.
    pub async fn option_chain_snapshot(
        &self,
        exchange: Exchange,
        tradingsymbol: &str,
        strike_price: impl Into<Price>,
        count: u32,
    ) -> Result<OptionChainSnapshot, Error> {
        let contracts = self
            .option_chain(exchange.clone(), tradingsymbol, strike_price, count)
            .await?;
        let code = exchange_code(&exchange)?.to_owned();
        let mut quoted = Vec::with_capacity(contracts.len());
        for contract in contracts {
            let quote = match contract.token.as_deref().filter(|t| !t.is_empty()) {
                None => None,
                Some(token) => match self.quote(exchange.clone(), token).await {
                    Ok(quote) => Some(quote),
                    Err(e) if is_contract_quote_failure(&e) => None,
                    Err(e) => return Err(e),
                },
            };
            quoted.push((contract, quote));
        }
        let fetched_at = self.scripts().now().with_timezone(&IST);
        Ok(chain_snapshot(code, tradingsymbol, quoted, fetched_at))
    }

    /// The open-interest buildup of an instrument since today's open: the price change since the previous close
    /// (`lp - c` of one [`quote`](Self::quote)) and the open-interest change since 00:00 IST (the sum of `intoi` over
    /// one [`historical_data`](Self::historical_data) call at interval 1 from 00:00 IST today to now), basis
    /// `since_open`.
    ///
    /// REST has no previous-day open interest; the stream's snapshot gives the full-day view
    /// ([`buildup_from_snapshot`](crate::analytics::buildup_from_snapshot), basis
    /// `previous_close_and_previous_oi`). A change with a missing side (no last price or close; no candle with `intoi`),
    /// or one too large for a `Decimal`, is `None`, and the state is then `Neutral`.
    ///
    /// # Errors
    ///
    /// The exchange and token are checked as by [`quote`](Self::quote); the two reads fail as those calls fail (no
    /// candle request after a failed quote).
    pub async fn buildup(&self, exchange: Exchange, token: &str) -> Result<BuildupReading, Error> {
        let quote = self.quote(exchange.clone(), token).await?;
        let now = self.scripts().now().with_timezone(&IST);
        let midnight = IST
            .from_local_datetime(&now.date_naive().and_time(NaiveTime::MIN))
            .single()
            .unwrap_or(now);
        let candles = self
            .historical_data(
                exchange,
                token,
                HistoricalDataOptions::default()
                    .from(midnight)
                    .to(now)
                    .interval(1),
            )
            .await?;
        let price_change = match (quote.last_price, quote.close) {
            (Some(last), Some(close)) => last.checked_sub(close),
            _ => None,
        };
        let oi_change = candles
            .iter()
            .filter_map(|candle| candle.intoi)
            .fold(None, |sum: Option<Option<Decimal>>, oi| {
                Some(match sum {
                    None => Some(oi),
                    Some(total) => total.and_then(|t| t.checked_add(oi)),
                })
            })
            .flatten();
        Ok(BuildupReading {
            state: classify_buildup(price_change, oi_change),
            price_change,
            oi_change,
            basis: SINCE_OPEN.to_owned(),
        })
    }
}

/// A price option after the checks: `None` when not given; `Some(None)` when given but counting as no price (a NaN or
/// infinite float, decimal text beyond `f64`).
type Given = Option<Option<f64>>;

/// [`OptionGreeksOptions`] after the checks of contract §10.7 step 0.
struct GreeksInputs {
    rate: f64,
    dividend_yield: f64,
    option: Given,
    underlying: Given,
    spot: Given,
    expiry_time: Option<NaiveTime>,
}

/// What `option_greeks` fetches: the future is quoted unless a price was given for it.
struct GreeksPlan {
    option: OptionContract,
    future: Option<UnderlyingFuture>,
    model: Model,
}

/// The option's and the underlying's price (the spot for BSM, the future's for Black-76), fetched or given.
struct Prices {
    option: Option<f64>,
    underlying: Option<f64>,
}

/// Checks `options` in the contract's order: the rate and the dividend yield, then the prices, then the expiry time.
fn check_greeks_inputs(options: &OptionGreeksOptions) -> Result<GreeksInputs, Error> {
    let rate = options.rate.unwrap_or(DEFAULT_RATE);
    let dividend_yield = options.dividend_yield.unwrap_or(DEFAULT_DIVIDEND_YIELD);
    for (name, value) in [("rate", rate), ("dividend_yield", dividend_yield)] {
        if !value.is_finite() {
            return Err(Error::value(format!(
                "{name} must be a finite number, got {}",
                py_float_text(value)
            )));
        }
    }
    let option = given_price(options.option_price.as_ref(), "option_price")?;
    let underlying = given_price(options.underlying_price.as_ref(), "underlying_price")?;
    let spot = given_price(options.spot_price.as_ref(), "spot_price")?;
    let expiry_time = options
        .expiry_time
        .as_deref()
        .map(parse_expiry_time)
        .transpose()?;
    Ok(GreeksInputs {
        rate,
        dividend_yield,
        option,
        underlying,
        spot,
        expiry_time,
    })
}

/// Python's text of a float that is not finite (`nan`, `inf`, `-inf`), the only values the rate check shows.
fn py_float_text(value: f64) -> &'static str {
    if value.is_nan() {
        "nan"
    } else if value.is_sign_positive() {
        "inf"
    } else {
        "-inf"
    }
}

/// A given price as a float. Text outside the decimal grammar is refused, naming the parameter but never the text.
fn given_price(price: Option<&Price>, name: &str) -> Result<Given, Error> {
    let Some(price) = price else {
        return Ok(None);
    };
    match price.number_text() {
        PriceNumber::Text(text) => Ok(Some(text_float(&text))),
        PriceNumber::NotFinite => Ok(Some(None)),
        PriceNumber::NotDecimal => Err(Error::value(format!(
            "{name} must be a finite number, got text that is not a decimal number"
        ))),
    }
}

/// The float of decimal text in the grammar; `None` when it is beyond `f64`'s range (`str::parse` gives an infinity
/// then) or not a number at all.
fn text_float(text: &str) -> Option<f64> {
    text.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// The float of a decimal, through its plain text.
fn decimal_float(value: &Decimal) -> Option<f64> {
    text_float(&plain_decimal(value))
}

/// A quote's last price as a float; `None` without one.
fn last_price(quote: &Quote) -> Option<f64> {
    quote.last_price.as_ref().and_then(decimal_float)
}

/// Reads `HH:MM` or `HH:MM:SS` (two ASCII digits each, a 24-hour time) as a time of day.
fn parse_expiry_time(text: &str) -> Result<NaiveTime, Error> {
    let bytes = text.as_bytes();
    let two = |at: usize| -> Option<u32> {
        match (bytes.get(at), bytes.get(at + 1)) {
            (Some(a @ b'0'..=b'9'), Some(b @ b'0'..=b'9')) => {
                Some(u32::from(a - b'0') * 10 + u32::from(b - b'0'))
            }
            _ => None,
        }
    };
    let parsed = match bytes.len() {
        5 if bytes.get(2) == Some(&b':') => two(0)
            .zip(two(3))
            .and_then(|(h, m)| NaiveTime::from_hms_opt(h, m, 0)),
        8 if bytes.get(2) == Some(&b':') && bytes.get(5) == Some(&b':') => {
            match (two(0), two(3), two(6)) {
                // A leap second (`:60`) is not a time of day here.
                (Some(h), Some(m), Some(s)) if s < 60 => NaiveTime::from_hms_opt(h, m, s),
                _ => None,
            }
        }
        _ => None,
    };
    parsed
        .ok_or_else(|| Error::value("expiry_time must be HH:MM or HH:MM:SS (a time of day in IST)"))
}

/// Whether a quote failure concerns one contract only (contract §11.4): exactly `Error::Api` (a `Not_Ok` for that
/// contract, not one of its subtypes), `Error::NotFound` or `Error::ResponseParse`. Every other error (authentication,
/// rate limit, server, configuration, validation, transport) is not specific to one contract.
fn is_contract_quote_failure(error: &Error) -> bool {
    matches!(
        error,
        Error::Api(_) | Error::NotFound(_) | Error::ResponseParse(_)
    )
}

/// Applies contract §10.3 and §10.5 to the fetched or given prices: the underlying is the spot for BSM and the future's
/// price for Black-76, carried to the option's expiry when the future is of another expiry (not on MCX). A carried
/// forward that is not finite is no price.
fn greeks_result(
    code: &str,
    plan: &GreeksPlan,
    inputs: &GreeksInputs,
    prices: Prices,
    expiry: DateTime<FixedOffset>,
    now: DateTime<Utc>,
) -> Result<OptionGreeks, Error> {
    let option = &plan.option;
    let years = years_between(now, expiry.to_utc());
    let forward = match plan.model {
        Model::Bsm => None,
        Model::Black76 => match (prices.underlying, &plan.future) {
            (Some(price), Some(future)) => option_forward(
                code,
                option.expiry,
                future.expiry,
                price,
                inputs.rate,
                inputs.dividend_yield,
                now,
                inputs.expiry_time,
            )
            .map(|carried| Some(carried).filter(|v| v.is_finite()))?,
            (price, _) => price,
        },
    };
    let model_underlying = match plan.model {
        Model::Bsm => prices.underlying,
        Model::Black76 => forward,
    };
    let tick = option.tick_size.as_ref().and_then(decimal_float);
    // A strike beyond `f64` cannot come from a `Decimal`; were it absent, the Greeks would refuse it as not positive.
    let strike = decimal_float(&option.strike).unwrap_or_default();
    let g = greeks_from_price(
        prices.option,
        model_underlying,
        strike,
        years,
        inputs.rate,
        option.option_type.as_str(),
        FromPriceOptions::default()
            .model(plan.model)
            .dividend_yield(inputs.dividend_yield)
            .tick_size(tick.unwrap_or_default()),
    )?;
    Ok(OptionGreeks {
        price: g.price,
        iv: g.iv,
        delta: g.delta,
        gamma: g.gamma,
        theta: g.theta,
        vega: g.vega,
        rho: g.rho,
        status: g.status,
        years_to_expiry: g.years_to_expiry,
        option_tradingsymbol: option.tradingsymbol.clone(),
        option_price: prices.option,
        underlying_tradingsymbol: plan.future.as_ref().map(|f| f.tradingsymbol.clone()),
        underlying_price: prices.underlying,
        forward,
        same_expiry_future: plan.future.as_ref().map(|f| f.same_expiry),
        model: plan.model.as_str().to_owned(),
        rate: inputs.rate,
        dividend_yield: inputs.dividend_yield,
        expiry,
        calculated_at: now.with_timezone(&IST),
    })
}

/// The snapshot of contract §11.4 steps 2 and 4 from the contracts and their quotes (`None`: none).
fn chain_snapshot(
    exchange: String,
    tradingsymbol: &str,
    quoted: Vec<(ChainContract, Option<Quote>)>,
    fetched_at: DateTime<FixedOffset>,
) -> OptionChainSnapshot {
    let mut rows = Vec::new();
    let mut missing = Vec::new();
    for (contract, quote) in quoted {
        let kind = contract
            .option_type
            .as_deref()
            .map(normal)
            .unwrap_or_default();
        let usable = kind == "CE" || kind == "PE";
        match (quote, contract.strike_price) {
            (Some(quote), Some(strike)) if usable => rows.push(ChainRow {
                strike,
                option_type: kind,
                tradingsymbol: text_or_empty(contract.tradingsymbol.as_deref()),
                token: text_or_empty(contract.token.as_deref()),
                last_price: quote.last_price,
                open_interest: quote.open_interest,
                volume: quote.volume,
                close: quote.close,
                bid: None,
                ask: None,
                previous_open_interest: None,
                updated_at: None,
            }),
            _ => missing.push(missing_name(&contract, &kind)),
        }
    }
    rows.sort_by(|a, b| {
        a.strike
            .cmp(&b.strike)
            .then_with(|| a.option_type.cmp(&b.option_type))
    });
    OptionChainSnapshot {
        exchange,
        tradingsymbol: tradingsymbol.to_owned(),
        fetched_at,
        rows,
        missing,
    }
}

/// A missing contract's name: its trading symbol, else its token, else `"<strike> <type>"` (`?` for an unknown part).
fn missing_name(contract: &ChainContract, kind: &str) -> String {
    let named = |text: Option<&str>| text.filter(|t| !t.is_empty()).map(str::to_owned);
    named(contract.tradingsymbol.as_deref())
        .or_else(|| named(contract.token.as_deref()))
        .unwrap_or_else(|| {
            let strike = contract
                .strike_price
                .as_ref()
                .map_or_else(|| "?".to_owned(), plain_decimal);
            let kind = if kind.is_empty() { "?" } else { kind };
            format!("{strike} {kind}")
        })
}

/// The text, or `""` when absent.
fn text_or_empty(text: Option<&str>) -> String {
    text.unwrap_or_default().to_owned()
}
