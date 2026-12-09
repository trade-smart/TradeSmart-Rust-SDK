//! `option_greeks`, `option_chain_snapshot` and `buildup` (contract §10.7, §11.3, §11.4) over an in-memory transport
//! that answers by endpoint and token, with a synthetic NFO script master and the client's clock pinned: the order of
//! the checks (nothing read or sent before them), the requests each method sends, Python's values for the same inputs,
//! the contract-specific quote failures, cancellation, and the blocking client's equal results.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use chrono::{DateTime, FixedOffset, TimeZone};
use futures_util::future::BoxFuture;
use http::HeaderMap;
use rust_decimal::Decimal;
use tokio::sync::Notify;

use super::{AsyncTradeSmart, ClientOptions, OptionGreeksOptions};
use crate::analytics::PcrBy;
use crate::config::ClientConfig;
use crate::error::Error;
use crate::greeks::OptionGreeks;
use crate::instruments::download::Fetch;
use crate::models::{Buildup, Exchange};
use crate::net::failure::TransportFailure;
use crate::net::pool::SendOptions;
use crate::net::transport::{PreparedRequest, RawResponse, Transport};
use crate::price::Price;
use crate::testsupport::memory_transport::MemReply;
use crate::testsupport::script_master::zip_of;
use crate::testsupport::{assert_no_task_leak, spec_path, test_env};
use crate::time_input::IST;

/// The synthetic NFO script master: two NIFTY futures and options of three expiries (the rows of the Python client
/// tests), plus an option that expired before [`now`].
const NFO_TEXT: &str = "Exchange,Token,LotSize,Symbol,TradingSymbol,Expiry,Instrument,OptionType,StrikePrice,TickSize,\n\
    NFO,1001,75,NIFTY,NIFTY26NOV26F,26-NOV-2026,FUTIDX,XX,-1,0.05,\n\
    NFO,1002,75,NIFTY,NIFTY31DEC26F,31-DEC-2026,FUTIDX,XX,-1,0.05,\n\
    NFO,2001,75,NIFTY,NIFTY26NOV26C24000,26-NOV-2026,OPTIDX,CE,24000,0.05,\n\
    NFO,2002,75,NIFTY,NIFTY26NOV26P24000,26-NOV-2026,OPTIDX,PE,24000,0.05,\n\
    NFO,2003,75,NIFTY,NIFTY19NOV26C24000,19-NOV-2026,OPTIDX,CE,24000,0.05,\n\
    NFO,2004,75,NIFTY,NIFTY05NOV26C24000,05-NOV-2026,OPTIDX,CE,24000,0.05,\n";

/// The client's clock in these tests (the Python client tests' `NOW`).
fn now() -> DateTime<FixedOffset> {
    IST.with_ymd_and_hms(2026, 11, 12, 10, 0, 0).unwrap()
}

fn fixture(name: &str) -> String {
    std::fs::read_to_string(spec_path(&format!("test-fixtures/{name}"))).unwrap()
}

// ---- the answers ----

const NOT_OK: &str = r#"{"stat":"Not_Ok","emsg":"Error Occurred : 5 \"no data\""}"#;

fn not_ok() -> MemReply {
    MemReply::ok(NOT_OK)
}

