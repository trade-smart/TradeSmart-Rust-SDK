//! The live option chain's pure rules (contract §9.9 "Contracts", "Window", "Recentre"; vectors `chain_window.json`)
//! and the expiry instant of contract §10.2 (vectors `expiry_instants.json`): the series from the script master, the
//! listed strikes, the window around a pivot and the automatic-recentre target. No I/O and no state.

use std::cmp::Reverse;
use std::str::FromStr;

use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, NaiveTime, TimeZone, Utc};
use rust_decimal::Decimal;

use super::scrip_key::{ScripKey, wire_key};
use crate::core::decimal::parse_decimal_text;
use crate::core::fields::py_strip;
use crate::error::Error;
use crate::instruments::InstrumentRow;
use crate::instruments::rows::RowIndex;
use crate::models::Exchange;
use crate::raw::RawValue;
use crate::time_input::IST;

/// How many similar symbols the no-match message lists.
const SIMILAR_LIMIT: usize = 5;

/// The strike columns, in order: NFO and MCX write `StrikePrice`, BFO writes `Strike`.
pub(crate) const STRIKE_COLUMNS: [&str; 2] = ["StrikePrice", "Strike"];

/// The script master's month abbreviations (any letter case in a file).
const MONTHS: [&str; 12] = [
    "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
];

/// One option contract of a series: a CE or a PE at one strike.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChainContract {
    /// The exchange code, upper-case (`NFO`).
    pub(crate) exchange: String,
    pub(crate) token: String,
    pub(crate) trading_symbol: String,
    pub(crate) strike: Decimal,
    /// `CE` or `PE`.
    pub(crate) option_type: &'static str,
}

impl ChainContract {
    /// The stream instrument key, `EXCH|TOKEN`.
    pub(crate) fn key(&self) -> String {
        format!("{}|{}", self.exchange, self.token)
    }
}

/// A series: its expiry date and its contracts, sorted by strike, then CE before PE.
#[derive(Debug, Clone)]
pub(crate) struct ChainSeries {
    pub(crate) expiry: NaiveDate,
    pub(crate) contracts: Vec<ChainContract>,
}

/// `text` trimmed (Python's `str.strip()`) and upper-cased.
pub(crate) fn normal(text: &str) -> String {
    py_strip(text).to_uppercase()
}

/// The exchange close (IST) of an exchange with options: NFO and BFO 15:30, CDS and BCD 12:30, MCX 23:30.
fn exchange_close(code: &str) -> Option<NaiveTime> {
    let (hour, minute) = match code {
        "NFO" | "BFO" => (15, 30),
        "CDS" | "BCD" => (12, 30),
        "MCX" => (23, 30),
        _ => return None,
    };
    NaiveTime::from_hms_opt(hour, minute, 0)
}

/// The expiry instant (contract §10.2): `date` at the exchange close in IST, or at `at` (a time of day in IST) when
/// given. `None` for an exchange without a known close and no `at` (the contract's `ValueError`).
pub(crate) fn expiry_instant(
    exchange: &str,
    date: NaiveDate,
    at: Option<NaiveTime>,
) -> Option<DateTime<FixedOffset>> {
    let at = match at {
        Some(at) => at,
        None => exchange_close(&normal(exchange))?,
    };
    IST.from_local_datetime(&date.and_time(at)).single()
}

/// Whether the option of `date` has expired at `now`: its expiry instant is at or before `now`. `None` as for
/// [`expiry_instant`].
pub(crate) fn option_has_expired<Tz: TimeZone>(
    exchange: &str,
    date: NaiveDate,
    at: Option<NaiveTime>,
    now: DateTime<Tz>,
) -> Option<bool> {
    let instant = expiry_instant(exchange, date, at)?;
    Some(instant.with_timezone(&Utc) <= now.with_timezone(&Utc))
}

