//! The blocking client: every read and write through [`TradeSmart`] over a loopback
//! server (one table row per method), the sliced order and the instruments, the rate limit kept across 8 OS threads,
//! calls and drops inside tokio tasks, the runtime thread joined by `close()`, the outcome rule through the SDK's own
//! timeout after the hand-off, and the method-name parity of the two clients in the public API pin.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::future::BoxFuture;
use http::HeaderMap;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Runtime;

use super::TradeSmart;
use super::client::BLOCKING_CALLS;
use crate::client::{
    AsyncTradeSmart, ClientOptions, HistoricalDataOptions, HoldingsOptions, ModifyGttParams,
    ModifyOcoParams, ModifyOrderParams, OcoLeg, OrderMarginParams, PlaceGttParams, PlaceOcoParams,
    PlaceOrderParams, PlaceSlicedOrderParams, RequestOptions,
};
use crate::config::ClientConfig;
use crate::error::Error;
use crate::instruments::download::Fetch;
use crate::instruments::{DownloadInstrumentsOptions, InstrumentsOptions};
use crate::models::{
    Exchange, GttAlertType, GttValidity, OrderType, Product, TransactionType, Validity,
};
use crate::net::failure::{CLOSED_MESSAGE, SdkTimeout, TransportFailure};
use crate::net::transport::RawResponse;
use crate::payload::Payload;
use crate::price::Price;
use crate::secret::Secret;
use crate::testsupport::memory_transport::{MemReply, MemoryTransport};
use crate::testsupport::script_master::zip_of;
use crate::testsupport::{loopback_url, spec_path, test_env};
use crate::time_input::TimeInput;

const ID: &str = "SYNTH01";
const ORDER_ID: &str = "26111000000001";
const GTT_ID: &str = "26111200000010";
const OCO_ID: &str = "26111800000001";
const TOKEN: &str = "synthetic-token-0001";

fn fixture(name: &str) -> String {
    let path = spec_path(&format!("test-fixtures/{name}"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

// ---- a loopback server on a runtime of the test's own ----

/// One request as the server saw it.
#[derive(Debug, Clone)]
struct Seen {
    at: Instant,
    path: String,
    body: String,
}

/// How the server answers.
#[derive(Clone)]
enum Answer {
    /// Each path (`/api/<Endpoint>`) with its body (an unknown path gets an empty body).
    Routes(Arc<HashMap<String, String>>),
    /// Reads the request and never answers.
    Hold,
}

/// A loopback HTTP/1.1 server on its own runtime (the blocking client under test has its own); used from plain
/// threads only, so its runtime is dropped outside any async context.
struct Server {
    _rt: Runtime,
    base: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Server {
    fn start(answer: Answer) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let base = loopback_url(&format!("http://{}", listener.local_addr().unwrap()));
        let seen = Arc::new(Mutex::new(Vec::new()));
        rt.spawn({
            let seen = seen.clone();
            async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(serve(stream, answer.clone(), seen.clone()));
                }
            }
        });
        Self {
            _rt: rt,
            base,
            seen,
        }
    }

    fn routes(routes: &[(&str, String)]) -> Self {
        Self::start(Answer::Routes(Arc::new(
            routes
                .iter()
                .map(|(endpoint, body)| (format!("/api/{endpoint}"), body.clone()))
                .collect(),
        )))
    }

    fn config(&self) -> ClientConfig {
        ClientConfig {
            base_url: format!("{}/api", self.base),
            ..ClientConfig::default()
        }
    }

    fn client_with(&self, options: ClientOptions) -> TradeSmart {
        TradeSmart::new(ID, options.access_token(TOKEN)).unwrap()
    }

    fn client(&self) -> TradeSmart {
        self.client_with(ClientOptions::default().config(self.config()))
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

async fn serve(stream: TcpStream, answer: Answer, seen: Arc<Mutex<Vec<Seen>>>) {
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
        let mut length = 0usize;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).await.unwrap_or(0) == 0 {
                return;
            }
            if header == "\r\n" {
                break;
            }
            if let Some((name, value)) = header.trim_end().split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap();
                }
            }
        }
        let mut body = vec![0u8; length];
        if reader.read_exact(&mut body).await.is_err() {
            return;
        }
        seen.lock().unwrap().push(Seen {
            at: Instant::now(),
            path: path.clone(),
            body: String::from_utf8(body).unwrap(),
        });
        let routes = match &answer {
            Answer::Routes(routes) => routes,
            Answer::Hold => {
                std::future::pending::<()>().await;
                return;
            }
        };
        let body = routes.get(&path).cloned().unwrap_or_default();
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        if reader.get_mut().write_all(reply.as_bytes()).await.is_err() {
            return;
        }
    }
}

// ---- the parameters of the writes ----

