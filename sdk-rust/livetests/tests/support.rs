//! Helpers of the live suite that need no server: the opt-in, error kinds, equity and contract selection from the
//! script master, tick counters and the run summary. Tested offline in `helpers.rs`.

use std::collections::HashMap;
use std::sync::Mutex;

use chrono::{DateTime, Datelike, FixedOffset, NaiveDate};
use rust_decimal::Decimal;
use tradesmart::{Error, Exchange, InstrumentRow, ScripMatch};

/// The opt-in: the suite reaches the server only when this variable is exactly `1`.
pub const OPT_IN_VARIABLE: &str = "TRADESMART_LIVE_TESTS";

/// Why the live suite must not reach the server, or `None` when the owner opted in.
pub fn opt_in_refusal(getenv: impl Fn(&str) -> Option<String>) -> Option<String> {
    match getenv(OPT_IN_VARIABLE) {
        Some(value) if value == "1" => None,
        _ => Some(format!(
            "{OPT_IN_VARIABLE} is not 1: the read-only live suite is opt-in"
        )),
    }
}

/// The start of the live chain's refusal for a symbol and expiry without option contracts.
const NO_CONTRACT_TEXT: &str = "no option contracts for symbol ";

/// Whether an error with this kind and text is the live chain's "no option contracts" refusal (a skip; any other
/// error fails the test): the SDK raises it as a request validation error, so both must hold.
pub fn is_no_contract_kind(is_request_validation: bool, text: &str) -> bool {
    is_request_validation && text.contains(NO_CONTRACT_TEXT)
}

/// Whether `err` is the live chain's "no option contracts" refusal.
pub fn is_no_contract(err: &Error) -> bool {
    is_no_contract_kind(err.is_request_validation(), &err.to_string())
}

/// Whether a client or stream could not be built for want of a usable token for a known client id: the saved login
/// has expired (an authentication error) or there is no token for `TRADESMART_CLIENT_ID` (the configuration error
/// "No access token ..."). The suite skips then. Any other error fails the run, the configuration error of a run with
/// neither `TRADESMART_CLIENT_ID` nor a saved login included: an opted-in run is attended, so a run with no login at
/// all fails clearly instead of skipping.
pub fn is_no_login(err: &Error) -> bool {
    err.is_authentication()
        || (err.is_configuration() && err.to_string().contains("No access token"))
}

// ---- India Standard Time ----

/// A moment on the exchange's clock: the IST date and the seconds since IST midnight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ist {
    pub date: NaiveDate,
    pub seconds: i64,
}

impl Ist {
    /// The IST moment of `epoch` seconds (UTC plus five hours thirty).
    pub fn from_epoch(epoch: i64) -> Self {
        let local = epoch + 19_800;
        let days = local.div_euclid(86_400);
        // 1970-01-01 is day 719163 counted from 0001-01-01 as day 1.
        let date = i32::try_from(days + 719_163)
            .ok()
            .and_then(NaiveDate::from_num_days_from_ce_opt)
            .unwrap_or(NaiveDate::MIN);
        Ist {
            date,
            seconds: local.rem_euclid(86_400),
        }
    }

    /// Now.
    pub fn now() -> Self {
        Self::from_epoch(epoch_seconds())
    }
}

/// Seconds since the Unix epoch.
pub fn epoch_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}

/// Milliseconds since the Unix epoch.
pub fn epoch_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0))
}

/// Each exchange's close on an expiry day (seconds since IST midnight): a contract counts until its expiry day's
/// close (contract section 10.2). An exchange without a known close has no contract that counts.
fn expiry_close(exchange: &Exchange) -> Option<i64> {
    match exchange {
        Exchange::Nfo | Exchange::Bfo => Some(15 * 3600 + 30 * 60),
        Exchange::Cds | Exchange::Bcd => Some(12 * 3600 + 30 * 60),
        Exchange::Mcx => Some(23 * 3600 + 30 * 60),
        _ => None,
    }
}

/// Whether `now` is inside the cash market's session: a weekday from 09:15 up to (not including) 15:30 IST. Holidays
/// are not known here, so a holiday counts as open; that only changes how a no-tick skip is labelled.
pub fn in_market_hours(now: Ist) -> bool {
    let weekday = !matches!(
        now.date.weekday(),
        chrono::Weekday::Sat | chrono::Weekday::Sun
    );
    weekday && (9 * 3600 + 15 * 60..15 * 3600 + 30 * 60).contains(&now.seconds)
}