fn not_found() -> MemReply {
    MemReply::status(404, r#"{"stat":"Not_Ok","emsg":"Not Found"}"#)
}

fn unreadable() -> MemReply {
    MemReply::ok("this is not json")
}

fn session_expired() -> MemReply {
    MemReply::ok(r#"{"stat":"Not_Ok","emsg":"Session Expired :  Invalid Session Key"}"#)
}

fn too_many() -> MemReply {
    MemReply::status(429, r#"{"stat":"Not_Ok","emsg":"Too many requests"}"#)
}

fn server_failed() -> MemReply {
    MemReply::status(500, r#"{"stat":"Not_Ok","emsg":"Internal error"}"#)
}

fn connection_lost() -> MemReply {
    MemReply::failure("connection_reset")
}

/// A `GetQuotes` answer for `token` with the last price `lp` (`None` leaves `lp` out).
fn lp_quote(token: &str, lp: Option<&str>) -> MemReply {
    let lp = lp.map_or(String::new(), |lp| format!(r#","lp":"{lp}""#));
    MemReply::ok(&format!(
        r#"{{"stat":"Ok","exch":"NFO","token":"{token}"{lp}}}"#
    ))
}

/// A `GetQuotes` answer with `lp`, `oi`, `v` and `c`.
fn chain_quote(token: &str, lp: &str, oi: &str, v: &str, c: &str) -> MemReply {
    MemReply::ok(&format!(
        r#"{{"stat":"Ok","exch":"NFO","token":"{token}","lp":"{lp}","oi":"{oi}","v":"{v}","c":"{c}"}}"#
    ))
}

// ---- the transport ----

/// Answers `GetQuotes` by token (a quote without `lp` for a token not listed), `GetOptionChain` and `TPSeries` with
/// their scripted answer; records `<Endpoint>` (`GetQuotes <token>`) and the body of each request, and the most
/// requests it held at once. A [`MemReply::Hold`] is handed off, signals [`Server::held`] and never answers.
#[derive(Default)]
struct Server {
    quotes: HashMap<String, MemReply>,
    chain: Option<MemReply>,
    series: Option<MemReply>,
    seen: Mutex<Vec<String>>,
    bodies: Mutex<Vec<String>>,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    held: Notify,
}

impl Server {
    fn quotes(quotes: &[(&str, MemReply)]) -> Self {
        Self {
            quotes: quotes
                .iter()
                .map(|(token, reply)| ((*token).to_owned(), reply.clone()))
                .collect(),
            ..Self::default()
        }
    }

    fn with_chain(mut self, chain: MemReply) -> Self {
        self.chain = Some(chain);
        self
    }

    fn with_series(mut self, series: MemReply) -> Self {
        self.series = Some(series);
        self
    }

    fn requests(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }

    /// The `"key":"value"` text of `key` in the `n`-th request's body.
    fn field(&self, n: usize, key: &str) -> Option<String> {
        field(&self.bodies.lock().unwrap()[n], key).map(str::to_owned)
    }
}

/// The `"key":"value"` text of `key` in a `jData=` body.
fn field<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let marker = format!(r#""{key}":""#);
    let start = body.find(&marker)? + marker.len();
    let len = body[start..].find('"')?;
    Some(&body[start..start + len])
}

/// Counts a request in flight until dropped.
struct InFlight<'a>(&'a AtomicUsize);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Transport for Server {
    fn send(
        &self,
        req: PreparedRequest,
        mut opts: SendOptions,
    ) -> BoxFuture<'_, Result<RawResponse, TransportFailure>> {
        Box::pin(async move {
            let body = String::from_utf8(req.body.to_vec()).unwrap();
            let endpoint = req.url.path().rsplit('/').next().unwrap().to_owned();
            let (line, reply) = match endpoint.as_str() {
                "GetQuotes" => {
                    let token = field(&body, "token").unwrap_or_default().to_owned();
                    let reply = self
                        .quotes
                        .get(&token)
                        .cloned()
                        .unwrap_or_else(|| lp_quote(&token, None));
                    (format!("GetQuotes {token}"), reply)
                }
                "GetOptionChain" => (endpoint.clone(), self.chain.clone().unwrap()),
                "TPSeries" => (endpoint.clone(), self.series.clone().unwrap()),
                other => panic!("unexpected endpoint {other}"),
            };
            self.seen.lock().unwrap().push(line);
            self.bodies.lock().unwrap().push(body);
            let held = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(held, Ordering::SeqCst);
            let _guard = InFlight(&self.in_flight);
            // Lets any other request the client might send meanwhile reach the transport.
            tokio::task::yield_now().await;
            let hand_off = |opts: &mut SendOptions| {
                if let Some(hook) = opts.on_handed_off.take() {
                    hook();
                }
            };
            match reply {
                MemReply::Response { status, body, .. } => {
                    hand_off(&mut opts);
                    Ok(RawResponse {
                        status,
                        headers: HeaderMap::new(),
                        body,
                    })
                }
                MemReply::Failure(failure) => {
                    if failure.sent() {
                        hand_off(&mut opts);
                    }
                    Err(failure)
                }
                MemReply::Hold => {
                    hand_off(&mut opts);
                    self.held.notify_one();
                    std::future::pending().await
                }
                other => panic!("no such answer here: {other:?}"),
            }
        })
    }

    fn close(&self) {}
}

/// Answers every script-master download with the synthetic NFO zip, counting the downloads.
struct ZipFetch(AtomicUsize);

impl Fetch for ZipFetch {
    fn fetch(
        &self,
        _: String,
        _: HeaderMap,
    ) -> BoxFuture<'static, Result<RawResponse, TransportFailure>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        let body = zip_of(&[("NFO_symbols.txt", NFO_TEXT.as_bytes())]);
        Box::pin(async move {
            Ok(RawResponse {
                status: 200,
                headers: HeaderMap::new(),
                body: Bytes::from(body),
            })
        })
    }
}

struct Setup {
    client: AsyncTradeSmart,
    server: Arc<Server>,
    fetch: Arc<ZipFetch>,
}

impl Setup {
    fn downloads(&self) -> usize {
        self.fetch.0.load(Ordering::SeqCst)
    }
}

/// A client over `server`: no read retries (each request is counted once), the script master answered in memory and
/// the clock at [`now`].
fn setup(server: Server) -> Setup {
    let server = Arc::new(server);
    let config = ClientConfig {
        base_url: "http://127.0.0.1:1/api".to_owned(),
        max_retries: 0,
        ..ClientConfig::default()
    };
    let options = ClientOptions::default()
        .config(config)
        .access_token("synthetic-token-0001");
    let client =
        AsyncTradeSmart::with_deps("SYNTH01", options, server.clone(), Arc::new(test_env()))
            .unwrap();
    let fetch = Arc::new(ZipFetch(AtomicUsize::new(0)));
    client.scripts().set_fetch(fetch.clone());
    client.scripts().set_clock(Arc::new(|| now().to_utc()));
    Setup {
        client,
        server,
        fetch,
    }
}

// ---- option_greeks (§10.7) ----

const OPTION: &str = "NIFTY26NOV26C24000";

#[tokio::test]
async fn invalid_inputs_are_refused_before_anything_is_read_or_sent() {
    let nan_price = || Price::from_f64(f64::NAN);
    let cases: Vec<(&str, OptionGreeksOptions, &str)> = vec![
        (
            "NaN rate",
            OptionGreeksOptions::default().rate(f64::NAN),
            "rate must be a finite number, got nan",
        ),
        (
            "infinite dividend yield",
            OptionGreeksOptions::default().dividend_yield(f64::INFINITY),
            "dividend_yield must be a finite number, got inf",
        ),
        (
            "negative infinite rate",
            OptionGreeksOptions::default().rate(f64::NEG_INFINITY),
            "rate must be a finite number, got -inf",
        ),
        (
            "the rate before the prices",
            OptionGreeksOptions::default()
                .rate(f64::NAN)
                .option_price(Price::text("abc")),
            "rate must be a finite number",
        ),
        (
            "option price text",
            OptionGreeksOptions::default().option_price(Price::text("abc")),
            "option_price must be a finite number",
        ),
        (
            "underlying price text",
            OptionGreeksOptions::default().underlying_price(Price::text("1,0")),
            "underlying_price must be a finite number",
        ),
        (
            "spot price text",
            OptionGreeksOptions::default().spot_price(Price::text("NaN")),
            "spot_price must be a finite number",
        ),
        (
            "an exponent out of the grammar",
            OptionGreeksOptions::default().option_price(Price::text("1e2000")),
            "option_price must be a finite number",
        ),
        (
            "the prices before both prices",
            OptionGreeksOptions::default()
                .spot_price(24050)
                .underlying_price(Price::text("x")),
            "underlying_price",
        ),
        (
            "spot and underlying",
            OptionGreeksOptions::default()
                .spot_price(24050)
                .underlying_price(24100),
            "pass spot_price (Black-Scholes-Merton) or underlying_price (Black-76), not both",
        ),
        (
            "spot and a NaN underlying",
            OptionGreeksOptions::default()
                .spot_price(24050)
                .underlying_price(nan_price()),
            "not both",
        ),
        (
            "expiry time 25:00",
            OptionGreeksOptions::default().expiry_time("25:00"),
            "expiry_time must be HH:MM or HH:MM:SS (a time of day in IST)",
        ),
        (
            "expiry time 9:15",
            OptionGreeksOptions::default().expiry_time("9:15"),
            "expiry_time",
        ),
        (
            "expiry time 14:60",
            OptionGreeksOptions::default().expiry_time("14:60"),
            "expiry_time",
        ),
        (
            "expiry time 14:00:60",
            OptionGreeksOptions::default().expiry_time("14:00:60"),
            "expiry_time",
        ),
        (
            "blank expiry time",
            OptionGreeksOptions::default().expiry_time(""),
            "expiry_time",
        ),
        (
            "the prices before the expiry time",
            OptionGreeksOptions::default()
                .expiry_time("25:00")
                .spot_price(Price::text("?")),
            "spot_price",
        ),
    ];
    for (name, options, want) in cases {
        let s = setup(Server::default());
        let err = s
            .client
            .option_greeks(Exchange::Nfo, OPTION, options)
            .await
            .unwrap_err();
        assert!(err.is_value(), "{name}: {err:?}");
        assert!(err.to_string().contains(want), "{name}: {err}");
        assert!(s.server.requests().is_empty(), "{name}");
        assert_eq!(s.downloads(), 0, "{name}: the script master was read");
    }
}

#[tokio::test]
async fn an_unknown_exchange_is_refused_on_exch_before_anything_is_read() {
    let s = setup(Server::default());
    let err = s
        .client
        .option_greeks(
            Exchange::Unknown("XYZ".into()),
            OPTION,
            OptionGreeksOptions::default(),
        )
        .await
        .unwrap_err();
    let Error::RequestValidation(refused) = &err else {
        panic!("{err:?}");
    };
    assert_eq!(refused.errors[0].loc, vec!["exch".to_owned()]);
    assert!(s.server.requests().is_empty());
    assert_eq!(s.downloads(), 0);
}

#[tokio::test]
async fn a_price_refusal_never_holds_the_price() {
    let s = setup(Server::default());
    let err = s
        .client
        .option_greeks(
            Exchange::Nfo,
            OPTION,
            OptionGreeksOptions::default().option_price(Price::text("123.4x")),
        )
        .await
        .unwrap_err();
    assert!(!err.to_string().contains("123.4x"), "{err}");
    assert!(!format!("{err:?}").contains("123.4x"), "{err:?}");
}

/// The result Python's `option_greeks()` gives for one case (the Python client tests' rows and clock; floats printed
/// with `repr`).
struct Python {
    price: Option<f64>,
    iv: Option<f64>,
    delta: Option<f64>,
    gamma: Option<f64>,
    theta: Option<f64>,
    vega: Option<f64>,
    rho: Option<f64>,
    status: &'static str,
    years: f64,
    option_tsym: &'static str,
    option_price: Option<f64>,
    underlying_tsym: Option<&'static str>,
    underlying_price: Option<f64>,
    forward: Option<f64>,
    same_expiry: Option<bool>,
    model: &'static str,
    rate: f64,
    dividend_yield: f64,
    expiry: &'static str,
}

/// Two optional floats agree within a relative 1e-9 (an absolute 1e-12 near zero).
fn same(got: Option<f64>, want: Option<f64>) -> bool {
    match (got, want) {
        (Some(g), Some(w)) => (g - w).abs() <= f64::max(1e-12, 1e-9 * w.abs()),
        (None, None) => true,
        _ => false,
    }
}

fn check_python(name: &str, g: &OptionGreeks, want: &Python) {
    let floats = [
        ("price", g.price, want.price),
        ("iv", g.iv, want.iv),
        ("delta", g.delta, want.delta),
        ("gamma", g.gamma, want.gamma),
        ("theta", g.theta, want.theta),
        ("vega", g.vega, want.vega),
        ("rho", g.rho, want.rho),
        ("years_to_expiry", Some(g.years_to_expiry), Some(want.years)),
        ("option_price", g.option_price, want.option_price),
        (
            "underlying_price",
            g.underlying_price,
            want.underlying_price,
        ),
        ("forward", g.forward, want.forward),
        ("rate", Some(g.rate), Some(want.rate)),
        (
            "dividend_yield",
            Some(g.dividend_yield),
            Some(want.dividend_yield),
        ),
    ];
    for (field, got, wanted) in floats {
        assert!(
            same(got, wanted),
            "{name}: {field} = {got:?}, want {wanted:?}"
        );
    }
    assert_eq!(g.status, want.status, "{name}");
    assert_eq!(g.model, want.model, "{name}");
    assert_eq!(g.option_tradingsymbol, want.option_tsym, "{name}");
    assert_eq!(
        g.underlying_tradingsymbol.as_deref(),
        want.underlying_tsym,
        "{name}"
    );
    assert_eq!(g.same_expiry_future, want.same_expiry, "{name}");
    assert_eq!(g.expiry.to_rfc3339(), want.expiry, "{name}");
    assert_eq!(g.expiry.offset(), &IST, "{name}");
    assert_eq!(
        g.calculated_at.to_rfc3339(),
        "2026-11-12T10:00:00+05:30",
        "{name}"
    );
}

/// The quote answers of a case, by token.
type Quotes = Vec<(&'static str, MemReply)>;

/// One `option_greeks` case: its name, the trading symbol, the quote answers, the options and the requests it sends.
type Case = (
    &'static str,
    &'static str,
    Quotes,
    OptionGreeksOptions,
    Vec<&'static str>,
);

/// A [`Case`] with Python's result.
type PythonCase = (
    &'static str,
    &'static str,
    Quotes,
    OptionGreeksOptions,
    Vec<&'static str>,
    Python,
);

#[tokio::test]
async fn the_values_are_pythons_for_the_same_inputs() {
    let cases: Vec<PythonCase> = vec![
        (
            "black76 on a same-expiry future",
            OPTION,
            vec![
                ("1001", lp_quote("1001", Some("24100"))),
                ("2001", lp_quote("2001", Some("300"))),
            ],
            OptionGreeksOptions::default(),
            vec!["GetQuotes 1001", "GetQuotes 2001"],
            Python {
                price: Some(300.0),
                iv: Some(0.130_681_273_497_106_62),
                delta: Some(0.567_646_920_726_787_1),
                gamma: Some(0.000_630_315_093_866_855_7),
                theta: Some(-8.510_949_813_192_214),
                vega: Some(18.650_554_663_045_902),
                rho: Some(-0.116_952_054_794_519_84),
                status: "ok",
                years: 0.038_984_018_264_840_18,
                option_tsym: "NIFTY26NOV26C24000",
                option_price: Some(300.0),
                underlying_tsym: Some("NIFTY26NOV26F"),
                underlying_price: Some(24100.0),
                forward: Some(24100.0),
                same_expiry: Some(true),
                model: "black76",
                rate: 0.065,
                dividend_yield: 0.0,
                expiry: "2026-11-26T15:30:00+05:30",
            },
        ),
        (
            "black76 carried from a later future",
            "nifty19nov26c24000 ",
            vec![
                ("1001", lp_quote("1001", Some("24100"))),
                ("2003", lp_quote("2003", Some("180"))),
            ],
            OptionGreeksOptions::default()
                .rate(0.07)
                .dividend_yield(0.01),
            vec!["GetQuotes 1001", "GetQuotes 2003"],
            Python {
                price: Some(180.0),
                iv: Some(0.104_612_007_871_478_65),
                delta: Some(0.582_993_162_434_448_5),
                gamma: Some(0.001_099_223_563_775_144_7),
                theta: Some(-9.514_544_639_435_33),
                vega: Some(13.197_678_766_523_175),
                rho: Some(-0.035_650_684_931_506_49),
                status: "ok",
                years: 0.019_805_936_073_059_36,
                option_tsym: "NIFTY19NOV26C24000",
                option_price: Some(180.0),
                underlying_tsym: Some("NIFTY26NOV26F"),
                underlying_price: Some(24100.0),
                forward: Some(24_072.284_442_146_203),
                same_expiry: Some(false),
                model: "black76",
                rate: 0.07,
                dividend_yield: 0.01,
                expiry: "2026-11-19T15:30:00+05:30",
            },
        ),
        (
            "bsm on a given spot",
            OPTION,
            vec![("2001", lp_quote("2001", Some("300")))],
            OptionGreeksOptions::default()
                .dividend_yield(0.02)
                .spot_price(Decimal::from(24050)),
            vec!["GetQuotes 2001"],
            Python {
                price: Some(300.0),
                iv: Some(0.133_032_061_458_660_84),
                delta: Some(0.562_787_468_866_598_7),
                gamma: Some(0.000_623_098_028_930_251_6),
                theta: Some(-10.352_560_083_227_29),
                vega: Some(18.690_867_623_634_73),
                rho: Some(5.159_549_875_412_717),
                status: "ok",
                years: 0.038_984_018_264_840_18,
                option_tsym: "NIFTY26NOV26C24000",
                option_price: Some(300.0),
                underlying_tsym: None,
                underlying_price: Some(24050.0),
                forward: None,
                same_expiry: None,
                model: "bsm",
                rate: 0.065,
                dividend_yield: 0.02,
                expiry: "2026-11-26T15:30:00+05:30",
            },
        ),
        (
            "expired: the option is not quoted",
            "NIFTY05NOV26C24000",
            vec![
                ("1001", lp_quote("1001", Some("24100"))),
                ("2004", lp_quote("2004", Some("5"))),
            ],
            OptionGreeksOptions::default(),
            vec!["GetQuotes 1001"],
            Python {
                price: Some(10.040_918_742_433_86),
                iv: None,
                delta: Some(1.0),
                gamma: Some(0.0),
                theta: Some(0.0),
                vega: Some(0.0),
                rho: Some(0.0),
                status: "expired",
                years: -0.018_550_228_310_502_282,
                option_tsym: "NIFTY05NOV26C24000",
                option_price: None,
                underlying_tsym: Some("NIFTY26NOV26F"),
                underlying_price: Some(24100.0),
                forward: Some(24_010.040_918_742_434),
                same_expiry: Some(false),
                model: "black76",
                rate: 0.065,
                dividend_yield: 0.0,
                expiry: "2026-11-05T15:30:00+05:30",
            },
        ),
        (
            "every price given and an expiry time: nothing quoted",
            "NIFTY26NOV26P24000",
            vec![],
            OptionGreeksOptions::default()
                .option_price(Price::text(" 210.50 "))
                .underlying_price(Price::from_f64(24100.5))
                .expiry_time("14:00"),
            vec![],
            Python {
                price: Some(210.5),
                iv: Some(0.136_587_339_683_263_45),
                delta: Some(-0.431_906_990_188_463_1),
                gamma: Some(0.000_604_932_829_655_044_3),
                theta: Some(-8.942_119_923_087_198),
                vega: Some(18.627_068_727_570_506),
                rho: Some(-0.081_700_913_242_009_84),
                status: "ok",
                years: 0.038_812_785_388_127_85,
                option_tsym: "NIFTY26NOV26P24000",
                option_price: Some(210.5),
                underlying_tsym: None,
                underlying_price: Some(24100.5),
                forward: Some(24100.5),
                same_expiry: None,
                model: "black76",
                rate: 0.065,
                dividend_yield: 0.0,
                expiry: "2026-11-26T14:00:00+05:30",
            },
        ),
    ];
    for (name, tsym, quotes, options, requests, want) in cases {
        let s = setup(Server::quotes(&quotes));
        let g = s
            .client
            .option_greeks(Exchange::Nfo, tsym, options)
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        check_python(name, &g, &want);
        assert_eq!(s.server.requests(), requests, "{name}");
        assert_eq!(s.downloads(), 1, "{name}");
    }
}

#[tokio::test]
async fn a_given_option_price_skips_the_option_quote() {
    let s = setup(Server::quotes(&[("1001", lp_quote("1001", Some("24100")))]));
    let g = s
        .client
        .option_greeks(
            Exchange::Nfo,
            OPTION,
            OptionGreeksOptions::default()
                .option_price(300)
                .expiry_time("15:30:00"),
        )
        .await
        .unwrap();
    assert!(same(g.iv, Some(0.130_681_273_497_106_62)), "{:?}", g.iv);
    assert_eq!(g.same_expiry_future, Some(true));
    assert_eq!(s.server.requests(), ["GetQuotes 1001"]);
    assert_eq!(s.server.field(0, "exch").as_deref(), Some("NFO"));
    assert_eq!(s.server.field(0, "token").as_deref(), Some("1001"));
}

#[tokio::test]
async fn without_a_usable_price_the_status_is_no_price() {
    let future = || ("1001", lp_quote("1001", Some("24100")));
    let cases: Vec<Case> = vec![
        (
            "a NaN option price",
            OPTION,
            vec![future()],
            OptionGreeksOptions::default().option_price(Price::from_f64(f64::NAN)),
            vec!["GetQuotes 1001"],
        ),
        (
            "an option price beyond f64",
            OPTION,
            vec![future()],
            OptionGreeksOptions::default().option_price(Price::text("1e400")),
            vec!["GetQuotes 1001"],
        ),
        (
            "an infinite underlying price",
            OPTION,
            vec![],
            OptionGreeksOptions::default()
                .underlying_price(Price::from_f64(f64::INFINITY))
                .option_price(300),
            vec![],
        ),
        (
            "a quote without lp",
            OPTION,
            vec![future(), ("2001", lp_quote("2001", None))],
            OptionGreeksOptions::default(),
            vec!["GetQuotes 1001", "GetQuotes 2001"],
        ),
        (
            "an expired option whose future is refused",
            "NIFTY05NOV26C24000",
            vec![("1001", not_ok())],
            OptionGreeksOptions::default(),
            vec!["GetQuotes 1001"],
        ),
        (
            "an expired option whose future is not found",
            "NIFTY05NOV26C24000",
            vec![("1001", not_found())],
            OptionGreeksOptions::default(),
            vec!["GetQuotes 1001"],
        ),
        (
            "an expired option whose future quote is unreadable",
            "NIFTY05NOV26C24000",
            vec![("1001", unreadable())],
            OptionGreeksOptions::default(),
            vec!["GetQuotes 1001"],
        ),
        (
            "a carried forward that overflows a float",
            "NIFTY19NOV26C24000",
            vec![
                (
                    "1001",
                    lp_quote("1001", Some("70000000000000000000000000000")),
                ),
                ("2003", lp_quote("2003", Some("180"))),
            ],
            OptionGreeksOptions::default().rate(-36000.0),
            vec!["GetQuotes 1001", "GetQuotes 2003"],
        ),
    ];
    for (name, tsym, quotes, options, requests) in cases {
        let s = setup(Server::quotes(&quotes));
        let g = s
            .client
            .option_greeks(Exchange::Nfo, tsym, options)
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(g.status, "no_price", "{name}");
        assert_eq!((g.price, g.iv, g.delta), (None, None, None), "{name}");
        assert_eq!(s.server.requests(), requests, "{name}");
    }
}

#[tokio::test]
async fn a_nan_option_price_is_reported_as_none_and_an_overflowing_forward_as_none() {
    let s = setup(Server::quotes(&[("1001", lp_quote("1001", Some("24100")))]));
    let g = s
        .client
        .option_greeks(
            Exchange::Nfo,
            OPTION,
            OptionGreeksOptions::default().option_price(Price::from_f64(f64::NAN)),
        )
        .await
        .unwrap();
    assert_eq!(g.option_price, None);
    assert_eq!(g.underlying_price, Some(24100.0));

    let s = setup(Server::quotes(&[
        (
            "1001",
            lp_quote("1001", Some("70000000000000000000000000000")),
        ),
        ("2003", lp_quote("2003", Some("180"))),
    ]));
    let g = s
        .client
        .option_greeks(
            Exchange::Nfo,
            "NIFTY19NOV26C24000",
            OptionGreeksOptions::default().rate(-36000.0),
        )
        .await
        .unwrap();
    assert_eq!(g.forward, None);
    assert_eq!(g.underlying_price, Some(7e28));
    assert_eq!(g.same_expiry_future, Some(false));
}

/// An underlying-to-strike ratio that underflows to 0 is accepted (Python raises "math domain error"): no panic, and
/// every float of the result is finite or `None`.
#[tokio::test]
async fn an_underflowing_moneyness_is_safe() {
    let s = setup(Server::default());
    let g = s
        .client
        .option_greeks(
            Exchange::Nfo,
            OPTION,
            OptionGreeksOptions::default()
                .underlying_price(Price::text("1e-320"))
                .option_price(300),
        )
        .await
        .unwrap();
    for value in [
        g.price,
        g.iv,
        g.delta,
        g.gamma,
        g.theta,
        g.vega,
        g.rho,
        g.option_price,
        g.underlying_price,
        g.forward,
        Some(g.years_to_expiry),
    ]
    .into_iter()
    .flatten()
    {
        assert!(value.is_finite(), "{g:?}");
    }
    assert!(s.server.requests().is_empty());
}

#[tokio::test]
async fn quote_failures_that_are_returned() {
    // A live option's refused future quote.
    let s = setup(Server::quotes(&[("1001", not_ok())]));
    let err = s
        .client
        .option_greeks(Exchange::Nfo, OPTION, OptionGreeksOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Api(_)), "{err:?}");
    assert_eq!(s.server.requests(), ["GetQuotes 1001"]);

    // An expired option's session error is not contract-specific.
    let s = setup(Server::quotes(&[("1001", session_expired())]));
    let err = s
        .client
        .option_greeks(
            Exchange::Nfo,
            "NIFTY05NOV26C24000",
            OptionGreeksOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(err.is_authentication(), "{err:?}");

    // A refused option quote.
    let s = setup(Server::quotes(&[
        ("1001", lp_quote("1001", Some("24100"))),
        ("2001", not_ok()),
    ]));
    let err = s
        .client
        .option_greeks(Exchange::Nfo, OPTION, OptionGreeksOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Api(_)), "{err:?}");
    assert_eq!(s.server.requests(), ["GetQuotes 1001", "GetQuotes 2001"]);

    // An option not in the script master: read, nothing sent.
    let s = setup(Server::default());
    let err = s
        .client
        .option_greeks(
            Exchange::Nfo,
            "NIFTY26NOV26C99999",
            OptionGreeksOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(err.is_value(), "{err:?}");
    assert!(err.to_string().contains("not found"), "{err}");
    assert!(s.server.requests().is_empty());
    assert_eq!(s.downloads(), 1);
}

#[tokio::test]
async fn an_overflowing_rate_is_refused_after_the_quotes() {
    let quotes = [
        ("1001", lp_quote("1001", Some("24100"))),
        ("2001", lp_quote("2001", Some("300"))),
        ("2003", lp_quote("2003", Some("180"))),
    ];
    for (tsym, want) in [
        (
            "NIFTY19NOV26C24000",
            "rate - dividend_yield is out of range",
        ),
        (OPTION, "rate"),
    ] {
        let s = setup(Server::quotes(&quotes));
        let err = s
            .client
            .option_greeks(
                Exchange::Nfo,
                tsym,
                OptionGreeksOptions::default().rate(-1e6),
            )
            .await
            .unwrap_err();
        assert!(err.is_value(), "{tsym}: {err:?}");
        assert!(err.to_string().contains(want), "{tsym}: {err}");
        assert_eq!(s.server.requests().len(), 2, "{tsym}");
    }
}

#[tokio::test]
async fn the_default_rate_and_yield_are_the_contracts() {
    let s = setup(Server::quotes(&[
        ("1001", lp_quote("1001", Some("24100"))),
        ("2001", lp_quote("2001", Some("300"))),
    ]));
    let g = s
        .client
        .option_greeks(Exchange::Nfo, OPTION, OptionGreeksOptions::default())
        .await
        .unwrap();
    assert_eq!(g.rate, crate::greeks::DEFAULT_RATE);
    assert_eq!(g.dividend_yield, crate::greeks::DEFAULT_DIVIDEND_YIELD);
}

// ---- option_chain_snapshot (§11.4) ----

fn chain_fixture() -> MemReply {
    MemReply::ok(&fixture("option_chain_success.json"))
}

#[tokio::test]
async fn the_snapshot_quotes_each_contract_in_turn() {
    let s = setup(
        Server::quotes(&[
            ("175200", chain_quote("175200", "50", "1000", "10", "45")),
            ("144182", chain_quote("144182", "40", "2000", "20", "35")),
            ("175201", chain_quote("175201", "30", "3000", "30", "25")),
            ("144183", chain_quote("144183", "60", "500", "40", "55")),
        ])
        .with_chain(chain_fixture()),
    );
    let snap = s
        .client
        .option_chain_snapshot(Exchange::Nfo, "TCS30JUN26C2300", 2300, 2)
        .await
        .unwrap();
    assert_eq!(
        s.server.requests(),
        [
            "GetOptionChain",
            "GetQuotes 175200",
            "GetQuotes 144182",
            "GetQuotes 175201",
            "GetQuotes 144183"
        ]
    );
    assert_eq!(s.server.max_in_flight.load(Ordering::SeqCst), 1);
    assert_eq!(s.server.field(0, "cnt").as_deref(), Some("2"));
    assert_eq!(s.server.field(0, "strprc").as_deref(), Some("2300"));
    assert_eq!(
        s.server.field(0, "tsym").as_deref(),
        Some("TCS30JUN26C2300")
    );
    assert_eq!(snap.exchange, "NFO");
    assert_eq!(snap.tradingsymbol, "TCS30JUN26C2300");
    assert_eq!(snap.fetched_at, now());
    assert_eq!(snap.fetched_at.offset(), &IST);
    assert!(snap.missing.is_empty());
    let text = |d: Option<Decimal>| d.map(|d| d.normalize().to_string()).unwrap_or_default();
    let rows: Vec<String> = snap
        .rows
        .iter()
        .map(|r| {
            assert_eq!(
                (r.bid, r.ask, r.previous_open_interest, r.updated_at),
                (None, None, None, None)
            );
            format!(
                "{} {} {} {} {} {} {} {}",
                r.strike.normalize(),
                r.option_type,
                r.tradingsymbol,
                r.token,
                text(r.last_price),
                text(r.open_interest),
                text(r.volume),
                text(r.close)
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            "2280 CE TCS30JUN26C2280 175200 50 1000 10 45",
            "2280 PE TCS30JUN26P2280 175201 30 3000 30 25",
            "2300 CE TCS30JUN26C2300 144182 40 2000 20 35",
            "2300 PE TCS30JUN26P2300 144183 60 500 40 55",
        ]
    );
    let pcr = snap.pcr(PcrBy::OpenInterest).unwrap();
    assert_eq!(pcr.round_dp(4).to_string(), "1.1667");
    assert_eq!(snap.max_pain().unwrap().strike, Decimal::from(2280));
}

#[tokio::test]
async fn contract_specific_failures_and_unusable_contracts_go_to_missing() {
    let chain = r#"{"stat":"Ok","values":[
        {"exch":"NFO","token":"11","tsym":"OPT2300PE","optt":"PE","strprc":"2300.00"},
        {"exch":"NFO","token":"12","tsym":"OPT2300CE","optt":"CE","strprc":"2300.00"},
        {"exch":"NFO","token":"13","tsym":"OPT2320CE","optt":"CE","strprc":"2320.00"},
        {"exch":"NFO","token":"14","tsym":"OPT2340CE","optt":"CE","strprc":"2340.00"},
        {"exch":"NFO","tsym":"NOTOKEN","optt":"CE","strprc":"2360.00"},
        {"exch":"NFO","optt":"XX","strprc":"2380.00"},
        {"exch":"NFO","token":"9","strprc":"2400.00"},
        {"exch":"NFO"},
        {"exch":"NFO","token":"15","tsym":"OPT2280PE","optt":" pe ","strprc":"2280.00"}
    ]}"#;
    let s = setup(
        Server::quotes(&[
            ("11", chain_quote("11", "5", "10", "1", "4")),
            ("12", not_ok()),
            ("13", not_found()),
            ("14", unreadable()),
            ("9", chain_quote("9", "1", "1", "1", "1")),
            ("15", chain_quote("15", "7", "20", "2", "6")),
        ])
        .with_chain(MemReply::ok(chain)),
    );
    let snap = s
        .client
        .option_chain_snapshot(Exchange::Nfo, "OPT2300CE", 2300, 3)
        .await
        .unwrap();
    assert_eq!(
        s.server.requests(),
        [
            "GetOptionChain",
            "GetQuotes 11",
            "GetQuotes 12",
            "GetQuotes 13",
            "GetQuotes 14",
            "GetQuotes 9",
            "GetQuotes 15"
        ]
    );
    assert_eq!(
        snap.missing,
        [
            "OPT2300CE",
            "OPT2320CE",
            "OPT2340CE",
            "NOTOKEN",
            "2380.00 XX",
            "9",
            "? ?"
        ]
    );
    let rows: Vec<String> = snap
        .rows
        .iter()
        .map(|r| format!("{} {}", r.tradingsymbol, r.option_type))
        .collect();
    assert_eq!(rows, ["OPT2280PE PE", "OPT2300PE PE"]);
}

#[tokio::test]
async fn every_other_quote_error_is_returned_and_stops_the_quotes() {
    type Is = fn(&Error) -> bool;
    let cases: [(&str, MemReply, Is); 4] = [
        (
            "session expired",
            session_expired(),
            Error::is_authentication,
        ),
        ("rate limited", too_many(), Error::is_rate_limit),
        ("server error", server_failed(), Error::is_server),
        ("transport", connection_lost(), Error::is_network),
    ];
    for (name, reply, is) in cases {
        let s = setup(
            Server::quotes(&[
                ("175200", chain_quote("175200", "1", "1", "1", "1")),
                ("144182", reply),
            ])
            .with_chain(chain_fixture()),
        );
        let err = s
            .client
            .option_chain_snapshot(Exchange::Nfo, "TCS30JUN26C2300", 2300, 2)
            .await
            .unwrap_err();
        assert!(is(&err), "{name}: {err:?}");
        assert_eq!(
            s.server.requests(),
            ["GetOptionChain", "GetQuotes 175200", "GetQuotes 144182"],
            "{name}"
        );
    }
}

#[tokio::test]
async fn the_chain_calls_own_failure_and_a_bad_count() {
    let s = setup(Server::default().with_chain(MemReply::ok(
        r#"{"stat":"Not_Ok","emsg":"Invalid Trading Symbol"}"#,
    )));
    let err = s
        .client
        .option_chain_snapshot(Exchange::Nfo, "TCS30JUN26C2300", 2300, 2)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Api(_)), "{err:?}");
    assert_eq!(s.server.requests(), ["GetOptionChain"]);

    for count in [0, 51] {
        let s = setup(Server::default());
        let err = s
            .client
            .option_chain_snapshot(Exchange::Nfo, "TCS30JUN26C2300", 2300, count)
            .await
            .unwrap_err();
        let Error::RequestValidation(refused) = &err else {
            panic!("{count}: {err:?}");
        };
        assert_eq!(refused.errors[0].loc, vec!["cnt".to_owned()], "{count}");
        assert!(s.server.requests().is_empty(), "{count}");
    }
}

#[tokio::test]
async fn a_dropped_snapshot_sends_nothing_after_the_quote_in_flight() {
    let handle = tokio::runtime::Handle::current();
    let baseline = handle.metrics().num_alive_tasks();
    let s = setup(Server::quotes(&[("175201", MemReply::Hold)]).with_chain(chain_fixture()));
    {
        let call = s
            .client
            .option_chain_snapshot(Exchange::Nfo, "TCS30JUN26C2300", 2300, 2);
        tokio::select! {
            r = call => panic!("the snapshot ended: {r:?}"),
            () = s.server.held.notified() => {}
        }
    }
    // Give any stray task the chance to send.
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        s.server.requests(),
        [
            "GetOptionChain",
            "GetQuotes 175200",
            "GetQuotes 144182",
            "GetQuotes 175201"
        ]
    );
    assert_eq!(s.server.in_flight.load(Ordering::SeqCst), 0);
    s.client.close().await;
    drop(s);
    assert_no_task_leak(&handle, baseline).await;
}