/// The distinct strikes, ascending (equal values such as `100` and `100.0` are one).
pub(crate) fn listed_strikes(strikes: &[Decimal]) -> Vec<Decimal> {
    let mut listed = strikes.to_vec();
    listed.sort();
    listed.dedup();
    listed
}

/// The index of the listed strike nearest to `price`; equally near: the lower one. `None` when nothing is listed.
/// `listed` is distinct and ascending.
pub(crate) fn nearest_index(listed: &[Decimal], price: Decimal) -> Option<usize> {
    let mut best: Option<(usize, Decimal)> = None;
    for (i, strike) in listed.iter().enumerate() {
        let Some(distance) = strike.checked_sub(price).map(|d| d.abs()) else {
            continue; // too far to represent: never the nearest
        };
        // Ascending: a later strike wins only when strictly nearer, so a tie keeps the lower one.
        if best.is_none_or(|(_, d)| distance < d) {
            best = Some((i, distance));
        }
    }
    best.map(|(i, _)| i)
}

/// The window of `listed` (distinct, ascending) around the pivot index: the `count` listed strikes at or below the
/// pivot (the pivot included) and the `count` above it, fewer at the edges.
pub(crate) fn window_around(listed: &[Decimal], pivot: usize, count: usize) -> Vec<Decimal> {
    let from = pivot.saturating_add(1).saturating_sub(count);
    let to = pivot
        .saturating_add(count)
        .saturating_add(1)
        .min(listed.len());
    listed
        .get(from..to)
        .map(<[Decimal]>::to_vec)
        .unwrap_or_default()
}

/// The window (contract §9.9): the pivot is the listed strike nearest to `centre` (equally near: the lower one); then
/// [`window_around`] it. Strikes are counted in listed steps; `strikes` may be unsorted and repeated. Nothing listed,
/// or a count of 0, gives an empty window.
#[cfg(test)]
pub(crate) fn select_window(strikes: &[Decimal], centre: Decimal, count: usize) -> Vec<Decimal> {
    let listed = listed_strikes(strikes);
    match nearest_index(&listed, centre) {
        Some(pivot) if count > 0 => window_around(&listed, pivot, count),
        _ => Vec::new(),
    }
}

/// The automatic-recentre target: the listed strike nearest to `price` (equally near: the lower one) when it is at
/// least 2 listed strikes from `centre` (the current pivot, or else its nearest listed strike); else `None`.
pub(crate) fn recenter_target(
    strikes: &[Decimal],
    centre: Decimal,
    price: Decimal,
) -> Option<Decimal> {
    let listed = listed_strikes(strikes);
    let target = nearest_index(&listed, price)?;
    let from = nearest_index(&listed, centre)?;
    if target.abs_diff(from) < 2 {
        return None;
    }
    listed.get(target).copied()
}

/// A script master's `Expiry` (`d-MMM-yyyy`, any letter case, such as `03-DEC-2026` or `3-Dec-2026`).
pub(crate) fn parse_script_expiry(text: &str) -> Option<NaiveDate> {
    let mut parts = py_strip(text).split('-');
    let (day, month, year) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let digits = |s: &str, lengths: &[usize]| {
        (lengths.contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u32>().ok())
            .flatten()
    };
    let day = digits(day, &[1, 2])?;
    let year = i32::try_from(digits(year, &[4])?).ok()?;
    let month = MONTHS
        .iter()
        .position(|m| m.eq_ignore_ascii_case(month))
        .and_then(|i| u32::try_from(i + 1).ok())?;
    NaiveDate::from_ymd_opt(year, month, day)
}

