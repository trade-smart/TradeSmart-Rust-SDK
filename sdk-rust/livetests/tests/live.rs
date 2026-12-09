//! The read-only live suite of the Rust SDK: every read method, the derived reads on NFO and on MCX (`option_greeks`,
//! `option_chain_snapshot` with its put-call ratios and max pain, `buildup`), the NFO and MCX script-master downloads,
//! a touchline subscription through a handler and through `messages()`, and a live option chain, against the
//! production server (the client is built by `from_env` with the default configuration, whose URLs are production's;
//! the suite has no UAT mode). It is opt-in
//! (`TRADESMART_LIVE_TESTS=1`), runs one case at a time and holds an exclusive lock file for the whole run. It never
//! places, modifies or cancels anything and never exchanges an auth code: `tradesmart/tests/live_scan.rs` scans this
//! folder and fails on any such call. It uses the public API only. Run it from `sdk-rust/` after logging in:
//!
//! ```text
//! docker compose run --rm -e TRADESMART_LIVE_TESTS=1 live
//! ```
//!
//! Without the opt-in the run prints why it did nothing and exits 0, so a test run that names it stays offline.
//! A skip needs a real reason and is never a failure: no tick (a `SKIP:` line; on a weekday between 09:15 and 15:30
//! IST it is printed `SKIP (market hours, no tick):` and counted apart in the summary, since a quiet feed while the
//! market is open deserves a look), no NIFTY (or CRUDEOIL or GOLD) contract in the script master, an empty search
//! result, an empty order book. An error answer (server, transport, 404, timeout, authentication, a refused margin
//! read) is a failure. The
//! run exits non-zero when any case failed, when the client could not be built (no usable login included: an
//! opted-in run is attended and must log in first) and when nothing passed.
//!
//! The lock file lives in the container's temporary folder, so it keeps two runs apart only inside one container; two
//! `docker compose run` containers each have their own folder. Run one live suite at a time per account.
//!
//! The helpers (opt-in, lock, recorder, selection, counters, verdict) are tested offline in `helpers.rs`.
#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::print_stdout,
    clippy::print_stderr
)]

mod lock;
mod recorder;
mod support;

use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Days;
use futures_util::StreamExt;
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use tokio::runtime::Runtime;
use tradesmart::{
    AsyncTradeSmart, AsyncTradeSmartStream, ChainRow, ClientConfig, DownloadInstrumentsOptions,
    Error, Exchange, HistoricalDataOptions, HoldingsOptions, InstrumentsOptions, LiveOptionChain,
    OptionChainOptions, OptionGreeksOptions, OrderMarginParams, OrderType, Price, Product,
    RawObject, ScripKey, StreamMessage, StreamOptions, TimeInput, TransactionType,
    analytics::PcrBy,
};

use support::{Contract, Ist};

/// How long a stream case waits for live ticks before it skips (market closed or quiet).
const TICK_WAIT: Duration = Duration::from_secs(45);

/// The liquid NSE equities the market-data cases read; the first one found is used.
const EQUITY_SYMBOLS: [&str; 2] = ["INFY", "RELIANCE"];

/// The MCX underlyings the MCX cases try, in order (as the Python suite).
const MCX_SYMBOLS: [&str; 2] = ["CRUDEOIL", "GOLD"];

/// Why a case ended early: a skip with its reason, a skip for want of a live tick (reported apart when the market is
/// open), or a failure with its message.
#[derive(Debug)]
enum Stop {
    Skip(String),
    NoTick(String),
    Fail(String),
}

/// A case passes (`Ok`), skips or fails.
type Case = Result<(), Stop>;

fn skip<T>(reason: impl Into<String>) -> Result<T, Stop> {
    Err(Stop::Skip(reason.into()))
}

fn no_tick<T>(reason: impl Into<String>) -> Result<T, Stop> {
    Err(Stop::NoTick(reason.into()))
}

fn fail<T>(message: impl Into<String>) -> Result<T, Stop> {
    Err(Stop::Fail(message.into()))
}

/// What the cases share: the runtime, the async client, the run's own account ids (for the recorder's `*_matches`),
/// the NSE equity and the NIFTY contracts of the script master.
struct Suite {
    rt: Runtime,
    client: AsyncTradeSmart,
    own: Vec<String>,
    equity: Option<(String, String)>,
    nifty: Option<Vec<Contract>>,
    mcx: Option<Vec<Contract>>,
}

impl Suite {
    /// The async client (a run that cannot build one never starts the cases).
    fn client(&self) -> Result<AsyncTradeSmart, Stop> {
        Ok(self.client.clone())
    }

