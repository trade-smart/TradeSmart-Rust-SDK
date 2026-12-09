//! Option contract and underlying-future selection from script-master rows (contract §10.4; vectors
//! `contract_selection.json`): pure functions over the parsed rows, no I/O and no state. A refusal is an
//! [`Error::Value`]; its message never carries a trading symbol, a token or a cell value, only the underlying
//! `Symbol`s a future was looked up by.
//!
//! The helpers behind `option_greeks`; they are not part of the public API.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

use crate::core::decimal::parse_decimal_text;
use crate::core::fields::py_strip;
use crate::error::Error;
use crate::instruments::InstrumentRow;
use crate::instruments::rows::RowIndex;
use crate::stream::chain_window::{STRIKE_COLUMNS, normal, parse_script_expiry};

/// An option's side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OptionSide {
    /// A call.
    Ce,
    /// A put.
    Pe,
}

impl OptionSide {
    /// `CE` or `PE`, the option type the Greeks take.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Ce => "CE",
            Self::Pe => "PE",
        }
    }
}

/// An option read from a script-master row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OptionContract {
    /// The row's `Exchange`, trimmed and upper-cased.
    pub(crate) exchange: String,
    /// The row's `TradingSymbol`, trimmed.
    pub(crate) tradingsymbol: String,
    /// The row's `Token`, trimmed (empty when absent).
    pub(crate) token: String,
    /// The underlying `Symbol`, trimmed (letter case kept).
    pub(crate) symbol: String,
    /// The expiry date.
    pub(crate) expiry: NaiveDate,
    /// CE or PE.
    pub(crate) option_type: OptionSide,
    /// The strike; keeps the scale of its text (`24000.00`).
    pub(crate) strike: Decimal,
    /// The tick size; `None` when blank, absent or not a decimal.
    pub(crate) tick_size: Option<Decimal>,
    /// The lot size; `None` when blank or absent; a fraction is truncated toward zero, a negative value kept (as Go
    /// keeps it). `option_greeks` does not use it; the shared selection vectors pin it.
    pub(crate) lot_size: Option<i64>,
}

/// The future an option's Black-76 price is taken from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnderlyingFuture {
    /// The future row's `TradingSymbol`, trimmed.
    pub(crate) tradingsymbol: String,
    /// The future row's `Token`, trimmed.
    pub(crate) token: String,
    /// The future's expiry date.
    pub(crate) expiry: NaiveDate,
    /// Whether the future expires on the option's expiry date.
    pub(crate) same_expiry: bool,
}

/// The refusal of a matching but malformed option row.
fn malformed(why: &str) -> Error {
    Error::value(format!("malformed instrument row for the option: {why}"))
}

/// The option row of `tradingsymbol`: the first row whose `TradingSymbol` equals it (both trimmed, any case) and whose
/// `Instrument` starts with `OPT` (any case). The strike is `StrikePrice` when the row has that column (NFO, MCX), else
/// `Strike` (BFO).
///
/// # Errors
///
/// [`Error::Value`] for a blank `tradingsymbol`, no matching row, or a matching row with a blank `Symbol`, an
/// `OptionType` other than CE or PE, a missing or unparsable `Expiry` or strike, or a `LotSize` that is not a
/// number (or whose whole part is beyond `i64`); a later valid row does not rescue a malformed first one.
pub(crate) fn find_option(rows: &RowIndex, tradingsymbol: &str) -> Result<OptionContract, Error> {
    if normal(tradingsymbol).is_empty() {
        return Err(Error::value("tradingsymbol is required"));
    }
    match rows.option_rows(tradingsymbol).first() {
        Some(row) => read_option(row),
        None => Err(Error::value(
            "option contract not found in the script master",
        )),
    }
}

/// Reads a matching option row.
fn read_option(row: &InstrumentRow) -> Result<OptionContract, Error> {
    let symbol = py_strip(row.get("Symbol").unwrap_or(""));
    if symbol.is_empty() {
        return Err(malformed("missing Symbol"));
    }
    let option_type = match row.get("OptionType") {
        None => return Err(malformed("missing OptionType")),
        Some(text) => match normal(text).as_str() {
            "CE" => OptionSide::Ce,
            "PE" => OptionSide::Pe,
            _ => return Err(malformed("OptionType is not CE or PE")),
        },
    };
    let expiry = match row.get("Expiry") {
        None => return Err(malformed("missing Expiry")),
        Some(text) => parse_script_expiry(text).ok_or_else(|| malformed("unparseable Expiry"))?,
    };
    let Some((column, text)) = STRIKE_COLUMNS
        .iter()
        .find_map(|column| row.get(column).map(|text| (*column, text)))
    else {
        return Err(malformed("missing StrikePrice (or Strike)"));
    };
    let strike = parse_decimal_text(py_strip(text))
        .ok_or_else(|| malformed(&format!("invalid {column}")))?;
    Ok(OptionContract {
        exchange: normal(row.get("Exchange").unwrap_or("")),
        tradingsymbol: py_strip(row.get("TradingSymbol").unwrap_or("")).to_owned(),
        token: py_strip(row.get("Token").unwrap_or("")).to_owned(),
        symbol: symbol.to_owned(),
        expiry,
        option_type,
        strike,
        tick_size: parse_decimal_text(py_strip(row.get("TickSize").unwrap_or(""))),
        lot_size: lot_size(row.get("LotSize").unwrap_or(""))?,
    })
}