fn limit_order() -> PlaceOrderParams {
    PlaceOrderParams::new(
        Exchange::Nse,
        "TESTCO-EQ",
        1,
        TransactionType::Buy,
        Product::Cnc,
        OrderType::Limit,
    )
    .price(Price::text("2000.05"))
    .tag("t-1")
}

fn modify() -> ModifyOrderParams {
    ModifyOrderParams::new(
        Exchange::Nse,
        "TESTCO-EQ",
        1,
        OrderType::Limit,
        Product::Cnc,
    )
    .price(Price::text("2001.00"))
}

fn gtt() -> PlaceGttParams {
    PlaceGttParams::new(
        Exchange::Nse,
        "TESTCO-EQ",
        GttAlertType::LtpBelow,
        1,
        TransactionType::Buy,
        Product::Cnc,
        OrderType::Limit,
    )
    .trigger_value(Price::text("1500"))
    .tag("gtt-tag")
    .price(Price::text("1500"))
}

fn modify_gtt() -> ModifyGttParams {
    ModifyGttParams::new(
        Exchange::Nse,
        "TESTCO-EQ",
        GttAlertType::LtpBelow,
        1,
        TransactionType::Buy,
        Product::Cnc,
        OrderType::Limit,
    )
    .trigger_value(Price::text("1550"))
    .tag("gtt-tag")
    .validity(Validity::Day)
    .alert_validity(GttValidity::Gtt)
    .price(Price::text("1500"))
}

fn legs() -> (OcoLeg, OcoLeg) {
    (
        OcoLeg::new()
            .trigger_value(Price::text("1430"))
            .price(Price::text("1440")),
        OcoLeg::new()
            .trigger_value(Price::text("1170"))
            .price(Price::text("1160")),
    )
}

fn oco() -> PlaceOcoParams {
    let (stop_loss, target) = legs();
    PlaceOcoParams::new(
        Exchange::Nse,
        "TESTCO-EQ",
        TransactionType::Buy,
        1,
        Product::Cnc,
        stop_loss,
        target,
    )
}

fn modify_oco() -> ModifyOcoParams {
    let (stop_loss, target) = legs();
    ModifyOcoParams::new(
        Exchange::Nse,
        "TESTCO-EQ",
        TransactionType::Buy,
        1,
        Product::Cnc,
        stop_loss,
        target,
    )
    .validity(Validity::Day)
    .alert_validity(GttValidity::Gtt)
}

fn margin() -> OrderMarginParams {
    OrderMarginParams::new(
        Exchange::Nse,
        "TESTCO-EQ",
        1,
        Product::Cnc,
        TransactionType::Buy,
        OrderType::Limit,
    )
    .price(Price::from(2000))
}

// ---- the type ----

#[test]
fn the_client_is_send_sync_clone_and_its_debug_shows_only_the_client_id() {
    fn assert_send_sync_clone<T: Send + Sync + Clone + 'static>() {}
    assert_send_sync_clone::<TradeSmart>();
    let c = TradeSmart::new(ID, ClientOptions::default().access_token(TOKEN)).unwrap();
    let shown = format!("{c:?}");
    assert_eq!(
        shown,
        r#"TradeSmart { client_id: "SYNTH01", environment: production }"#
    );
    assert!(!shown.contains(TOKEN));
    assert_eq!(c.client_id(), ID);
    c.close();
}

// ---- every read and write over loopback ----

/// One method through the blocking client: its name, the endpoint it calls, and the call (its result summed up).
type Row = (
    &'static str,
    &'static str,
    fn(&TradeSmart) -> Result<String, Error>,
);

fn len<T>(rows: Result<Vec<T>, Error>) -> Result<String, Error> {
    rows.map(|r| r.len().to_string())
}