/// Whether a contract of `exchange` expiring on `expiry` (a date) still trades at `now`: its expiry instant (the
/// expiry day at the exchange's close, IST) is after `now`.
pub fn trading(exchange: &Exchange, expiry: NaiveDate, now: Ist) -> bool {
    let Some(close) = expiry_close(exchange) else {
        return false;
    };
    (i64::from(expiry.num_days_from_ce()), close)
        > (i64::from(now.date.num_days_from_ce()), now.seconds)
}

// ---- script master selection ----

/// The columns of a script-master row the selection reads, each trimmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contract {
    pub instrument: String,
    pub symbol: String,
    pub token: String,
    pub expiry: String,
    pub strike: String,
    pub option_type: String,
    pub tradingsymbol: String,
}

impl Contract {
    /// Reads the columns through `column` (a missing one is empty).
    pub fn from_columns(column: impl Fn(&str) -> Option<String>) -> Self {
        let cell = |name: &str| column(name).unwrap_or_default().trim().to_owned();
        Contract {
            instrument: cell("Instrument"),
            symbol: cell("Symbol"),
            token: cell("Token"),
            expiry: cell("Expiry"),
            // NFO and MCX write `StrikePrice`, BFO writes `Strike` (as the SDK's live chain reads them).
            strike: Some(cell("StrikePrice"))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| cell("Strike")),
            option_type: cell("OptionType"),
            tradingsymbol: cell("TradingSymbol"),
        }
    }

    /// Reads a script-master row.
    pub fn from_row(row: &InstrumentRow) -> Self {
        Self::from_columns(|name| row.get(name).map(str::to_owned))
    }
}

/// A contract with its parsed expiry and (for an option) strike.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picked {
    pub contract: Contract,
    pub expiry: NaiveDate,
    pub strike: Option<Decimal>,
}

const FUTURE_PREFIX: &str = "FUT";
const OPTION_PREFIX: &str = "OPT";

/// The contracts of `symbol` (any case) whose instrument starts with `prefix`, with a token and a readable expiry
/// (`DD-MON-YYYY`, any case) that still trades at `now`; for an option a readable strike and the option type CE.
/// Only those of the nearest such expiry.
fn nearest_rows(
    contracts: &[Contract],
    exchange: &Exchange,
    prefix: &str,
    symbol: &str,
    now: Ist,
) -> Vec<Picked> {
    let mut nearest: Vec<Picked> = Vec::new();
    for contract in contracts {
        if !contract.instrument.to_uppercase().starts_with(prefix)
            || !contract.symbol.eq_ignore_ascii_case(symbol)
            || contract.token.is_empty()
        {
            continue;
        }
        if prefix == OPTION_PREFIX && !contract.option_type.eq_ignore_ascii_case("CE") {
            continue;
        }
        let Ok(expiry) = NaiveDate::parse_from_str(&contract.expiry, "%d-%b-%Y") else {
            continue;
        };
        if !trading(exchange, expiry, now) {
            continue;
        }
        let strike = contract.strike.parse::<Decimal>().ok();
        if prefix == OPTION_PREFIX && strike.is_none() {
            continue;
        }
        let item = Picked {
            contract: contract.clone(),
            expiry,
            strike,
        };
        match nearest.first().map(|first| expiry.cmp(&first.expiry)) {
            None | Some(std::cmp::Ordering::Less) => nearest = vec![item],
            Some(std::cmp::Ordering::Equal) => nearest.push(item),
            Some(std::cmp::Ordering::Greater) => {}
        }
    }
    nearest
}

/// The future of `symbol` of the nearest expiry (the first trading symbol on a tie).
pub fn nearest_future(
    contracts: &[Contract],
    exchange: &Exchange,
    symbol: &str,
    now: Ist,
) -> Option<Picked> {
    let mut rows = nearest_rows(contracts, exchange, FUTURE_PREFIX, symbol, now);
    rows.sort_by(|a, b| a.contract.tradingsymbol.cmp(&b.contract.tradingsymbol));
    rows.into_iter().next()
}