/// The row's expiry and contract, or `None` when the row is unusable (skipped): an `OptionType` other than CE or PE,
/// a blank token (or one that cannot be a stream key), an unparsable `Expiry` or strike.
fn contract_of(exchange: &str, row: &InstrumentRow) -> Option<(NaiveDate, ChainContract)> {
    let option_type = match normal(row.get("OptionType").unwrap_or("")).as_str() {
        "CE" => "CE",
        "PE" => "PE",
        _ => return None,
    };
    let token = py_strip(row.get("Token").unwrap_or(""));
    let code = Exchange::from_str(exchange).unwrap_or_else(|e| match e {});
    if token.is_empty() || wire_key(&ScripKey::new(code, token)).is_none() {
        return None;
    }
    let expiry = parse_script_expiry(row.get("Expiry")?)?;
    let text = STRIKE_COLUMNS.iter().find_map(|column| row.get(column))?;
    let strike = parse_decimal_text(py_strip(text))?;
    Some((
        expiry,
        ChainContract {
            exchange: exchange.to_owned(),
            token: token.to_owned(),
            trading_symbol: py_strip(row.get("TradingSymbol").unwrap_or("")).to_owned(),
            strike,
            option_type,
        },
    ))
}

/// The month character of a weekly contract's trading symbol: `1` to `9`, then `O`, `N`, `D`.
fn weekly_month(month: u32) -> String {
    match month {
        10 => "O".to_owned(),
        11 => "N".to_owned(),
        12 => "D".to_owned(),
        _ => month.to_string(),
    }
}

