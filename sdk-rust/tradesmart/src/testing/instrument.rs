//! An instrument the offline broker knows.

use chrono::NaiveDate;
use rust_decimal::Decimal;

use super::replies::{decimal_text, price_text, string};
use crate::raw::RawObject;

/// One instrument the offline broker knows: `SearchScrip`, `GetSecurityInfo`, `GetQuotes` and `GetOptionChain` serve
/// it. Build it with [`Instrument::new`] and the setters; [`OfflineBroker::add_instrument`](super::OfflineBroker::add_instrument)
/// checks it.
///
/// ```
/// use chrono::NaiveDate;
/// use tradesmart::testing::Instrument;
///
/// let call = Instrument::new("NFO", "50001", "NIFTY31DEC26C24000")
///     .kind("OPTIDX")
///     .lot_size(75)
///     .expiry(NaiveDate::from_ymd_opt(2026, 12, 31).unwrap_or_default())
///     .strike(24000.into())
///     .option_type("CE")
///     .underlying("NIFTY")
///     .wire_extra("frzqty", "1800");
/// # let _ = call;
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instrument {
    exchange: String,
    token: String,
    symbol: String,
    lot_size: u64,
    tick_size: Decimal,
    kind: String,
    expiry: Option<NaiveDate>,
    strike: Option<Decimal>,
    option_type: Option<String>,
    underlying: Option<String>,
    wire_extra: Vec<(String, String)>,
}

/// The segment (`seg`) of each exchange.
pub(crate) fn segment(exchange: &str) -> &'static str {
    match exchange {
        "NSE" | "BSE" => "EQT",
        "NFO" | "BFO" => "DER",
        "CDS" | "BCD" => "FX",
        "MCX" => "COM",
        _ => "",
    }
}

impl Instrument {
    /// The instrument `symbol` (the trading symbol, such as `SBIN-EQ`) with exchange token `token` on `exchange` (the
    /// wire code: `NSE`, `NFO`, ...): lot size 1, tick size 0.05, instrument kind `EQ`, no expiry or strike, the
    /// underlying the part of the symbol before the first `-`.
    pub fn new(
        exchange: impl Into<String>,
        token: impl Into<String>,
        symbol: impl Into<String>,
    ) -> Self {
        Self {
            exchange: exchange.into(),
            token: token.into(),
            symbol: symbol.into(),
            lot_size: 1,
            tick_size: Decimal::new(5, 2),
            kind: "EQ".to_owned(),
            expiry: None,
            strike: None,
            option_type: None,
            underlying: None,
            wire_extra: Vec::new(),
        }
    }

    /// The lot size (`ls`), at least 1.
    #[must_use]
    pub fn lot_size(mut self, lot_size: u64) -> Self {
        self.lot_size = lot_size;
        self
    }

    /// The tick size (`ti`), above 0. The price precision (`pp`) follows it: its decimals, at least 2.
    #[must_use]
    pub fn tick_size(mut self, tick_size: Decimal) -> Self {
        self.tick_size = tick_size;
        self
    }

    /// The instrument kind (`instname`: `EQ`, `OPTIDX`, `FUTSTK`, ...). A kind starting with `FUT` gets the option
    /// type `XX` unless one is set.
    #[must_use]
    pub fn kind(mut self, kind: impl Into<String>) -> Self {
        self.kind = kind.into();
        self
    }

    /// The expiry day (`exd`, written as `31-DEC-2026`).
    #[must_use]
    pub fn expiry(mut self, expiry: NaiveDate) -> Self {
        self.expiry = Some(expiry);
        self
    }

    /// The strike price of an option (`strprc`).
    #[must_use]
    pub fn strike(mut self, strike: Decimal) -> Self {
        self.strike = Some(strike);
        self
    }

    /// The option type of an option (`optt`: `CE` or `PE`).
    #[must_use]
    pub fn option_type(mut self, option_type: impl Into<String>) -> Self {
        self.option_type = Some(option_type.into());
        self
    }

    /// The underlying's symbol (`symname`); option chains group the contracts of one underlying and expiry.
    #[must_use]
    pub fn underlying(mut self, underlying: impl Into<String>) -> Self {
        self.underlying = Some(underlying.into());
        self
    }

    /// Another wire key of the instrument, such as `frzqty` (the freeze quantity that `security_info` replies carry
    /// and that `place_sliced_order` slices by). A later value of the same key replaces an earlier one.
    #[must_use]
    pub fn wire_extra(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.wire_extra.push((key.into(), value.into()));
        self
    }

    /// The exchange and token, the instrument's key.
    pub(crate) fn key(&self) -> (String, String) {
        (self.exchange.clone(), self.token.clone())
    }

    /// The instrument as a `SearchScrip` match (also the base of chains, quotes and security info), or why it cannot
    /// be added.
    pub(crate) fn row(&self) -> Result<RawObject, &'static str> {
        if [&self.exchange, &self.token, &self.symbol]
            .iter()
            .any(|s| s.trim().is_empty())
        {
            return Err("an instrument needs an exchange, a token and a symbol");
        }
        if self.lot_size == 0 {
            return Err("lot size must be a positive number");
        }
        if self.tick_size <= Decimal::ZERO {
            return Err("tick size must be a positive number");
        }
        let underlying = self
            .underlying
            .clone()
            .unwrap_or_else(|| self.symbol.split('-').next().unwrap_or_default().to_owned());
        let decimals = self.tick_size.scale().max(2);
        let mut row = RawObject::new();
        for (key, value) in [
            ("exch", self.exchange.clone()),
            ("token", self.token.clone()),
            ("tsym", self.symbol.clone()),
            ("cname", self.symbol.clone()),
            ("dname", self.symbol.clone()),
            ("instname", self.kind.clone()),
            ("symname", underlying),
            ("seg", segment(&self.exchange).to_owned()),
            ("pp", decimals.to_string()),
            ("ls", self.lot_size.to_string()),
            ("ti", decimal_text(&self.tick_size)),
        ] {
            row.insert(key.to_owned(), string(value));
        }
        if let Some(option_type) = &self.option_type {
            row.insert("optt".to_owned(), string(option_type.as_str()));
        } else if self.kind.to_ascii_uppercase().starts_with("FUT") {
            row.insert("optt".to_owned(), string("XX"));
        }
        if let Some(strike) = &self.strike {
            row.insert("strprc".to_owned(), string(price_text(strike)));
        }
        if let Some(expiry) = &self.expiry {
            let day = expiry.format("%d-%b-%Y").to_string().to_ascii_uppercase();
            row.insert("exd".to_owned(), string(day));
        }
        for (key, value) in &self.wire_extra {
            row.insert(key.clone(), string(value.as_str()));
        }
        Ok(row)
    }
}