// ---- buildup (§11.3) ----

#[tokio::test]
async fn buildup_reads_one_quote_and_todays_one_minute_candles() {
    let s = setup(
        Server::quotes(&[("11536", MemReply::ok(&fixture("get_quotes_success.json")))])
            .with_series(MemReply::ok(&fixture("tpseries_success.json"))),
    );
    let b = s.client.buildup(Exchange::Nse, "11536").await.unwrap();
    assert_eq!(s.server.requests(), ["GetQuotes 11536", "TPSeries"]);
    let midnight = IST.with_ymd_and_hms(2026, 11, 12, 0, 0, 0).unwrap();
    assert_eq!(s.server.field(1, "exch").as_deref(), Some("NSE"));
    assert_eq!(s.server.field(1, "token").as_deref(), Some("11536"));
    assert_eq!(s.server.field(1, "intrv").as_deref(), Some("1"));
    assert_eq!(
        s.server.field(1, "st"),
        Some(midnight.timestamp().to_string())
    );
    assert_eq!(s.server.field(1, "et"), Some(now().timestamp().to_string()));
    assert_eq!(b.basis, "since_open");
    assert_eq!(b.state, Buildup::Neutral);
    assert_eq!(b.price_change, Some(Decimal::from(-26)));
    assert_eq!(b.oi_change, Some(Decimal::ZERO));
}