    /// Runs one SDK read to the end within `secs`: its value and latency in milliseconds. Any error answer, a 404
    /// included, and a read that does not answer in time is a failure.
    fn run<T>(
        &self,
        secs: u64,
        what: &str,
        call: impl Future<Output = Result<T, Error>>,
    ) -> Result<(T, u64), Stop> {
        let start = Instant::now();
        let outcome = self
            .rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(secs), call).await });
        let ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        match outcome {
            Ok(Ok(value)) => Ok((value, ms)),
            Ok(Err(err)) => fail(format!("{what}: {err}")),
            Err(_) => fail(format!("{what}: no answer within {secs} s")),
        }
    }

    /// Appends what the case observed (shapes, counts, latencies) to `sdk-rust/.live-results/`.
    fn record(&self, test: &str, data: Map<String, Value>) -> Case {
        let line = recorder::record_line(support::epoch_millis(), test, &data, &self.own);
        recorder::append_record(&recorder::results_folder(), &line)
            .or_else(|err| fail(format!("recording the observation: {err}")))
    }

    /// Notes the run's own account ids found in a model's wire object.
    fn learn_own_ids(&mut self, raw: &RawObject) {
        for key in raw.keys() {
            if let (true, Some(tradesmart::RawValue::String(id))) =
                (recorder::is_id_key(key), raw.get(key))
            {
                if !id.trim().is_empty() && !self.own.contains(id) {
                    self.own.push(id.clone());
                }
            }
        }
    }

    /// The NSE equity the market-data cases read: the first of [`EQUITY_SYMBOLS`] that `search_instruments` finds
    /// as `<symbol>-EQ`, once per run. A search that finds no such match drops that symbol; with none left the case
    /// skips. A search that errors (server, transport, 404, timeout, authentication) fails.
    fn live_equity(&mut self) -> Result<(String, String), Stop> {
        if let Some(found) = &self.equity {
            return Ok(found.clone());
        }
        let client = self.client()?;
        let mut reasons = Vec::new();
        for symbol in EQUITY_SYMBOLS {
            let answer = self.rt.block_on(async {
                tokio::time::timeout(Duration::from_secs(60), client.search_instruments(symbol))
                    .await
            });
            match answer {
                Ok(Ok(matches)) => match support::nse_equity(&matches, symbol) {
                    Some(found) => {
                        self.equity = Some(found.clone());
                        return Ok(found);
                    }
                    None => reasons.push(format!("{symbol} (no NSE -EQ match)")),
                },
                Ok(Err(err)) => return fail(format!("search_instruments {symbol}: {err}")),
                Err(_) => {
                    return fail(format!(
                        "search_instruments {symbol}: no answer within 60 s"
                    ));
                }
            }
        }
        skip(format!("no NSE equity found: {}", reasons.join(", ")))
    }

    /// The NIFTY contracts of the NFO script master: downloaded once per run (`download_instruments`, into the
    /// client's cache folder), then read from the saved file (`instruments`, no further download while it is fresh).
    fn nifty_contracts(&mut self) -> Result<Vec<Contract>, Stop> {
        if let Some(found) = &self.nifty {
            return Ok(found.clone());
        }
        let contracts = self.contracts_of(Exchange::Nfo, &["NIFTY"], "script_master")?;
        self.nifty = Some(contracts.clone());
        Ok(contracts)
    }

    /// The contracts of [`MCX_SYMBOLS`] in the MCX script master, read as [`Suite::nifty_contracts`] reads NFO's.
    fn mcx_contracts(&mut self) -> Result<Vec<Contract>, Stop> {
        if let Some(found) = &self.mcx {
            return Ok(found.clone());
        }
        let contracts = self.contracts_of(Exchange::Mcx, &MCX_SYMBOLS, "script_master_mcx")?;
        self.mcx = Some(contracts.clone());
        Ok(contracts)
    }

    /// Downloads the exchange's script master (`download_instruments`), reads it (`instruments`), records its shape
    /// under `record_as`, and returns the contracts whose `Symbol` is one of `symbols` (trimmed, any case).
    fn contracts_of(
        &mut self,
        exchange: Exchange,
        symbols: &[&str],
        record_as: &str,
    ) -> Result<Vec<Contract>, Stop> {
        let code = exchange.as_str().to_owned();
        let client = self.client()?;
        let (path, download_ms) = self.run(
            180,
            &format!("download_instruments {code}"),
            client.download_instruments(exchange.clone(), DownloadInstrumentsOptions::default()),
        )?;
        let bytes = std::fs::metadata(&path).map_or(0, |m| m.len());
        if bytes == 0 {
            return fail(format!(
                "download_instruments {code}: the saved file is missing or empty"
            ));
        }
        let (rows, read_ms) = self.run(
            180,
            &format!("instruments {code}"),
            client.instruments(exchange, InstrumentsOptions::default()),
        )?;
        let Some(first) = rows.first() else {
            return fail(format!("instruments {code}: no rows"));
        };
        let mut row_shape = Map::new();
        for key in first.keys() {
            row_shape.insert(key.to_owned(), json!("string"));
        }
        let contracts: Vec<Contract> = rows
            .iter()
            .filter(|row| {
                row.get("Symbol").is_some_and(|s| {
                    symbols
                        .iter()
                        .any(|wanted| s.trim().eq_ignore_ascii_case(wanted))
                })
            })
            .map(Contract::from_row)
            .collect();
        let mut data = Map::new();
        data.insert("exchange".into(), json!(code));
        data.insert("download_ms".into(), json!(download_ms));
        data.insert("bytes".into(), json!(bytes));
        data.insert("read_ms".into(), json!(read_ms));
        data.insert("rows".into(), json!(rows.len()));
        data.insert("symbol_rows".into(), json!(contracts.len()));
        data.insert("row".into(), Value::Object(row_shape));
        self.record(record_as, data)?;
        Ok(contracts)
    }
}