/// A `LotSize`: blank is `None`; a fraction truncates toward zero; a negative value is kept (as Go keeps it); text
/// that is not a number, or a value beyond `i64`, is refused.
fn lot_size(text: &str) -> Result<Option<i64>, Error> {
    let text = py_strip(text);
    if text.is_empty() {
        return Ok(None);
    }
    parse_decimal_text(text)
        .and_then(|value| value.trunc().to_i64())
        .map(Some)
        .ok_or_else(|| malformed("invalid LotSize"))
}

/// The `Symbol`s to look the underlying future up by, in order: the option's own (trimmed, upper-cased), then, when it
/// ends in `OPT` after a non-empty stem, the stem plus `FUT` (BFO files its SENSEX options under `BSXOPT` and their
/// futures under `BSXFUT`).
pub(crate) fn future_symbols(symbol: &str) -> Vec<String> {
    let own = normal(symbol);
    match own.strip_suffix("OPT") {
        Some(stem) if !stem.is_empty() => {
            let fallback = format!("{stem}FUT");
            vec![own, fallback]
        }
        _ => vec![own],
    }
}

/// The usable future rows of `symbol` on `exchange` (both trimmed and upper-cased), in file order, with their
/// expiry: a usable row has a non-blank `TradingSymbol` and a parsable `Expiry`.
fn usable_futures<'a>(
    rows: &'a RowIndex,
    symbol: &str,
    exchange: &str,
) -> Vec<(NaiveDate, &'a InstrumentRow)> {
    rows.future_rows(symbol, exchange)
        .into_iter()
        .filter(|row| !py_strip(row.get("TradingSymbol").unwrap_or("")).is_empty())
        .filter_map(|row| Some((parse_script_expiry(row.get("Expiry")?)?, row)))
        .collect()
}

/// The underlying future of `option`: the one expiring on the option's expiry date, else the nearest later, else the
/// nearest earlier; equal expiries go to the first row in file order. Only when no row of the option's own `Symbol` is
/// usable are the rows of the `OPT` to `FUT` fallback ([`future_symbols`]) used.
///
/// # Errors
///
/// [`Error::Value`] for a blank `Symbol`, or no usable future (the message names every `Symbol` tried).
pub(crate) fn select_future(
    rows: &RowIndex,
    option: &OptionContract,
) -> Result<UnderlyingFuture, Error> {
    let symbols = future_symbols(&option.symbol);
    let own = symbols.first().map(String::as_str).unwrap_or_default();
    if own.is_empty() {
        return Err(Error::value(
            "the option has a blank Symbol; cannot find its future",
        ));
    }
    let exchange = normal(&option.exchange);
    let futures = symbols
        .iter()
        .map(|symbol| usable_futures(rows, symbol, &exchange))
        .find(|futures| !futures.is_empty());
    let Some(futures) = futures else {
        let tried = if symbols.len() > 1 {
            format!(" (tried {})", symbols.join(", "))
        } else {
            String::new()
        };
        return Err(Error::value(format!(
            "no underlying future found for symbol {own}{tried}"
        )));
    };
    let wanted = option.expiry;
    let mut same = None;
    let mut later: Option<&(NaiveDate, &InstrumentRow)> = None;
    let mut earlier: Option<&(NaiveDate, &InstrumentRow)> = None;
    for future in &futures {
        // Strict comparisons keep the first of the rows that share an expiry.
        if future.0 == wanted {
            same = same.or(Some(future));
        } else if future.0 > wanted {
            later = later.filter(|l| l.0 <= future.0).or(Some(future));
        } else {
            earlier = earlier.filter(|e| e.0 >= future.0).or(Some(future));
        }
    }
    let Some(&(expiry, row)) = same.or(later).or(earlier) else {
        return Err(Error::value(format!(
            "no underlying future found for symbol {own}"
        )));
    };
    Ok(UnderlyingFuture {
        tradingsymbol: py_strip(row.get("TradingSymbol").unwrap_or("")).to_owned(),
        token: py_strip(row.get("Token").unwrap_or("")).to_owned(),
        expiry,
        same_expiry: expiry == wanted,
    })
}