#[tokio::test]
async fn buildup_states_and_missing_parts() {
    let series = |intois: &[&str]| {
        let items: Vec<String> = intois
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let oi = if v.is_empty() {
                    String::new()
                } else {
                    format!(r#","intoi":"{v}""#)
                };
                format!(r#"{{"stat":"Ok","time":"12-11-2026 09:1{i}:00","intc":"10"{oi}}}"#)
            })
            .collect();
        MemReply::ok(&format!("[{}]", items.join(",")))
    };
    let lp_close = |lp: &str, c: &str| {
        MemReply::ok(&format!(
            r#"{{"stat":"Ok","exch":"NFO","token":"1","lp":"{lp}","c":"{c}"}}"#
        ))
    };
    let cases = [
        (
            "short buildup",
            lp_close("99.5", "100"),
            series(&["1500", "", "-200"]),
            Buildup::ShortBuildup,
            Some("-0.5"),
            Some("1300"),
        ),
        (
            "long buildup",
            lp_close("101", "100"),
            series(&["5"]),
            Buildup::LongBuildup,
            Some("1"),
            Some("5"),
        ),
        (
            "no intoi",
            lp_close("101", "100"),
            series(&["", ""]),
            Buildup::Neutral,
            Some("1"),
            None,
        ),
        (
            "no close",
            lp_quote("1", Some("101")),
            series(&["5"]),
            Buildup::Neutral,
            None,
            Some("5"),
        ),
        (
            "no candles",
            lp_close("101", "100"),
            MemReply::ok(NOT_OK),
            Buildup::Neutral,
            Some("1"),
            None,
        ),
    ];
    for (name, quote, candles, state, price, oi) in cases {
        let s = setup(Server::quotes(&[("1", quote)]).with_series(candles));
        let b = s.client.buildup(Exchange::Nfo, "1").await.unwrap();
        let text = |d: Option<Decimal>| d.map(|d| d.normalize().to_string());
        assert_eq!(b.state, state, "{name}");
        assert_eq!(text(b.price_change).as_deref(), price, "{name}");
        assert_eq!(text(b.oi_change).as_deref(), oi, "{name}");
    }

    let s = setup(Server::quotes(&[("1", session_expired())]));
    let err = s.client.buildup(Exchange::Nfo, "1").await.unwrap_err();
    assert!(err.is_authentication(), "{err:?}");
    assert_eq!(s.server.requests(), ["GetQuotes 1"]);

    let s = setup(Server::default());
    let err = s
        .client
        .buildup(Exchange::Unknown("XYZ".into()), "1")
        .await
        .unwrap_err();
    assert!(err.is_request_validation(), "{err:?}");
    assert!(s.server.requests().is_empty());
}