#[test]
fn every_read_and_write_goes_through_the_blocking_client_over_loopback() {
    let server = Server::routes(&[
        ("UserDetails", fixture("user_details_success.json")),
        ("Limits", fixture("limits_success.json")),
        ("PositionBook", fixture("position_book_success.json")),
        ("Holdings", fixture("holdings_success.json")),
        ("OrderBook", fixture("order_book_success.json")),
        ("SingleOrdHist", fixture("single_ord_hist_success.json")),
        ("TradeBook", fixture("trade_book_success.json")),
        ("GetPendingGTTOrder", fixture("pending_gtts_success.json")),
        ("GetTrgOi", fixture("triggered_gtts_success.json")),
        ("GetEnabledGTTs", fixture("enabled_gtts_success.json")),
        ("SearchScrip", fixture("search_scrip_success.json")),
        ("GetQuotes", fixture("get_quotes_success.json")),
        ("GetSecurityInfo", fixture("security_info_success.json")),
        ("GetOptionChain", fixture("option_chain_success.json")),
        ("TPSeries", fixture("tpseries_success.json")),
        ("EODChartData", fixture("eod_chart_success.json")),
        ("PlaceOrder", fixture("place_order_success.json")),
        ("ModifyOrder", fixture("place_order_success.json")),
        ("CancelOrder", fixture("cancel_order_success.json")),
        ("ExitSNOOrder", fixture("cancel_order_success.json")),
        ("GetOrderMargin", fixture("order_margin_success.json")),
        ("PlaceGTTOrder", fixture("place_gtt_success.json")),
        ("ModifyGTTOrder", fixture("modify_gtt_success.json")),
        ("CancelGTTOrder", fixture("cancel_gtt_success.json")),
        ("PlaceOCOOrder", fixture("place_oco_success.json")),
        ("ModifyOCOOrder", fixture("modify_oco_success.json")),
        ("CancelOCOOrder", fixture("cancel_oco_success.json")),
        ("GenAcsTok", fixture("gen_acs_tok_success.json")),
    ]);
    let client = server.client_with(
        ClientOptions::default()
            .config(server.config())
            .app_key("synthetic-app-key")
            .secret_key(Secret::new("synthetic-secret-key")),
    );
    let rows: Vec<(Row, &str)> = vec![
        (
            ("profile", "UserDetails", |c| {
                c.profile().map(|p| p.uname.unwrap().into_string())
            }),
            "Test User",
        ),
        (
            ("margins", "Limits", |c| {
                c.margins()
                    .map(|l| l.raw().get("cash").is_some().to_string())
            }),
            "true",
        ),
        (("positions", "PositionBook", |c| len(c.positions())), "1"),
        (
            ("holdings", "Holdings", |c| {
                len(c.holdings(HoldingsOptions::default()))
            }),
            "1",
        ),
        (("orders", "OrderBook", |c| len(c.orders())), "13"),
        (
            ("order_history", "SingleOrdHist", |c| {
                len(c.order_history("26062000004241"))
            }),
            "2",
        ),
        (("trades", "TradeBook", |c| len(c.trades())), "2"),
        (
            ("pending_gtts", "GetPendingGTTOrder", |c| {
                len(c.pending_gtts())
            }),
            "4",
        ),
        (
            ("triggered_gtts", "GetTrgOi", |c| len(c.triggered_gtts())),
            "3",
        ),
        (
            ("gtt_alert_types", "GetEnabledGTTs", |c| {
                c.gtt_alert_types().map(|t| t.join(","))
            }),
            "ATP,LTP",
        ),
        (
            ("search_instruments", "SearchScrip", |c| {
                len(c.search_instruments("TCS"))
            }),
            "3",
        ),
        (
            ("quote", "GetQuotes", |c| {
                c.quote(Exchange::Nse, "11536")
                    .map(|q| q.tradingsymbol.unwrap().into_string())
            }),
            "TCS-EQ",
        ),
        (
            ("security_info", "GetSecurityInfo", |c| {
                c.security_info(Exchange::Nse, "11536")
                    .map(|i| i.tradingsymbol.unwrap().into_string())
            }),
            "TCS-EQ",
        ),
        (
            ("option_chain", "GetOptionChain", |c| {
                len(c.option_chain(Exchange::Nfo, "TCS30JUN26C2280", Price::text("2280"), 2))
            }),
            "4",
        ),
        (
            ("historical_data", "TPSeries", |c| {
                len(c.historical_data(Exchange::Nse, "22", HistoricalDataOptions::default()))
            }),
            "5",
        ),
        (
            ("daily_history", "EODChartData", |c| {
                len(c.daily_history(
                    Exchange::Nse,
                    "RELIANCE-EQ",
                    TimeInput::text("2023-08-01"),
                    TimeInput::text("2023-08-04"),
                ))
            }),
            "3",
        ),
        (
            ("place_order", "PlaceOrder", |c| {
                c.place_order(limit_order())
            }),
            "26110700000001",
        ),
        (
            ("modify_order", "ModifyOrder", |c| {
                c.modify_order(ORDER_ID, modify())
            }),
            "26110700000001",
        ),
        (
            ("cancel_order", "CancelOrder", |c| c.cancel_order(ORDER_ID)),
            ORDER_ID,
        ),
        (
            ("exit_order", "ExitSNOOrder", |c| {
                c.exit_order(ORDER_ID, Product::Bo)
            }),
            ORDER_ID,
        ),
        (
            ("order_margin", "GetOrderMargin", |c| {
                c.order_margin(margin()).map(|_| "ok".to_owned())
            }),
            "ok",
        ),
        (
            ("place_gtt", "PlaceGTTOrder", |c| c.place_gtt(gtt())),
            GTT_ID,
        ),
        (
            ("modify_gtt", "ModifyGTTOrder", |c| {
                c.modify_gtt(GTT_ID, modify_gtt())
            }),
            GTT_ID,
        ),
        (
            ("cancel_gtt", "CancelGTTOrder", |c| c.cancel_gtt(GTT_ID)),
            GTT_ID,
        ),
        (
            ("place_oco", "PlaceOCOOrder", |c| c.place_oco(oco())),
            OCO_ID,
        ),
        (
            ("modify_oco", "ModifyOCOOrder", |c| {
                c.modify_oco(OCO_ID, modify_oco())
            }),
            OCO_ID,
        ),
        (
            ("cancel_oco", "CancelOCOOrder", |c| c.cancel_oco(OCO_ID)),
            OCO_ID,
        ),
        (
            ("request", "Limits", |c| {
                c.request("Limits", Payload::new(), RequestOptions::read())
                    .map(|v| v.to_json_string().contains("\"stat\":\"Ok\"").to_string())
            }),
            "true",
        ),
        (
            ("generate_session", "GenAcsTok", |c| {
                c.generate_session("synthetic-code")
                    .map(|t| t.value().expose().to_owned())
            }),
            "test-access-token",
        ),
    ];
    for ((name, endpoint, call), expected) in rows {
        let before = server.seen().len();
        let got = call(&client).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(got, expected, "{name}");
        let seen = server.seen();
        assert_eq!(seen.len(), before + 1, "{name}: one request");
        assert_eq!(seen[before].path, format!("/api/{endpoint}"), "{name}");
    }
    let eod = server
        .seen()
        .into_iter()
        .find(|s| s.path == "/api/EODChartData")
        .unwrap();
    assert!(
        eod.body.starts_with("jData={\"sym\":\"NSE:RELIANCE-EQ\""),
        "{}",
        eod.body
    );
    client.close();
}