/// A call of `symbol` of the nearest expiry at the middle strike (the upper middle of an even count); equal strikes
/// go by trading symbol.
pub fn nearest_option(
    contracts: &[Contract],
    exchange: &Exchange,
    symbol: &str,
    now: Ist,
) -> Option<Picked> {
    let mut rows = nearest_rows(contracts, exchange, OPTION_PREFIX, symbol, now);
    rows.sort_by(|a, b| {
        a.strike
            .cmp(&b.strike)
            .then_with(|| a.contract.tradingsymbol.cmp(&b.contract.tradingsymbol))
    });
    let middle = rows.len() / 2;
    rows.into_iter().nth(middle)
}

/// The NSE equity of `symbol` among search results: the match on NSE whose trading symbol is exactly
/// `<symbol>-EQ` and that has a token, as (trading symbol, token).
pub fn nse_equity(matches: &[ScripMatch], symbol: &str) -> Option<(String, String)> {
    let wanted = format!("{symbol}-EQ");
    matches.iter().find_map(|m| {
        let exchange = m.exchange.as_deref().map(str::trim);
        let tradingsymbol = m.tradingsymbol.as_deref().map(str::trim);
        let token = m.token.as_deref().map(str::trim).filter(|t| !t.is_empty());
        (exchange == Some("NSE") && tradingsymbol == Some(wanted.as_str()))
            .then_some(())
            .and(token)
            .map(|token| (wanted.clone(), token.to_owned()))
    })
}

// ---- the derived reads' checks ----

/// The statuses `option_greeks` returns.
const GREEKS_STATUSES: [&str; 5] = [
    "ok",
    "near_expiry",
    "expired",
    "price_at_or_below_intrinsic",
    "no_price",
];

/// What is wrong with an `option_greeks` result read live: a status outside the known ones, a value (by name) or the
/// years to expiry that is not finite. Empty when nothing is.
pub fn greeks_problems(
    status: &str,
    values: &[(&str, Option<f64>)],
    years_to_expiry: f64,
) -> Vec<String> {
    let mut problems = Vec::new();
    if !GREEKS_STATUSES.contains(&status) {
        problems.push(format!("status {status} is not one of the known statuses"));
    }
    for (name, value) in values {
        if value.is_some_and(|v| !v.is_finite()) {
            problems.push(format!("{name} is not finite"));
        }
    }
    if !years_to_expiry.is_finite() {
        problems.push("years_to_expiry is not finite".to_owned());
    }
    problems
}

/// What is wrong with an `option_greeks` result of an MCX option on top of [`greeks_problems`]: options on futures
/// are priced with Black-76 on the future itself (no carry), so the model must be `black76` and the forward equal the
/// underlying price (relative 1e-6) when both are known and finite. Empty when nothing is.
// The Greeks are floats (the SDK's `greeks` module is the one float exemption); comparing two of them is float math.
#[allow(clippy::float_arithmetic)]
pub fn mcx_greeks_problems(
    model: &str,
    forward: Option<f64>,
    underlying_price: Option<f64>,
) -> Vec<String> {
    let mut problems = Vec::new();
    if model != "black76" {
        problems.push(format!("model {model} on MCX, not black76"));
    }
    if let (Some(f), Some(u)) = (forward, underlying_price) {
        if f.is_finite() && u.is_finite() && (f - u).abs() > (1e-6 * u.abs()).max(1e-12) {
            problems.push("the forward differs from the underlying price on MCX".to_owned());
        }
    }
    problems
}

/// What is wrong with an `option_chain_snapshot` read live, given its rows as (strike, option type), how many
/// contracts it lists as missing, its put-call ratios and its max-pain strike: no row and nothing missing, rows out of
/// (strike, CE before PE) order, a negative ratio, a max-pain strike that is not a row's. Empty when nothing is.
pub fn snapshot_problems(
    rows: &[(Decimal, &str)],
    missing: usize,
    ratios: &[Option<Decimal>],
    max_pain: Option<Decimal>,
) -> Vec<String> {
    let mut problems = Vec::new();
    if rows.is_empty() && missing == 0 {
        problems.push("the chain listed no contract at all".to_owned());
    }
    let key = |(strike, option_type): &(Decimal, &str)| (*strike, *option_type != "CE");
    if rows.windows(2).any(|pair| match pair {
        [a, b] => key(a) > key(b),
        _ => false,
    }) {
        problems.push("rows are not sorted by strike, CE before PE".to_owned());
    }
    if ratios
        .iter()
        .any(|ratio| ratio.is_some_and(|r| r < Decimal::ZERO))
    {
        problems.push("a put-call ratio is negative".to_owned());
    }
    if max_pain.is_some_and(|strike| !rows.iter().any(|(s, _)| *s == strike)) {
        problems.push("the max-pain strike is not among the rows".to_owned());
    }
    problems
}