// ---- the blocking client ----

/// Each method on [`TradeSmart`](crate::TradeSmart) gives the async method's result over the same answers.
#[cfg(feature = "blocking")]
#[test]
fn the_blocking_client_gives_the_same_results() {
    let server = || {
        Server::quotes(&[
            ("1001", lp_quote("1001", Some("24100"))),
            ("2003", lp_quote("2003", Some("180"))),
            ("175200", chain_quote("175200", "50", "1000", "10", "45")),
            ("175201", not_ok()),
            ("11536", MemReply::ok(&fixture("get_quotes_success.json"))),
        ])
        .with_chain(chain_fixture())
        .with_series(MemReply::ok(&fixture("tpseries_success.json")))
    };
    let options = || {
        OptionGreeksOptions::default()
            .rate(0.07)
            .dividend_yield(0.01)
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let a = setup(server());
    let (greeks, snapshot, buildup) = runtime.block_on(async {
        (
            a.client
                .option_greeks(Exchange::Nfo, "NIFTY19NOV26C24000", options())
                .await
                .unwrap(),
            a.client
                .option_chain_snapshot(Exchange::Nfo, "TCS30JUN26C2300", 2300, 2)
                .await
                .unwrap(),
            a.client.buildup(Exchange::Nse, "11536").await.unwrap(),
        )
    });
    drop(runtime);
    let b = setup(server());
    let blocking = crate::TradeSmart::wrap(b.client.clone()).unwrap();
    assert_eq!(
        blocking
            .option_greeks(Exchange::Nfo, "NIFTY19NOV26C24000", options())
            .unwrap(),
        greeks
    );
    assert_eq!(
        blocking
            .option_chain_snapshot(Exchange::Nfo, "TCS30JUN26C2300", 2300, 2)
            .unwrap(),
        snapshot
    );
    assert_eq!(snapshot.missing, ["TCS30JUN26P2280"]);
    assert_eq!(blocking.buildup(Exchange::Nse, "11536").unwrap(), buildup);
    assert_eq!(b.server.requests(), a.server.requests());
    blocking.close();
}