// ---- the sliced order and the instruments ----

const NFO_TEXT: &str = "Exchange,Token,LotSize,Symbol,TradingSymbol,Instrument,TickSize,\n\
                        NFO,35001,65,TESTIDX,TESTIDX26DECFUT,FUTIDX,0.10,\n\
                        NFO,35002,,TESTIDX,TESTIDX26DEC100CE,OPTIDX,0.05,\n";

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

/// A blocking client over the in-memory transport.
fn memory_client() -> (TradeSmart, Arc<MemoryTransport>) {
    let transport = MemoryTransport::new();
    let options = ClientOptions::default()
        .config(ClientConfig {
            base_url: "http://127.0.0.1:1/api".to_owned(),
            ..ClientConfig::default()
        })
        .access_token(TOKEN);
    let client =
        AsyncTradeSmart::with_deps(ID, options, transport.clone(), Arc::new(test_env())).unwrap();
    (TradeSmart::wrap(client).unwrap(), transport)
}

#[test]
fn the_sliced_order_and_the_instruments_go_through_the_blocking_client() {
    let (c, transport) = memory_client();
    let fetch = Arc::new(ZipFetch(AtomicUsize::new(0)));
    c.inner().client.scripts().set_fetch(fetch.clone());
    let path: PathBuf = c
        .download_instruments(Exchange::Nfo, DownloadInstrumentsOptions::default())
        .unwrap();
    assert!(path.is_file(), "{}", path.display());
    let rows = c
        .instruments(Exchange::Nfo, InstrumentsOptions::default())
        .unwrap();
    assert_eq!(rows.len(), 2);
    transport.script([
        MemReply::ok(
            r#"{"stat":"Ok","exch":"NFO","tsym":"TESTIDX26DECFUT","token":"35001","ls":"65","frzqty":"1801"}"#,
        ),
        MemReply::ok(r#"{"stat":"Ok","norenordno":"26111000000001"}"#),
    ]);
    let result = c
        .place_sliced_order(
            PlaceSlicedOrderParams::new(
                Exchange::Nfo,
                "TESTIDX26DECFUT",
                130,
                TransactionType::Buy,
                Product::Nrml,
                OrderType::Limit,
            )
            .price(Price::text("20000.10"))
            .tag("sliced-blocking"),
        )
        .unwrap();
    assert!(result.complete, "{result:?}");
    assert_eq!(result.order_ids, ["26111000000001"]);
    assert_eq!(result.placed_quantity, 130);
    assert_eq!(fetch.0.load(Ordering::SeqCst), 1, "one download");
    assert_eq!(transport.count(), 2);
    c.close();
}

// ---- several threads ----

const ORDERS: usize = 11;
const THREADS: usize = 8;

#[test]
fn eight_os_threads_share_the_clients_rate_window() {
    let server = Server::routes(&[(
        "PlaceOrder",
        r#"{"stat":"Ok","norenordno":"26111000000001"}"#.to_owned(),
    )]);
    let client = server.client();
    let threads: Vec<_> = (0..THREADS)
        .map(|t| {
            let c = client.clone();
            std::thread::spawn(move || {
                for k in (t..ORDERS).step_by(THREADS) {
                    c.place_order(limit_order().tag(format!("order-{k}")))
                        .unwrap();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let mut at: Vec<Instant> = server.seen().iter().map(|s| s.at).collect();
    assert_eq!(at.len(), ORDERS);
    at.sort();
    // Ten orders in the client's first second, the eleventh after it.
    assert!(
        at[9] - at[0] < Duration::from_millis(900),
        "10th at {:?}",
        at[9] - at[0]
    );
    assert!(
        at[10] - at[0] >= Duration::from_millis(800),
        "11th at {:?}",
        at[10] - at[0]
    );
    client.close();
}

// ---- inside async code ----

#[tokio::test(flavor = "current_thread")]
async fn a_blocking_call_inside_a_current_thread_tokio_task_completes() {
    let (c, transport) = memory_client();
    transport.script([MemReply::ok(&fixture("place_order_success.json"))]);
    // It blocks this task's only worker, and completes on the client's own runtime thread.
    assert_eq!(c.place_order(limit_order()).unwrap(), "26110700000001");
    c.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blocking_call_inside_a_spawned_task_completes() {
    let (c, transport) = memory_client();
    transport.script([MemReply::ok(&fixture("place_order_success.json"))]);
    let id = tokio::spawn(async move {
        let id = c.place_order(limit_order());
        c.close();
        id
    })
    .await
    .unwrap();
    assert_eq!(id.unwrap(), "26110700000001");
}

#[tokio::test(flavor = "current_thread")]
async fn dropping_the_client_inside_a_tokio_task_does_not_panic() {
    let (c, transport) = memory_client();
    transport.script([MemReply::ok(&fixture("place_order_success.json"))]);
    c.place_order(limit_order()).unwrap();
    let other = c.clone();
    tokio::spawn(async move { drop(c) }).await.unwrap();
    // A clone keeps the client: the last one dropped here, inside the test's task.
    assert!(other.orders().is_err(), "no scripted reply");
    drop(other);
}

// ---- close ----

#[test]
fn after_close_every_call_is_refused_and_sends_nothing() {
    let (c, transport) = memory_client();
    let clone = c.clone();
    c.close();
    c.close();
    for err in [
        clone.place_order(limit_order()).unwrap_err(),
        clone.orders().unwrap_err(),
        clone
            .request("Limits", Payload::new(), RequestOptions::read())
            .unwrap_err(),
    ] {
        assert!(err.is_configuration(), "{err}");
        assert_eq!(err.to_string(), CLOSED_MESSAGE);
    }
    assert_eq!(transport.count(), 0);
}

/// The `/proc/<pid>/task/<tid>` folder of the client's runtime thread, and that thread's name.
#[cfg(target_os = "linux")]
fn runtime_thread(c: &TradeSmart) -> (PathBuf, String) {
    let tid = c
        .inner()
        .runtime
        .run(
            async { Ok(std::fs::read_link("/proc/thread-self").unwrap()) },
            super::runtime::Lost::Read("test"),
        )
        .unwrap();
    let dir = PathBuf::from("/proc").join(tid);
    let name = std::fs::read_to_string(dir.join("comm")).unwrap();
    (dir, name.trim().to_owned())
}

#[cfg(target_os = "linux")]
#[test]
fn close_joins_the_runtime_thread() {
    let (c, _) = memory_client();
    let (dir, name) = runtime_thread(&c);
    assert_eq!(name, "tradesmart-rt");
    assert!(dir.exists());
    c.close();
    assert!(
        super::stream_tests::gone_within(&dir),
        "{} is still running",
        dir.display()
    );
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
async fn close_inside_a_tokio_task_joins_the_runtime_thread_too() {
    let (c, _) = memory_client();
    let (dir, _) = runtime_thread(&c);
    c.close();
    assert!(
        super::stream_tests::gone_within(&dir),
        "{} is still running",
        dir.display()
    );
}

// ---- the outcome rule without cancellation ----

#[test]
fn an_order_timed_out_after_the_hand_off_is_unknown_with_the_timeout_as_its_source() {
    let server = Server::start(Answer::Hold);
    let client = server.client_with(ClientOptions::default().config(ClientConfig {
        read_timeout: Duration::from_secs(1),
        ..server.config()
    }));
    let err = client.place_order(limit_order()).unwrap_err();
    assert!(err.is_order_status_unknown(), "{err}");
    let source = std::error::Error::source(&err).expect("the timeout as the source");
    assert!(
        source.downcast_ref::<SdkTimeout>().is_some(),
        "the source is not the SDK's timeout: {source}"
    );
    let seen = server.seen();
    assert_eq!(seen.len(), 1, "sent once, never resent");
    assert_eq!(seen[0].path, "/api/PlaceOrder");
    client.close();
}

// ---- a lost reply ----

/// A memory client whose transport panics when a request is handed off (an SDK bug inside the runtime's task).
fn panicking_client() -> (TradeSmart, Arc<MemoryTransport>) {
    let (c, transport) = memory_client();
    transport.set_fallback(MemReply::ok(&fixture("place_order_success.json")));
    transport.on_hand_off(|| panic!("synthetic SDK bug after the hand-off"));
    (c, transport)
}

#[test]
fn a_write_whose_task_panics_after_the_hand_off_is_unknown_never_closed() {
    let (c, transport) = panicking_client();
    let err = c.place_order(limit_order()).unwrap_err();
    let Error::OrderStatusUnknown(unknown) = &err else {
        panic!("want unknown, got {err:?}");
    };
    assert_eq!(unknown.endpoint, "PlaceOrder");
    assert!(
        unknown.message.ends_with("check orders() before retrying"),
        "{}",
        unknown.message
    );
    assert!(!err.to_string().contains(CLOSED_MESSAGE), "{err}");
    assert_eq!(transport.count(), 1);
    // The GTT and OCO writes point at pending_gtts(); a state-changing request() is decided by its name.
    let err = c.cancel_gtt(GTT_ID).unwrap_err();
    let Error::OrderStatusUnknown(unknown) = &err else {
        panic!("want unknown, got {err:?}");
    };
    assert!(
        unknown
            .message
            .ends_with("check pending_gtts() before retrying"),
        "{}",
        unknown.message
    );
    // `read()` on purpose: the known name alone makes it a write.
    let err = c
        .request("placeorder", Payload::new(), RequestOptions::read())
        .unwrap_err();
    assert!(err.is_order_status_unknown(), "{err:?}");
    assert_eq!(transport.count(), 3);
    c.close();
}

/// A name the SDK does not know is a write only through `RequestOptions::write()`: through the blocking client it is
/// sent once on a 503 (no retry, not a server error).
#[test]
fn an_unknown_endpoint_built_as_a_write_is_sent_once_by_the_blocking_client() {
    let (c, transport) = memory_client();
    transport.set_fallback(MemReply::status(503, r#"{"stat":"Not_Ok","emsg":"busy"}"#));
    let err = c
        .request("FutureWrite", Payload::new(), RequestOptions::write())
        .unwrap_err();
    assert!(!err.is_server(), "{err:?}");
    assert_eq!(transport.count(), 1, "a write is never retried");
    c.close();
}

/// A lost reply of a `request()` that `RequestOptions::write()` marked is `OrderStatusUnknown` for a name the SDK
/// does not know; the same name built with `read()` is the read's internal error.
#[test]
fn a_lost_reply_of_an_unknown_endpoint_built_as_a_write_is_unknown() {
    let (c, transport) = panicking_client();
    let err = c
        .request("FutureWrite", Payload::new(), RequestOptions::write())
        .unwrap_err();
    let Error::OrderStatusUnknown(unknown) = &err else {
        panic!("want unknown, got {err:?}");
    };
    assert_eq!(unknown.endpoint, "FutureWrite");
    let err = c
        .request("FutureWrite", Payload::new(), RequestOptions::read())
        .unwrap_err();
    assert!(!err.is_order_status_unknown(), "{err:?}");
    assert!(err.to_string().contains("internal SDK error"), "{err}");
    assert_eq!(transport.count(), 2);
    c.close();
}

#[test]
fn a_read_whose_task_panics_is_an_internal_error_not_a_closed_client() {
    let (c, transport) = panicking_client();
    for err in [
        c.orders().unwrap_err(),
        c.request("Limits", Payload::new(), RequestOptions::read())
            .unwrap_err(),
    ] {
        assert!(!err.is_configuration(), "{err}");
        assert_eq!(err.contract_name(), "TradeSmartError", "{err}");
        assert!(err.to_string().contains("internal SDK error"), "{err}");
    }
    assert_eq!(transport.count(), 2);
    c.close();
}

#[test]
fn a_session_whose_task_panics_is_the_single_use_authentication_error() {
    let transport = MemoryTransport::new();
    transport.set_fallback(MemReply::ok(&fixture("gen_acs_tok_success.json")));
    transport.on_hand_off(|| panic!("synthetic SDK bug after the hand-off"));
    let options = ClientOptions::default()
        .config(ClientConfig {
            base_url: "http://127.0.0.1:1/api".to_owned(),
            ..ClientConfig::default()
        })
        .app_key("synthetic-app-key")
        .secret_key(Secret::new("synthetic-secret-key"));
    let c = TradeSmart::wrap(
        AsyncTradeSmart::with_deps(ID, options, transport.clone(), Arc::new(test_env())).unwrap(),
    )
    .unwrap();
    let err = c.generate_session("synthetic-code").unwrap_err();
    assert!(err.is_authentication(), "{err:?}");
    assert!(err.to_string().contains("single-use"), "{err}");
    c.close();
}

/// An order still waiting in the client's rate window when `close()` gives up on it is cut before the hand-off: the
/// call knows nothing was handed off, so it answers the closed client's `Error::Configuration` (the `not_sent` line:
/// `client::core_tests`).
#[test]
fn an_order_cancelled_by_close_before_the_hand_off_is_the_closed_client() {
    let transport = MemoryTransport::new();
    transport.set_fallback(MemReply::ok(&fixture("place_order_success.json")));
    let options = ClientOptions::default()
        .config(ClientConfig {
            base_url: "http://127.0.0.1:1/api".to_owned(),
            order_rate_limit_per_second: 1,
            order_rate_limit_per_minute: 1,
            order_rate_limit_max_wait: Duration::from_secs(60),
            ..ClientConfig::default()
        })
        .access_token(TOKEN);
    let c = TradeSmart::wrap(
        AsyncTradeSmart::with_deps(ID, options, transport.clone(), Arc::new(test_env())).unwrap(),
    )
    .unwrap();
    c.place_order(limit_order()).unwrap();
    let waiting = {
        let c = c.clone();
        std::thread::spawn(move || c.place_order(limit_order()))
    };
    // Waits until the second order sleeps in the rate window (the first used the minute's slot), with no timing guess.
    let deadline = Instant::now() + Duration::from_secs(10);
    while c.inner().client.rate_waiting() == 0 {
        assert!(
            Instant::now() < deadline,
            "the second order never reached the rate window"
        );
        std::thread::yield_now();
    }
    assert_eq!(c.inner().runtime.in_flight(), 1);
    let started = Instant::now();
    c.close();
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
    let err = waiting.join().unwrap().unwrap_err();
    assert!(err.is_configuration(), "{err:?}");
    assert_eq!(err.to_string(), CLOSED_MESSAGE);
    assert_eq!(transport.count(), 1, "the second order was never sent");
}

/// An order whose request was handed off and whose answer never comes, cut by `close()`: the request may have been
/// sent, so the call is `OrderStatusUnknown` (never "client is closed").
#[test]
fn an_order_cancelled_by_close_after_the_hand_off_is_unknown() {
    let transport = MemoryTransport::new();
    transport.set_fallback(MemReply::Hold);
    let options = ClientOptions::default()
        .config(ClientConfig {
            base_url: "http://127.0.0.1:1/api".to_owned(),
            ..ClientConfig::default()
        })
        .access_token(TOKEN);
    let c = TradeSmart::wrap(
        AsyncTradeSmart::with_deps(ID, options, transport.clone(), Arc::new(test_env())).unwrap(),
    )
    .unwrap();
    let waiting = {
        let c = c.clone();
        std::thread::spawn(move || c.place_order(limit_order()))
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while transport.count() == 0 {
        assert!(Instant::now() < deadline, "the order was never handed off");
        std::thread::yield_now();
    }
    c.close();
    let err = waiting.join().unwrap().unwrap_err();
    let Error::OrderStatusUnknown(unknown) = &err else {
        panic!("want unknown, got {err:?}");
    };
    assert!(
        unknown
            .message
            .contains("closed while the call was running"),
        "{}",
        unknown.message
    );
}

// ---- the two clients cannot drift ----

/// The method names of `ty` in the public API pin (`pub fn` and `pub async fn`, trait methods included).
pub(super) fn pinned_methods(ty: &str) -> BTreeSet<String> {
    let api = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../api/tradesmart.txt"
    ))
    .unwrap();
    let prefix = format!("tradesmart::{ty}::");
    api.lines()
        .filter_map(|line| {
            let rest = line
                .strip_prefix("pub fn ")
                .or_else(|| line.strip_prefix("pub async fn "))?;
            let name = rest.strip_prefix(&prefix)?;
            let end = name.find(['(', '<'])?;
            Some(name[..end].to_owned())
        })
        .collect()
}

#[test]
fn the_blocking_and_async_clients_have_the_same_methods() {
    let asynchronous = pinned_methods("AsyncTradeSmart");
    let blocking = pinned_methods("TradeSmart");
    assert!(asynchronous.contains("place_order"), "{asynchronous:?}");
    assert_eq!(blocking, asynchronous);
    // Every async method with a request behind it comes from the one list (close has its own body).
    let api = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../api/tradesmart.txt"
    ))
    .unwrap();
    let awaited: BTreeSet<String> = api
        .lines()
        .filter_map(|l| l.strip_prefix("pub async fn tradesmart::AsyncTradeSmart::"))
        .map(|rest| rest[..rest.find('(').unwrap()].to_owned())
        .filter(|name| name != "close")
        .collect();
    let listed: BTreeSet<String> = BLOCKING_CALLS.iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(listed, awaited);
}

#[test]
fn the_blocking_client_exposes_its_configuration_and_token_accessors() {
    let (c, transport) = memory_client();
    // One call; the `Authorization` header of the request it sent.
    let sent_with = || {
        let before = transport.count();
        let _ = c.margins();
        let requests = transport.requests();
        assert_eq!(requests.len(), before + 1, "the call sent one request");
        requests.last().unwrap().authorization().unwrap()
    };
    assert_eq!(c.config().base_url, "http://127.0.0.1:1/api");
    // The token was set as text: no `AccessToken`; no app key: no login address.
    assert!(c.access_token().is_none());
    assert_eq!(sent_with(), format!("Bearer {TOKEN}"));
    let err = c.login_url().unwrap_err();
    assert!(err.is_configuration(), "{err}");
    // An unsendable text is refused and the old token stays in use.
    let err = c.set_access_token("bad token\u{7f}").unwrap_err();
    assert!(err.is_configuration(), "{err}");
    assert_eq!(sent_with(), format!("Bearer {TOKEN}"));
    // Surrounding whitespace is stripped.
    c.set_access_token("  another-synthetic-token  ").unwrap();
    assert!(c.access_token().is_none());
    assert_eq!(sent_with(), "Bearer another-synthetic-token");
    // A token with its issue time is handed back as it was set, and is the one sent.
    let token =
        crate::auth::AccessToken::new("synthetic-token-0002", crate::client::utc_now()).unwrap();
    c.set_token(token.clone());
    assert!(c.access_token().is_some_and(|t| t == token));
    assert_eq!(sent_with(), "Bearer synthetic-token-0002");
    let app = ClientOptions::default().app_key("my app");
    let with_key =
        AsyncTradeSmart::with_deps(ID, app, MemoryTransport::new(), Arc::new(test_env())).unwrap();
    let with_key = TradeSmart::wrap(with_key).unwrap();
    assert_eq!(
        with_key.login_url().unwrap(),
        "https://v2api.tradesmartonline.in/OAuthlogin/authorize/oauth?client_id=my%20app"
    );
    with_key.close();
    c.close();
}

#[test]
fn a_released_runtime_refuses_new_owners_and_still_answers_calls_on_a_thread_of_its_own() {
    use super::runtime::{BlockingRuntime, Lost};
    // Two owners: the first release keeps the runtime, the second ends it.
    let rt = BlockingRuntime::new().unwrap();
    assert!(rt.acquire());
    rt.release_background();
    assert_eq!(rt.run(async { Ok(1) }, Lost::Read("t")).unwrap(), 1);
    rt.release_background();
    assert!(!rt.acquire(), "no owner may join a runtime that is ending");
    // A call made after the end runs to completion on a thread of its own.
    let name = rt
        .run(
            async { Ok(std::thread::current().name().unwrap_or("").to_owned()) },
            Lost::Read("t"),
        )
        .unwrap();
    assert_eq!(name, "tradesmart-closed");
    // Joined owners: a graceful release with owners left returns at once.
    let rt = BlockingRuntime::new().unwrap();
    assert!(rt.acquire());
    rt.release();
    assert_eq!(rt.run(async { Ok(2) }, Lost::Read("t")).unwrap(), 2);
    rt.release();
    assert!(!rt.acquire(), "no owner may join a released runtime");
    // A runtime nobody released is signalled to stop when it is dropped.
    drop(BlockingRuntime::new().unwrap());
}

#[test]
fn a_call_whose_task_panics_is_answered_by_its_kind() {
    use super::runtime::{BlockingRuntime, Lost};
    use std::borrow::Cow;
    let rt = BlockingRuntime::new().unwrap();
    let boom = || async { panic!("synthetic panic in a blocking call") };
    let read = rt.run::<_, ()>(boom(), Lost::Read("quote")).unwrap_err();
    assert_eq!(read.contract_name(), "TradeSmartError", "{read}");
    assert!(read.to_string().contains("quote"), "{read}");
    let write = rt
        .run::<_, ()>(boom(), Lost::Write(Cow::Borrowed("PlaceOrder")))
        .unwrap_err();
    assert!(write.is_order_status_unknown(), "{write}");
    let session = rt.run::<_, ()>(boom(), Lost::Session).unwrap_err();
    assert!(session.is_authentication(), "{session}");
    rt.release();
}