/// The underlying's common name in a BFO option row's `TradingSymbol` (`SENSEX` in `SENSEX26DEC84000CE`), or `None`:
/// the text before the row's own two-digit year, month (`DEC`, or a weekly contract's month character and two-digit
/// day, `D24`), strike (as filed, or without its trailing decimal zeros) and option type.
pub(crate) fn common_name(row: &InstrumentRow) -> Option<String> {
    let trading_symbol = normal(row.get("TradingSymbol")?);
    let option_type = normal(row.get("OptionType")?);
    let strike = normal(STRIKE_COLUMNS.iter().find_map(|column| row.get(column))?);
    if option_type.is_empty() || strike.is_empty() {
        return None;
    }
    let expiry = parse_script_expiry(row.get("Expiry")?)?;
    let mut strikes = vec![strike.as_str()];
    if strike.contains('.') {
        strikes.push(strike.trim_end_matches('0').trim_end_matches('.'));
    }
    let year = expiry.year() % 100;
    let monthly = MONTHS.get(usize::try_from(expiry.month0()).ok()?)?;
    let dates = [
        format!("{year:02}{monthly}"),
        format!(
            "{year:02}{}{:02}",
            weekly_month(expiry.month()),
            expiry.day()
        ),
    ];
    dates
        .iter()
        .flat_map(|date| strikes.iter().map(move |text| (date, text)))
        .find_map(|(date, text)| trading_symbol.strip_suffix(&format!("{date}{text}{option_type}")))
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

/// A BFO option `Symbol` and the common name of its first row that has one.
struct BfoSymbol {
    code: String,
    name: Option<String>,
}

impl BfoSymbol {
    /// How a message names it: `SENSEX (BSXOPT)`, or the code alone.
    fn label(&self) -> String {
        match &self.name {
            Some(name) => format!("{name} ({})", self.code),
            None => self.code.clone(),
        }
    }

    /// How many characters `symbol` shares with the beginning of the code or the name, whichever is more.
    fn shared(&self, symbol: &str) -> usize {
        let name = self.name.as_deref().unwrap_or("");
        shared_prefix(symbol, &self.code).max(shared_prefix(symbol, name))
    }
}

/// The option `Symbol`s of BFO with their common names, unordered.
fn bfo_symbols(index: &RowIndex) -> Vec<BfoSymbol> {
    index
        .option_symbols("BFO")
        .into_iter()
        .map(|code| BfoSymbol {
            name: index
                .option_series(&code, "BFO")
                .into_iter()
                .find_map(common_name),
            code,
        })
        .collect()
}

/// How many characters `a` and `b` share at their beginning.
fn shared_prefix(a: &str, b: &str) -> usize {
    a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count()
}

/// The option `Symbol` filed on `exchange` for `symbol` (both trimmed and upper-cased): `symbol` itself when option rows
/// are filed under it, when `exchange` is not BFO or when nothing matches; on BFO else the one `Symbol` whose common
/// name it is. A name of several is an error listing them.
fn resolve_symbol(index: &RowIndex, exchange: &str, symbol: &str) -> Result<String, Error> {
    if exchange != "BFO" || !index.option_series(symbol, exchange).is_empty() {
        return Ok(symbol.to_owned());
    }
    let mut codes: Vec<String> = bfo_symbols(index)
        .into_iter()
        .filter(|s| s.name.as_deref() == Some(symbol))
        .map(|s| s.code)
        .collect();
    codes.sort();
    if codes.len() > 1 {
        let message = format!(
            "symbol {} on {exchange} is the name of more than one underlying: {}; pass one of these instead",
            json_text(symbol),
            codes.join(", ")
        );
        return Err(Error::validation_at(
            &message,
            &["symbol"],
            "value_error",
            &message,
        ));
    }
    Ok(codes.pop().unwrap_or_else(|| symbol.to_owned()))
}

/// The option symbols a no-match message may list: on BFO, as `NAME (CODE)`, those whose name or code shares a
/// beginning with `symbol`, the longest first, then by text; elsewhere those starting with `first` (its first
/// character), sorted.
fn similar_symbols(index: &RowIndex, exchange: &str, symbol: &str, first: &str) -> Vec<String> {
    if exchange == "BFO" {
        let mut similar: Vec<(Reverse<usize>, String)> = bfo_symbols(index)
            .iter()
            .map(|s| (Reverse(s.shared(symbol)), s.label()))
            .filter(|(shared, _)| shared.0 > 0)
            .collect();
        similar.sort();
        return similar.into_iter().map(|(_, label)| label).collect();
    }
    let mut similar: Vec<String> = index
        .option_symbols(exchange)
        .into_iter()
        .filter(|name| !first.is_empty() && name.starts_with(first))
        .collect();
    similar.sort();
    similar
}

/// The contracts of one series (contract §9.9): the option rows of `exchange` whose `Symbol` equals `symbol` (trimmed,
/// any case; on BFO else the one `Symbol` whose common name it is, [`resolve_symbol`]) and whose `Expiry` is `expiry`;
/// with no expiry, the nearest listed one whose instant (§10.2) is after `now`. Unusable rows are skipped. A common name
/// of several `Symbol`s is an `Error::RequestValidation` listing them; no matching contract is one naming the symbol,
/// exchange and expiry and listing up to five similar option symbols ([`similar_symbols`]).
pub(crate) fn series_contracts(
    index: &RowIndex,
    exchange: &str,
    symbol: &str,
    expiry: Option<NaiveDate>,
    now: DateTime<Utc>,
) -> Result<ChainSeries, Error> {
    let exchange = normal(exchange);
    let symbol = normal(symbol);
    let filed = resolve_symbol(index, &exchange, &symbol)?;
    let parsed: Vec<(NaiveDate, ChainContract)> = index
        .option_series(&filed, &exchange)
        .into_iter()
        .filter_map(|row| contract_of(&exchange, row))
        .collect();
    let chosen = expiry.or_else(|| {
        parsed
            .iter()
            .map(|(day, _)| *day)
            .filter(|day| option_has_expired(&exchange, *day, None, now) == Some(false))
            .min()
    });
    let mut contracts: Vec<ChainContract> = parsed
        .into_iter()
        .filter(|(day, _)| Some(*day) == chosen)
        .map(|(_, contract)| contract)
        .collect();
    let Some(chosen) = chosen.filter(|_| !contracts.is_empty()) else {
        let wanted = chosen.map_or_else(
            || "the nearest unexpired expiry".to_owned(),
            |day| day.to_string(),
        );
        return Err(no_match(index, &exchange, &symbol, &wanted));
    };
    contracts.sort_by(|a, b| {
        a.strike
            .cmp(&b.strike)
            .then_with(|| a.option_type.cmp(b.option_type))
    });
    Ok(ChainSeries {
        expiry: chosen,
        contracts,
    })
}

/// `text` as a JSON string.
fn json_text(text: &str) -> String {
    RawValue::String(text.to_owned()).to_json_string()
}

/// The no-match error (the same text as the other SDKs').
fn no_match(index: &RowIndex, exchange: &str, symbol: &str, expiry: &str) -> Error {
    let first: String = symbol.chars().next().map(String::from).unwrap_or_default();
    let mut similar = similar_symbols(index, exchange, symbol, &first);
    similar.truncate(SIMILAR_LIMIT);
    let quoted = json_text(&first);
    let hint = if similar.is_empty() {
        format!("; no option symbol of {exchange} starts with {quoted}")
    } else {
        format!(
            "; option symbols of {exchange} starting with {quoted}: {}",
            similar.join(", ")
        )
    };
    let message = format!(
        "no option contracts for symbol {} on {exchange} expiring {expiry}{hint}",
        json_text(symbol)
    );
    Error::validation_at(&message, &["symbol"], "value_error", &message)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::instruments::parse::parse_script_master;
    use crate::models::Exchange;
    use crate::time_input::IST;

    /// The index of a script master whose rows are `lines` under the header of an NFO file (`Strike` for BFO).
    fn index(strike_column: &str, lines: &[&str]) -> RowIndex {
        let mut text = format!(
            "Exchange,Token,LotSize,Symbol,TradingSymbol,Expiry,Instrument,OptionType,{strike_column},TickSize,\n"
        );
        for line in lines {
            text.push_str(line);
            text.push('\n');
        }
        RowIndex::build(parse_script_master(text.as_bytes(), &Exchange::Nfo).unwrap())
    }

    fn ist(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> DateTime<Utc> {
        IST.with_ymd_and_hms(y, m, d, h, min, s)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn the_series_takes_the_nearest_unexpired_expiry_ce_before_pe() {
        let idx = index(
            "StrikePrice",
            &[
                "NFO,1,65,NIFTY,NIFTY1,26-NOV-2026,OPTIDX,CE,100,0.05,",
                "NFO,2,65,NIFTY,NIFTY2,03-dec-2026,OPTIDX,PE,100,0.05,",
                "NFO,3,65,NIFTY,NIFTY3,3-Dec-2026,OPTIDX,CE,100,0.05,",
                "NFO,4,65,NIFTY,NIFTY4,10-DEC-2026,OPTIDX,CE,100,0.05,",
            ],
        );
        // Exactly at the first expiry's close it has expired.
        let now = ist(2026, 11, 26, 15, 30, 0);
        let series = series_contracts(&idx, "nfo", " nifty ", None, now).unwrap();
        assert_eq!(series.expiry, day(2026, 12, 3));
        let keys: Vec<String> = series.contracts.iter().map(ChainContract::key).collect();
        assert_eq!(keys, ["NFO|3", "NFO|2"]);
        assert_eq!(series.contracts[0].option_type, "CE");
        assert_eq!(series.contracts[0].trading_symbol, "NIFTY3");
        // One second earlier the first is still live.
        let series = series_contracts(
            &idx,
            "NFO",
            "NIFTY",
            None,
            now - chrono::Duration::seconds(1),
        )
        .unwrap();
        assert_eq!(series.contracts[0].token, "1");
        // An explicit expiry.
        let series = series_contracts(&idx, "NFO", "NIFTY", Some(day(2026, 12, 10)), now).unwrap();
        assert_eq!(series.contracts.len(), 1);
        assert_eq!(series.contracts[0].token, "4");
    }

    #[test]
    fn unusable_rows_are_skipped_never_raised() {
        let idx = index(
            "StrikePrice",
            &[
                "NFO,1,65,NIFTY,N1,bad,OPTIDX,CE,100,0.05,",
                "NFO,2,65,NIFTY,N2,03-DEC-2026,OPTIDX,CE,x,0.05,",
                "NFO,3,65,NIFTY,N3,03-DEC-2026,OPTIDX,FUT,100,0.05,",
                "NFO, ,65,NIFTY,N4,03-DEC-2026,OPTIDX,CE,100,0.05,",
                "NFO,5#6,65,NIFTY,N5,03-DEC-2026,OPTIDX,CE,100,0.05,",
                "NFO,6,65,NIFTY,N6,03-DEC-2026,OPTIDX,pe, 110 ,0.05,",
                "NFO,7,65,NIFTY,N7,31-FEB-2026,OPTIDX,CE,100,0.05,",
            ],
        );
        let series =
            series_contracts(&idx, "NFO", "NIFTY", None, ist(2026, 11, 1, 0, 0, 0)).unwrap();
        assert_eq!(series.contracts.len(), 1, "{series:?}");
        let only = &series.contracts[0];
        assert_eq!((only.token.as_str(), only.option_type), ("6", "PE"));
        assert_eq!(only.strike, Decimal::from(110));
    }

    #[test]
    fn bfo_reads_the_strike_column() {
        let idx = index(
            "Strike",
            &[
                "BFO,1,20,BSXOPT,S1,03-DEC-2026,OPTIDX,CE,80000,0.05,",
                "BFO,2,20,BANKEX,B1,03-DEC-2026,OPTIDX,CE,60000,0.05,",
                "BFO,3,20,SBIN,S2,03-DEC-2026,OPTSTK,CE,800,0.05,",
            ],
        );
        let now = ist(2026, 11, 1, 0, 0, 0);
        let series = series_contracts(&idx, "BFO", "BSXOPT", None, now).unwrap();
        assert_eq!(series.contracts.len(), 1);
        assert_eq!(series.contracts[0].strike, Decimal::from(80000));
    }

    #[test]
    fn the_no_match_hint_lists_at_most_five_sorted_symbols() {
        let lines: Vec<String> = ["NZ", "NA", "NB", "NC", "ND", "NE", "MIDCPNIFTY"]
            .iter()
            .enumerate()
            .map(|(i, s)| format!("NFO,{i},1,{s},{s}X,03-DEC-2026,OPTIDX,CE,100,0.05,"))
            .collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let idx = index("StrikePrice", &refs);
        let err =
            series_contracts(&idx, "NFO", "nifty", None, ist(2026, 11, 1, 0, 0, 0)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "no option contracts for symbol \"NIFTY\" on NFO expiring the nearest unexpired expiry; option symbols \
             of NFO starting with \"N\": NA, NB, NC, ND, NE"
        );
        let err =
            series_contracts(&idx, "NFO", "QQQ", None, ist(2026, 11, 1, 0, 0, 0)).unwrap_err();
        assert!(
            err.to_string()
                .ends_with("; no option symbol of NFO starts with \"Q\""),
            "{err}"
        );
    }

    #[test]
    fn an_unknown_exchange_has_no_expiry_instant() {
        assert_eq!(expiry_instant("NSE", day(2026, 12, 3), None), None);
        let at = NaiveTime::from_hms_opt(9, 15, 0);
        assert_eq!(
            expiry_instant(" nse ", day(2026, 12, 3), at).map(|t| t.to_rfc3339()),
            Some("2026-12-03T09:15:00+05:30".to_owned())
        );
        assert_eq!(
            expiry_instant("nfo", day(2026, 12, 3), None).map(|t| t.to_rfc3339()),
            Some("2026-12-03T15:30:00+05:30".to_owned())
        );
    }

    #[test]
    fn an_empty_list_or_a_zero_count_is_an_empty_window() {
        assert!(select_window(&[], Decimal::from(100), 3).is_empty());
        assert!(select_window(&[Decimal::from(100)], Decimal::from(100), 0).is_empty());
        assert_eq!(
            recenter_target(&[], Decimal::from(100), Decimal::from(500)),
            None
        );
    }
}