// ---- tick counters ----

/// Counts the touchline feeds of the watched keys (`EXCHANGE|token`); an acknowledgement is not a tick. Safe for
/// concurrent use.
#[derive(Debug)]
pub struct TouchlineTicks {
    keys: Vec<String>,
    count: Mutex<usize>,
}

impl TouchlineTicks {
    pub fn new(keys: Vec<String>) -> Self {
        Self {
            keys,
            count: Mutex::new(0),
        }
    }

    /// Takes one feed's exchange and token; whether it was a feed of a watched key.
    pub fn observe_parts(&self, exchange: Option<&str>, token: Option<&str>) -> bool {
        let (Some(exchange), Some(token)) = (exchange, token) else {
            return false;
        };
        if !self
            .keys
            .iter()
            .any(|key| *key == format!("{exchange}|{token}"))
        {
            return false;
        }
        if let Ok(mut count) = self.count.lock() {
            *count += 1;
        }
        true
    }

    /// Takes one stream message; whether it was a touchline feed of a watched key.
    pub fn observe(&self, message: &tradesmart::StreamMessage) -> bool {
        match message {
            tradesmart::StreamMessage::TouchlineFeed(feed) => {
                self.observe_parts(feed.exchange.as_deref(), feed.token.as_deref())
            }
            _ => false,
        }
    }

    /// The feeds counted so far.
    pub fn ticks(&self) -> usize {
        self.count.lock().map_or(0, |count| *count)
    }
}

/// Counts the live ticks among a chain's updated rows. A contract's first priced value is its subscription
/// acknowledgement, which carries the last price even when the market is closed, so it is not a tick; a later update
/// of that contract with a new update time is. Safe for concurrent use.
#[derive(Debug, Default)]
struct ChainState {
    seen: HashMap<String, Option<DateTime<FixedOffset>>>,
    count: usize,
}

/// See [`ChainState`]: the update time last seen per contract, and the ticks counted.
#[derive(Debug, Default)]
pub struct ChainTicks {
    state: Mutex<ChainState>,
}

impl ChainTicks {
    /// Takes one updated row's token, whether it has a last price, and its update time; whether it was a live tick.
    pub fn observe_parts(
        &self,
        token: &str,
        has_price: bool,
        updated_at: Option<DateTime<FixedOffset>>,
    ) -> bool {
        if !has_price {
            return false;
        }
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        let previous = state.seen.insert(token.to_owned(), updated_at);
        match previous {
            Some(before) if before != updated_at => {
                state.count += 1;
                true
            }
            _ => false,
        }
    }

    /// The live ticks counted so far.
    pub fn ticks(&self) -> usize {
        self.state.lock().map_or(0, |state| state.count)
    }
}

// ---- the run summary ----

/// Passed, skipped and failed cases.
#[derive(Debug, Default)]
pub struct Summary {
    passed: usize,
    skipped: usize,
    market_skipped: usize,
    failed: usize,
}

impl Summary {
    /// A skip for want of a tick while the market is open (counted apart: a quiet feed then deserves a look).
    pub fn market_skip(&mut self) {
        self.market_skipped += 1;
    }

    /// Whether the run counts as clean: nothing failed and something passed. Err carries why not.
    pub fn verdict(&self) -> Result<(), String> {
        if self.failed > 0 {
            return Err(format!("{} failed", self.failed));
        }
        if self.passed == 0 {
            return Err("nothing passed with the opt-in on".to_owned());
        }
        Ok(())
    }

    pub fn pass(&mut self) {
        self.passed += 1;
    }

    pub fn skip(&mut self) {
        self.skipped += 1;
    }

    pub fn fail(&mut self) {
        self.failed += 1;
    }

    /// The summary line.
    pub fn line(&self) -> String {
        format!(
            "live suite: {} passed, {} skipped, {} skipped in market hours (no tick), {} failed",
            self.passed, self.skipped, self.market_skipped, self.failed
        )
    }

    /// Whether nothing failed (skips are not failures).
    pub fn ok(&self) -> bool {
        self.failed == 0
    }
}