fn data(pairs: Vec<(&str, Value)>) -> Map<String, Value> {
    pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

// ---- account reads ----

fn profile(s: &mut Suite) -> Case {
    let client = s.client()?;
    s.own.push(client.client_id().to_owned());
    let (details, ms) = s.run(60, "profile", client.profile())?;
    s.learn_own_ids(details.raw());
    if let Some(id) = details.account_id.as_deref() {
        s.own.push(id.to_owned());
    }
    let shape = recorder::shape_of_object(details.raw(), &s.own);
    s.record("profile", data(vec![("ms", json!(ms)), ("shape", shape)]))
}

/// Records a list read: its length, latency and the shape of its first element.
fn list_case<T>(
    s: &mut Suite,
    name: &str,
    answer: Result<(Vec<T>, u64), Stop>,
    raw: fn(&T) -> &RawObject,
) -> Case {
    let (items, ms) = answer?;
    let shape = recorder::shape_of_list(items.iter().map(raw), &s.own);
    s.record(
        name,
        data(vec![
            ("ms", json!(ms)),
            ("count", json!(items.len())),
            ("shape", shape),
        ]),
    )
}

fn margins(s: &mut Suite) -> Case {
    let client = s.client()?;
    let (limits, ms) = s.run(60, "margins", client.margins())?;
    let shape = recorder::shape_of_object(limits.raw(), &s.own);
    s.record("margins", data(vec![("ms", json!(ms)), ("shape", shape)]))
}

fn positions(s: &mut Suite) -> Case {
    let client = s.client()?;
    let answer = s.run(60, "positions", client.positions());
    list_case(s, "positions", answer, tradesmart::Position::raw)
}

fn holdings(s: &mut Suite) -> Case {
    let client = s.client()?;
    let answer = s.run(60, "holdings", client.holdings(HoldingsOptions::default()));
    list_case(s, "holdings", answer, tradesmart::Holding::raw)
}

fn orders(s: &mut Suite) -> Case {
    let client = s.client()?;
    let answer = s.run(60, "orders", client.orders());
    list_case(s, "orders", answer, tradesmart::Order::raw)
}

fn trades(s: &mut Suite) -> Case {
    let client = s.client()?;
    let answer = s.run(60, "trades", client.trades());
    list_case(s, "trades", answer, tradesmart::Trade::raw)
}

fn pending_gtts(s: &mut Suite) -> Case {
    let client = s.client()?;
    let answer = s.run(60, "pending_gtts", client.pending_gtts());
    list_case(s, "pending_gtts", answer, tradesmart::Gtt::raw)
}

fn triggered_gtts(s: &mut Suite) -> Case {
    let client = s.client()?;
    let answer = s.run(60, "triggered_gtts", client.triggered_gtts());
    list_case(s, "triggered_gtts", answer, tradesmart::TriggeredGtt::raw)
}

fn gtt_alert_types(s: &mut Suite) -> Case {
    let client = s.client()?;
    let (types, ms) = s.run(60, "gtt_alert_types", client.gtt_alert_types())?;
    s.record(
        "gtt_alert_types",
        data(vec![("ms", json!(ms)), ("count", json!(types.len()))]),
    )
}

fn order_history(s: &mut Suite) -> Case {
    let client = s.client()?;
    let (orders, _) = s.run(60, "orders", client.orders())?;
    let Some(order_id) = orders
        .iter()
        .find_map(|o| o.order_id.as_deref().filter(|id| !id.is_empty()))
    else {
        return skip("no order in today's order book to read the history of");
    };
    let answer = s.run(60, "order_history", client.order_history(order_id));
    list_case(
        s,
        "order_history",
        answer,
        tradesmart::OrderHistoryEntry::raw,
    )
}

// ---- market data ----

fn quote_and_security_info(s: &mut Suite) -> Case {
    let client = s.client()?;
    let (tradingsymbol, token) = s.live_equity()?;
    let _ = tradingsymbol;
    let (quote, quote_ms) = s.run(60, "quote", client.quote(Exchange::Nse, &token))?;
    let (info, info_ms) = s.run(
        60,
        "security_info",
        client.security_info(Exchange::Nse, &token),
    )?;
    if quote.token.as_deref() != Some(token.as_str()) {
        return fail("quote: the token of another instrument");
    }
    let quote_shape = recorder::shape_of_object(quote.raw(), &s.own);
    let info_shape = recorder::shape_of_object(info.raw(), &s.own);
    s.record(
        "quote_and_security_info",
        data(vec![
            ("quote_ms", json!(quote_ms)),
            ("quote", quote_shape),
            ("info_ms", json!(info_ms)),
            ("info", info_shape),
        ]),
    )
}

fn historical_data(s: &mut Suite) -> Case {
    let client = s.client()?;
    let (_, token) = s.live_equity()?;
    let now = support::epoch_seconds();
    let options = HistoricalDataOptions::default()
        .from(TimeInput::epoch(now - 72 * 3600))
        .to(TimeInput::epoch(now))
        .interval(5);
    let answer = s.run(
        60,
        "historical_data",
        client.historical_data(Exchange::Nse, &token, options),
    );
    // An empty answer (a closed market, no trades) is a pass.
    list_case(s, "historical_data", answer, tradesmart::Candle::raw)
}

fn daily_history(s: &mut Suite) -> Case {
    let client = s.client()?;
    let (tradingsymbol, _) = s.live_equity()?;
    let today = Ist::now().date;
    let from = today - Days::new(30);
    let answer = s.run(
        60,
        "daily_history",
        client.daily_history(Exchange::Nse, &tradingsymbol, from, today),
    );
    list_case(s, "daily_history", answer, tradesmart::DailyCandle::raw)
}

fn order_margin(s: &mut Suite) -> Case {
    let client = s.client()?;
    let (tradingsymbol, token) = s.live_equity()?;
    let (quote, _) = s.run(60, "quote", client.quote(Exchange::Nse, &token))?;
    let Some(last) = quote.last_price.filter(|p| *p > Decimal::ZERO) else {
        return skip("no last price to compute the margin at");
    };
    let params = OrderMarginParams::new(
        Exchange::Nse,
        tradingsymbol,
        1,
        Product::Cnc,
        TransactionType::Buy,
        OrderType::Limit,
    )
    .price(last);
    // No refusal text of a margin read for an account without funds is known (none is recorded in the API notes), so
    // nothing here is skipped for a refusal: any error answer fails, and the owner decides after the first run.
    let (margin, ms) = s.run(60, "order_margin", client.order_margin(params))?;
    let shape = recorder::shape_of_object(margin.raw(), &s.own);
    s.record(
        "order_margin",
        data(vec![("ms", json!(ms)), ("shape", shape)]),
    )
}

// ---- script master and option chain ----

fn script_master(s: &mut Suite) -> Case {
    s.nifty_contracts().map(|_| ())
}

fn option_chain(s: &mut Suite) -> Case {
    let client = s.client()?;
    let contracts = s.nifty_contracts()?;
    let Some(option) = support::nearest_option(&contracts, &Exchange::Nfo, "NIFTY", Ist::now())
    else {
        return skip("no NIFTY index option of a current expiry in the NFO script master");
    };
    let Some(strike) = option.strike else {
        return skip("the chosen NIFTY option has no readable strike");
    };
    let answer = s.run(
        60,
        "option_chain",
        client.option_chain(
            Exchange::Nfo,
            &option.contract.tradingsymbol,
            Price::from(strike),
            5,
        ),
    );
    let (chain, ms) = answer?;
    let shape = recorder::shape_of_list(chain.iter().map(tradesmart::OptionContract::raw), &s.own);
    s.record(
        "option_chain",
        data(vec![
            ("ms", json!(ms)),
            ("count", json!(chain.len())),
            ("shape", shape),
        ]),
    )?;
    if chain.is_empty() {
        return fail("option_chain around an existing option came back empty");
    }
    Ok(())
}

// ---- the derived reads: Greeks, the chain snapshot and buildup, on NFO and MCX ----

/// The NIFTY call (CE; `support::nearest_option` never picks a put) of the nearest expiry at the middle strike.
fn nifty_option(s: &mut Suite) -> Result<support::Picked, Stop> {
    let contracts = s.nifty_contracts()?;
    match support::nearest_option(&contracts, &Exchange::Nfo, "NIFTY", Ist::now()) {
        Some(option) => Ok(option),
        None => skip("no NIFTY index option of a current expiry in the NFO script master"),
    }
}

/// The MCX option on futures the MCX cases read, as the Python suite: the call (CE) of CRUDEOIL, else GOLD, of the
/// nearest expiry at the middle strike.
fn mcx_option(s: &mut Suite) -> Result<support::Picked, Stop> {
    let contracts = s.mcx_contracts()?;
    match MCX_SYMBOLS
        .iter()
        .find_map(|symbol| support::nearest_option(&contracts, &Exchange::Mcx, symbol, Ist::now()))
    {
        Some(option) => Ok(option),
        None => skip("no CRUDEOIL or GOLD option of a current expiry in the MCX script master"),
    }
}

/// `option_greeks` on the NIFTY call: the SDK selects and quotes the future itself. Records the status, the model, the
/// future chosen and which values came back; fails on an unknown status or a value that is not finite.
fn option_greeks(s: &mut Suite) -> Case {
    let option = nifty_option(s)?;
    greeks_case(s, Exchange::Nfo, &option, "option_greeks")
}

/// `option_greeks` on the MCX call: on top of the NFO case's checks the model must be Black-76 on the future itself
/// (the forward equals the underlying price).
fn option_greeks_mcx(s: &mut Suite) -> Case {
    let option = mcx_option(s)?;
    greeks_case(s, Exchange::Mcx, &option, "option_greeks_mcx")
}

/// Reads the Greeks of `option` on `exchange`, records them under `case_name` and checks them (on MCX also the
/// Black-76 rule).
fn greeks_case(
    s: &mut Suite,
    exchange: Exchange,
    option: &support::Picked,
    case_name: &str,
) -> Case {
    let client = s.client()?;
    let is_mcx = exchange == Exchange::Mcx;
    let (greeks, ms) = s.run(
        60,
        case_name,
        client.option_greeks(
            exchange,
            &option.contract.tradingsymbol,
            OptionGreeksOptions::default(),
        ),
    )?;
    let values = [
        ("price", greeks.price),
        ("iv", greeks.iv),
        ("delta", greeks.delta),
        ("gamma", greeks.gamma),
        ("theta", greeks.theta),
        ("vega", greeks.vega),
        ("rho", greeks.rho),
        ("option_price", greeks.option_price),
        ("underlying_price", greeks.underlying_price),
        ("forward", greeks.forward),
    ];
    let present: Map<String, Value> = values
        .iter()
        .map(|(name, value)| ((*name).to_owned(), json!(value.is_some())))
        .collect();
    s.record(
        case_name,
        data(vec![
            ("ms", json!(ms)),
            ("status", json!(greeks.status)),
            ("model", json!(greeks.model)),
            (
                "underlying_selected",
                json!(greeks.underlying_tradingsymbol.is_some()),
            ),
            ("same_expiry_future", json!(greeks.same_expiry_future)),
            ("years_to_expiry", json!(greeks.years_to_expiry)),
            ("present", Value::Object(present)),
        ]),
    )?;
    let mut problems = support::greeks_problems(&greeks.status, &values, greeks.years_to_expiry);
    if is_mcx {
        problems.extend(support::mcx_greeks_problems(
            &greeks.model,
            greeks.forward,
            greeks.underlying_price,
        ));
    }
    if !problems.is_empty() {
        return fail(format!("{case_name}: {}", problems.join("; ")));
    }
    Ok(())
}

/// `option_chain_snapshot` around the NIFTY call, five strikes each side as in the `option_chain` case (one quote per
/// contract, so the count stays small for the quote rate limit), then its put-call ratios and max pain.
fn option_chain_snapshot(s: &mut Suite) -> Case {
    let option = nifty_option(s)?;
    snapshot_case(s, Exchange::Nfo, &option, "option_chain_snapshot")
}

/// `option_chain_snapshot` around the MCX call, with the same checks.
fn option_chain_snapshot_mcx(s: &mut Suite) -> Case {
    let option = mcx_option(s)?;
    snapshot_case(s, Exchange::Mcx, &option, "option_chain_snapshot_mcx")
}

/// Reads the chain snapshot around `option` on `exchange` (five strikes each side), records it under `case_name` and
/// checks its rows, put-call ratios and max pain.
fn snapshot_case(
    s: &mut Suite,
    exchange: Exchange,
    option: &support::Picked,
    case_name: &str,
) -> Case {
    let client = s.client()?;
    let Some(strike) = option.strike else {
        return skip("the chosen option has no readable strike");
    };
    let (snapshot, ms) = s.run(
        120,
        case_name,
        client.option_chain_snapshot(
            exchange,
            &option.contract.tradingsymbol,
            Price::from(strike),
            5,
        ),
    )?;
    let pcr_oi = snapshot.pcr(PcrBy::OpenInterest);
    let pcr_volume = snapshot.pcr(PcrBy::Volume);
    let pain = snapshot.max_pain().map(|pain| pain.strike);
    s.record(
        case_name,
        data(vec![
            ("ms", json!(ms)),
            ("rows", json!(snapshot.rows.len())),
            ("missing", json!(snapshot.missing.len())),
            ("pcr_oi_known", json!(pcr_oi.is_some())),
            ("pcr_volume_known", json!(pcr_volume.is_some())),
            ("max_pain_known", json!(pain.is_some())),
        ]),
    )?;
    let rows: Vec<(Decimal, &str)> = snapshot
        .rows
        .iter()
        .map(|row| (row.strike, row.option_type.as_str()))
        .collect();
    let problems =
        support::snapshot_problems(&rows, snapshot.missing.len(), &[pcr_oi, pcr_volume], pain);
    if !problems.is_empty() {
        return fail(format!("{case_name}: {}", problems.join("; ")));
    }
    Ok(())
}

/// `buildup` of the nearest NIFTY future: one quote and today's one-minute candles. Records the state, the basis and
/// which changes were known.
fn buildup(s: &mut Suite) -> Case {
    let contracts = s.nifty_contracts()?;
    let Some(future) = support::nearest_future(&contracts, &Exchange::Nfo, "NIFTY", Ist::now())
    else {
        return skip("no NIFTY index future of a current expiry in the NFO script master");
    };
    buildup_case(s, Exchange::Nfo, &future, "buildup")
}

/// `buildup` of the nearest MCX future of CRUDEOIL, else GOLD, as the Python suite.
fn buildup_mcx(s: &mut Suite) -> Case {
    let contracts = s.mcx_contracts()?;
    let Some(future) = MCX_SYMBOLS
        .iter()
        .find_map(|symbol| support::nearest_future(&contracts, &Exchange::Mcx, symbol, Ist::now()))
    else {
        return skip("no CRUDEOIL or GOLD future of a current expiry in the MCX script master");
    };
    buildup_case(s, Exchange::Mcx, &future, "buildup_mcx")
}

/// Reads the buildup of `future` on `exchange` and records it under `case_name`.
fn buildup_case(
    s: &mut Suite,
    exchange: Exchange,
    future: &support::Picked,
    case_name: &str,
) -> Case {
    let client = s.client()?;
    let (reading, ms) = s.run(
        60,
        case_name,
        client.buildup(exchange, &future.contract.token),
    )?;
    s.record(
        case_name,
        data(vec![
            ("ms", json!(ms)),
            ("state", json!(reading.state.as_str())),
            ("basis", json!(reading.basis)),
            ("price_change_known", json!(reading.price_change.is_some())),
            ("oi_change_known", json!(reading.oi_change.is_some())),
        ]),
    )
}

// ---- streams ----

/// Builds a stream from the suite's client. The suite only gets here with a working client, so the same token being
/// refused by the stream (an authentication error) is a failure, never a skip.
fn live_stream(s: &Suite, options: StreamOptions) -> Result<AsyncTradeSmartStream, Stop> {
    let client = s.client()?;
    AsyncTradeSmartStream::from_client(&client, options)
        .or_else(|err| fail(format!("AsyncTradeSmartStream::from_client: {err}")))
}

fn start_failure(err: &Error) -> Stop {
    Stop::Fail(format!("stream start: {err}"))
}

fn touchline_through_handler_and_messages(s: &mut Suite) -> Case {
    let (_, token) = s.live_equity()?;
    let key = format!("NSE|{token}");
    let handler = Arc::new(support::TouchlineTicks::new(vec![key.clone()]));
    let looped = Arc::new(support::TouchlineTicks::new(vec![key.clone()]));
    let handler_in = Arc::clone(&handler);
    let options = StreamOptions::default().on_touchline(move |message: StreamMessage| {
        let ticks = Arc::clone(&handler_in);
        async move {
            ticks.observe(&message);
        }
    });
    let stream = live_stream(s, options)?;
    let loop_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let looped_in = Arc::clone(&looped);
    let loop_error_in = Arc::clone(&loop_error);
    let scrip = ScripKey::new(Exchange::Nse, token);

    let observed = s.rt.block_on(async {
        let started = Instant::now();
        stream.start().await.map_err(|err| start_failure(&err))?;
        let connected_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let mut messages = stream.messages();
        let reader = tokio::spawn(async move {
            while let Some(item) = messages.next().await {
                match item {
                    Ok(message) => {
                        looped_in.observe(&message);
                    }
                    Err(err) => {
                        if let Ok(mut slot) = loop_error_in.lock() {
                            *slot = Some(err.to_string());
                        }
                        return;
                    }
                }
            }
        });
        let subscribed = stream
            .subscribe_touchline(std::slice::from_ref(&scrip))
            .await;
        if let Err(err) = subscribed {
            reader.abort();
            stream.close().await;
            return Err(Stop::Fail(format!("subscribe_touchline: {err}")));
        }
        let deadline = Instant::now() + TICK_WAIT;
        while !(handler.ticks() > 0 && looped.ticks() > 0) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        reader.abort();
        let snapshot_fields = match stream.snapshot(&scrip) {
            Ok(Some(fields)) => fields.len(),
            Ok(None) => 0,
            Err(err) => {
                stream.close().await;
                return Err(Stop::Fail(format!("snapshot: {err}")));
            }
        };
        let observed = (
            connected_ms,
            stream.heartbeat_acks(),
            stream.reconnect_count(),
            snapshot_fields,
        );
        stream.close().await;
        Ok(observed)
    })?;

    let (connected_ms, heartbeat_acks, reconnects, snapshot_fields) = observed;
    s.record(
        "touchline",
        data(vec![
            ("connected_ms", json!(connected_ms)),
            ("handler_ticks", json!(handler.ticks())),
            ("loop_ticks", json!(looped.ticks())),
            ("heartbeat_acks", json!(heartbeat_acks)),
            ("reconnects", json!(reconnects)),
            ("snapshot_fields", json!(snapshot_fields)),
        ]),
    )?;
    if let Some(message) = loop_error.lock().ok().and_then(|slot| slot.clone()) {
        return fail(format!("messages: {message}"));
    }
    match (handler.ticks(), looped.ticks()) {
        (0, 0) => no_tick(format!(
            "no touchline tick from {key} within {} s",
            TICK_WAIT.as_secs()
        )),
        (0, _) => fail("the messages stream got touchline ticks but the handler got none"),
        (_, 0) => fail("the handler got touchline ticks but the messages stream got none"),
        _ => Ok(()),
    }
}

fn live_option_chain(s: &mut Suite) -> Case {
    let contracts = s.nifty_contracts()?;
    let Some(future) = support::nearest_future(&contracts, &Exchange::Nfo, "NIFTY", Ist::now())
    else {
        return skip("no NIFTY index future of a current expiry in the NFO script master");
    };
    let ticks = Arc::new(support::ChainTicks::default());
    let ticks_in = Arc::clone(&ticks);
    let stream = live_stream(s, StreamOptions::default())?;
    let options = OptionChainOptions::default()
        .count(2)
        .underlying(&format!("NFO|{}", future.contract.token))
        .on_update(move |_chain: LiveOptionChain, row: ChainRow| {
            let ticks = Arc::clone(&ticks_in);
            async move {
                ticks.observe_parts(&row.token, row.last_price.is_some(), row.updated_at);
            }
        });

    let observed = s.rt.block_on(async {
        stream.start().await.map_err(|err| start_failure(&err))?;
        let chain = match stream.option_chain(Exchange::Nfo, "NIFTY", options).await {
            Ok(chain) => chain,
            Err(err) if support::is_no_contract(&err) => {
                stream.close().await;
                return Err(Stop::Skip(format!(
                    "no NIFTY option contracts for the nearest expiry ({})",
                    err.contract_name()
                )));
            }
            Err(err) => {
                stream.close().await;
                return Err(Stop::Fail(format!("option_chain: {err}")));
            }
        };
        let deadline = Instant::now() + TICK_WAIT;
        while ticks.ticks() < 3 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let strikes = chain.strikes().len();
        let rows = chain.rows();
        let row_shape = rows.first().map_or(Value::Null, |row| {
            let mut shape = Map::new();
            shape.insert("option_type".into(), json!("string"));
            shape.insert("has_last_price".into(), json!(row.last_price.is_some()));
            shape.insert(
                "has_open_interest".into(),
                json!(row.open_interest.is_some()),
            );
            Value::Object(shape)
        });
        let centre_known = chain.centre().is_some();
        chain.close().await;
        stream.close().await;
        Ok((strikes, rows.len(), row_shape, centre_known))
    })?;

    let (strikes, rows, row_shape, centre_known) = observed;
    s.record(
        "live_option_chain",
        data(vec![
            ("ticks", json!(ticks.ticks())),
            ("strikes", json!(strikes)),
            ("rows", json!(rows)),
            ("row", row_shape),
            ("centre_known", json!(centre_known)),
        ]),
    )?;
    if ticks.ticks() == 0 {
        return no_tick(format!(
            "no live tick of the chain within {} s",
            TICK_WAIT.as_secs()
        ));
    }
    if strikes == 0 || strikes > 5 {
        return fail(format!("strikes: {strikes}, want 1 to 5 for count 2"));
    }
    if rows == 0 {
        return fail("a ticking chain has no rows");
    }
    Ok(())
}

// ---- the blocking client ----

/// One blocking `TradeSmart::from_env` and a few reads through it (outside the suite's runtime).
fn blocking_client(s: &mut Suite) -> Case {
    let client = match tradesmart::TradeSmart::from_env(ClientConfig::default()) {
        Ok(client) => client,
        // The async client was built from the same login, so a refusal here is a failure, not a skip.
        Err(err) => return fail(format!("TradeSmart::from_env: {err}")),
    };
    let result = blocking_reads(s, &client);
    client.close();
    result
}

fn blocking_reads(s: &mut Suite, client: &tradesmart::TradeSmart) -> Case {
    let started = Instant::now();
    let details = client
        .profile()
        .map_err(|err| Stop::Fail(format!("blocking profile: {err}")))?;
    let profile_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    s.learn_own_ids(details.raw());
    let limits = client
        .margins()
        .map_err(|err| Stop::Fail(format!("blocking margins: {err}")))?;
    let found = client
        .search_instruments(EQUITY_SYMBOLS[0])
        .map_err(|err| Stop::Fail(format!("blocking search_instruments: {err}")))?;
    let profile_shape = recorder::shape_of_object(details.raw(), &s.own);
    let margins_shape = recorder::shape_of_object(limits.raw(), &s.own);
    s.record(
        "blocking_client",
        data(vec![
            ("profile_ms", json!(profile_ms)),
            ("profile", profile_shape),
            ("margins", margins_shape),
            ("matches", json!(found.len())),
        ]),
    )
}

// ---- the run ----

type CaseFn = fn(&mut Suite) -> Case;

/// Every case in order. The account-id learning `profile` runs first so later records can tell the run's own ids.
const CASES: &[(&str, CaseFn)] = &[
    ("profile", profile),
    ("margins", margins),
    ("positions", positions),
    ("holdings", holdings),
    ("orders", orders),
    ("trades", trades),
    ("pending_gtts", pending_gtts),
    ("triggered_gtts", triggered_gtts),
    ("gtt_alert_types", gtt_alert_types),
    ("order_history", order_history),
    ("quote_and_security_info", quote_and_security_info),
    ("historical_data", historical_data),
    ("daily_history", daily_history),
    ("order_margin", order_margin),
    ("script_master", script_master),
    ("option_chain", option_chain),
    ("option_greeks", option_greeks),
    ("option_greeks_mcx", option_greeks_mcx),
    ("option_chain_snapshot", option_chain_snapshot),
    ("option_chain_snapshot_mcx", option_chain_snapshot_mcx),
    ("buildup", buildup),
    ("buildup_mcx", buildup_mcx),
    (
        "touchline_through_handler_and_messages",
        touchline_through_handler_and_messages,
    ),
    ("live_option_chain", live_option_chain),
    ("blocking_client", blocking_client),
];

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    if let Some(why) = support::opt_in_refusal(|key| std::env::var(key).ok()) {
        println!("live suite not run: {why}");
        return 0;
    }
    let _lock = match lock::take(&std::env::temp_dir()) {
        Ok(guard) => guard,
        Err(why) => {
            eprintln!("live suite refused: {why}");
            return 2;
        }
    };
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("live suite: cannot start the runtime: {err}");
            return 1;
        }
    };
    // The client is built from the environment and the saved login. An opted-in run is attended and must log in
    // first, so a client that cannot be built (an expired login or no token for TRADESMART_CLIENT_ID included) ends
    // the run with a non-zero exit and the reason; no case runs.
    let built = rt.block_on(async { AsyncTradeSmart::from_env(ClientConfig::default()) });
    let client = match built {
        Ok(client) => client,
        Err(err) => {
            let hint = if support::is_no_login(&err) {
                " (no usable login: log in first)"
            } else {
                ""
            };
            eprintln!("live suite: building the client failed{hint}: {err}");
            return 1;
        }
    };
    let mut suite = Suite {
        rt,
        client,
        own: Vec::new(),
        equity: None,
        nifty: None,
        mcx: None,
    };

    let mut summary = support::Summary::default();
    for (name, case) in CASES {
        println!("RUN  {name}");
        match catch_unwind(AssertUnwindSafe(|| case(&mut suite))) {
            Ok(Ok(())) => {
                summary.pass();
                println!("ok   {name}");
            }
            Ok(Err(Stop::Skip(reason))) => {
                summary.skip();
                println!("SKIP: {name}: {reason}");
            }
            Ok(Err(Stop::NoTick(reason))) => {
                if support::in_market_hours(Ist::now()) {
                    summary.market_skip();
                    println!("SKIP (market hours, no tick): {name}: {reason}");
                } else {
                    summary.skip();
                    println!("SKIP: {name}: {reason} (market closed)");
                }
            }
            Ok(Err(Stop::Fail(message))) => {
                summary.fail();
                println!("FAIL: {name}: {message}");
            }
            Err(_) => {
                summary.fail();
                println!("FAIL: {name}: the case panicked");
            }
        }
    }
    let client = suite.client.clone();
    suite.rt.block_on(client.close());
    println!("{}", summary.line());
    match summary.verdict() {
        Ok(()) => 0,
        Err(why) => {
            println!("live suite: not clean: {why}");
            1
        }
    }
}
