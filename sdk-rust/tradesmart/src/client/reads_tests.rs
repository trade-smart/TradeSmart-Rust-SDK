//! The read methods: every shared `*_success.json` fixture through a loopback server, the "no data" signal, the
//! refusals that send nothing, and the shapes of the two odd reads (`GetEnabledGTTs`, `EODChartData`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use chrono::NaiveDateTime;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use super::{AsyncTradeSmart, ClientOptions, HistoricalDataOptions, HoldingsOptions};
use crate::config::ClientConfig;
use crate::core::json::parse_json;
use crate::error::Error;
use crate::models::{Exchange, Product};
use crate::price::Price;
use crate::raw::RawValue;
use crate::testsupport::memory_transport::{MemReply, MemoryTransport};
use crate::testsupport::{loopback_url, spec_path, test_env};
use crate::time_input::TimeInput;

const ID: &str = "TEST123";
const NO_DATA: &str = r#"{"stat":"Not_Ok","emsg":"Error Occurred : 5 \"no data\""}"#;

fn fixture(name: &str) -> String {
    std::fs::read_to_string(spec_path(&format!("test-fixtures/{name}"))).unwrap()
}

/// A loopback server answering each path (`/api/<Endpoint>`) with its scripted body; it records `(path, body)`.
struct Server {
    base: String,
    seen: Arc<Mutex<Vec<(String, String)>>>,
    task: JoinHandle<()>,
}

impl Server {
    async fn start(routes: &[(&str, String)]) -> Self {
        let routes: Arc<HashMap<String, String>> = Arc::new(
            routes
                .iter()
                .map(|(endpoint, body)| (format!("/api/{endpoint}"), body.clone()))
                .collect(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = loopback_url(&format!("http://{}", listener.local_addr().unwrap()));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let task = tokio::spawn({
            let seen = seen.clone();
            async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(serve(stream, routes.clone(), seen.clone()));
                }
            }
        });
        Self { base, seen, task }
    }

    fn client(&self) -> AsyncTradeSmart {
        AsyncTradeSmart::new(
            ID,
            ClientOptions::default()
                .config(ClientConfig {
                    base_url: format!("{}/api", self.base),
                    ..ClientConfig::default()
                })
                .access_token("synthetic-token-0001"),
        )
        .unwrap()
    }

    fn requests(&self) -> Vec<(String, String)> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(
    stream: TcpStream,
    routes: Arc<HashMap<String, String>>,
    seen: Arc<Mutex<Vec<(String, String)>>>,
) {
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
        let answer = routes.get(&path).cloned().unwrap_or_default();
        seen.lock()
            .unwrap()
            .push((path, String::from_utf8(body).unwrap()));
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{answer}",
            answer.len()
        );
        if reader.get_mut().write_all(reply.as_bytes()).await.is_err() {
            return;
        }
    }
}

fn mem_client() -> (AsyncTradeSmart, Arc<MemoryTransport>) {
    let transport = MemoryTransport::new();
    let client = AsyncTradeSmart::with_deps(
        ID,
        ClientOptions::default()
            .config(ClientConfig {
                base_url: "http://127.0.0.1:1/api".to_owned(),
                ..ClientConfig::default()
            })
            .access_token("synthetic-token-0001"),
        transport.clone(),
        Arc::new(test_env()),
    )
    .unwrap();
    (client, transport)
}

#[tokio::test]
async fn every_object_read_decodes_its_fixture_over_loopback() {
    let server = Server::start(&[
        ("UserDetails", fixture("user_details_success.json")),
        ("Limits", fixture("limits_success.json")),
        ("GetQuotes", fixture("get_quotes_success.json")),
        ("GetSecurityInfo", fixture("security_info_success.json")),
    ])
    .await;
    let c = server.client();
    let profile = c.profile().await.unwrap();
    assert_eq!(profile.uname.as_ref().unwrap(), "Test User");
    assert!(profile.raw().get("email").is_some());
    let limits = c.margins().await.unwrap();
    assert!(limits.raw().get("cash").is_some());
    let quote = c.quote(Exchange::Nse, "11536").await.unwrap();
    assert_eq!(quote.tradingsymbol.as_ref().unwrap(), "TCS-EQ");
    let info = c.security_info(Exchange::Nse, "11536").await.unwrap();
    assert_eq!(info.tradingsymbol.as_ref().unwrap(), "TCS-EQ");
    let seen = server.requests();
    assert_eq!(seen.len(), 4);
    assert_eq!(
        seen[0],
        (
            "/api/UserDetails".into(),
            "jData={\"uid\":\"TEST123\"}".into()
        )
    );
    assert_eq!(
        seen[3].1,
        "jData={\"uid\":\"TEST123\",\"exch\":\"NSE\",\"token\":\"11536\"}"
    );
}

#[tokio::test]
async fn every_list_read_decodes_its_fixture_over_loopback() {
    let server = Server::start(&[
        ("PositionBook", fixture("position_book_success.json")),
        ("Holdings", fixture("holdings_success.json")),
        ("OrderBook", fixture("order_book_success.json")),
        ("SingleOrdHist", fixture("single_ord_hist_success.json")),
        ("TradeBook", fixture("trade_book_success.json")),
        ("GetPendingGTTOrder", fixture("pending_gtts_success.json")),
        ("GetTrgOi", fixture("triggered_gtts_success.json")),
        ("GetEnabledGTTs", fixture("enabled_gtts_success.json")),
        ("SearchScrip", fixture("search_scrip_success.json")),
        ("GetOptionChain", fixture("option_chain_success.json")),
        ("TPSeries", fixture("tpseries_success.json")),
        ("EODChartData", fixture("eod_chart_success.json")),
    ])
    .await;
    let c = server.client();
    assert_eq!(c.positions().await.unwrap().len(), 1);
    let holdings = c.holdings(HoldingsOptions::default()).await.unwrap();
    assert_eq!(holdings.len(), 1);
    assert_eq!(holdings[0].holdqty, Some(10));
    assert_eq!(holdings[0].instruments.len(), 1);
    let orders = c.orders().await.unwrap();
    assert_eq!(orders.len(), 13);
    // Every row's raw() is its own object, never the whole body.
    assert_eq!(orders[0].exchange.as_ref().unwrap(), "NSE");
    assert!(orders[0].raw().get("norenordno").is_some());
    // The first row's keys are exactly the first fixture object's (a raw() of the whole body would differ).
    let body = parse_json(fixture("order_book_success.json").as_bytes()).unwrap();
    let RawValue::Array(fixture_rows) = &body else {
        panic!("the order book fixture is not a list");
    };
    let RawValue::Object(first) = &fixture_rows[0] else {
        panic!("the first order book row is not an object");
    };
    assert_eq!(
        orders[0].raw().keys().collect::<Vec<_>>(),
        first.keys().collect::<Vec<_>>()
    );
    assert_ne!(
        orders[0].raw().get("norenordno"),
        orders[1].raw().get("norenordno")
    );
    assert_eq!(c.order_history("26062000004241").await.unwrap().len(), 2);
    assert_eq!(c.trades().await.unwrap().len(), 2);
    assert_eq!(c.pending_gtts().await.unwrap().len(), 4);
    assert_eq!(c.triggered_gtts().await.unwrap().len(), 3);
    assert_eq!(c.gtt_alert_types().await.unwrap(), ["ATP", "LTP"]);
    let found = c.search_instruments("TCS").await.unwrap();
    assert_eq!(found[0].token.as_ref().unwrap(), "532540");
    let chain = c
        .option_chain(Exchange::Nfo, "TCS30JUN26C2280", Price::text("2280"), 2)
        .await
        .unwrap();
    assert_eq!(chain.len(), 4);
    assert_eq!(chain[0].tradingsymbol.as_ref().unwrap(), "TCS30JUN26C2280");
    assert_eq!(chain[0].strike_price.unwrap().to_string(), "2280.00");
    let candles = c
        .historical_data(Exchange::Nse, "22", HistoricalDataOptions::default())
        .await
        .unwrap();
    assert_eq!(candles.len(), 5);
    let daily = c
        .daily_history(
            Exchange::Nse,
            "RELIANCE-EQ",
            TimeInput::text("2023-08-01"),
            TimeInput::text("2023-08-04"),
        )
        .await
        .unwrap();
    assert_eq!(daily.len(), 3);
    assert_eq!(daily[0].into.unwrap().to_string(), "594.80");
    let seen = server.requests();
    let eod = seen.iter().find(|(p, _)| p == "/api/EODChartData").unwrap();
    assert!(
        eod.1.starts_with("jData={\"sym\":\"NSE:RELIANCE-EQ\""),
        "{}",
        eod.1
    );
}

#[tokio::test]
async fn a_no_data_reply_is_an_empty_list_on_every_list_read() {
    let (c, transport) = mem_client();
    transport.set_fallback(MemReply::ok(NO_DATA));
    assert!(c.positions().await.unwrap().is_empty());
    assert!(
        c.holdings(HoldingsOptions::default())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(c.orders().await.unwrap().is_empty());
    assert!(c.order_history("1").await.unwrap().is_empty());
    assert!(c.trades().await.unwrap().is_empty());
    assert!(c.pending_gtts().await.unwrap().is_empty());
    assert!(c.triggered_gtts().await.unwrap().is_empty());
    assert!(c.gtt_alert_types().await.unwrap().is_empty());
    assert!(c.search_instruments("ZZZ").await.unwrap().is_empty());
    assert!(
        c.option_chain(Exchange::Nfo, "X", Price::text("1"), 1)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        c.historical_data(Exchange::Nse, "22", HistoricalDataOptions::default())
            .await
            .unwrap()
            .is_empty()
    );
    let (from, to) = (TimeInput::epoch(1), TimeInput::epoch(2));
    assert!(
        c.daily_history(Exchange::Nse, "X-EQ", from, to)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_no_data_reply_is_an_api_error_on_the_object_reads() {
    let (c, transport) = mem_client();
    transport.set_fallback(MemReply::ok(NO_DATA));
    assert!(c.profile().await.unwrap_err().is_api());
    assert!(c.margins().await.unwrap_err().is_api());
    assert!(c.quote(Exchange::Nse, "1").await.unwrap_err().is_api());
    assert!(
        c.security_info(Exchange::Nse, "1")
            .await
            .unwrap_err()
            .is_api()
    );
}

#[tokio::test]
async fn a_naive_history_time_is_refused_on_field_time_and_nothing_is_sent() {
    let (c, transport) = mem_client();
    let naive = NaiveDateTime::parse_from_str("2026-11-10T09:15:00", "%Y-%m-%dT%H:%M:%S").unwrap();
    let err = c
        .historical_data(
            Exchange::Nse,
            "22",
            HistoricalDataOptions::default().from(naive),
        )
        .await
        .unwrap_err();
    let Error::RequestValidation(refused) = &err else {
        panic!("{err:?}");
    };
    assert_eq!(refused.errors[0].loc, ["time"]);
    assert_eq!(transport.count(), 0);
}

#[tokio::test]
async fn an_option_chain_count_over_50_or_under_1_is_refused_with_nothing_sent() {
    let (c, transport) = mem_client();
    for count in [0, 51] {
        let err = c
            .option_chain(Exchange::Nfo, "X", Price::text("100"), count)
            .await
            .unwrap_err();
        assert!(err.is_request_validation(), "{count}: {err:?}");
    }
    // A bad strike and a bad count are both named.
    let err = c
        .option_chain(Exchange::Nfo, "X", Price::text(""), 51)
        .await
        .unwrap_err();
    let Error::RequestValidation(refused) = &err else {
        panic!("{err:?}");
    };
    let fields: Vec<&str> = refused.errors.iter().map(|e| e.loc[0].as_str()).collect();
    assert_eq!(fields, ["strprc", "cnt"]);
    assert_eq!(transport.count(), 0);
}

#[tokio::test]
async fn an_unknown_exchange_product_or_interval_sends_nothing() {
    let (c, transport) = mem_client();
    let unknown: Exchange = "XYZ".parse().unwrap();
    assert!(
        c.quote(unknown.clone(), "1")
            .await
            .unwrap_err()
            .is_request_validation()
    );
    assert!(
        c.daily_history(unknown, "X", TimeInput::epoch(1), TimeInput::epoch(2))
            .await
            .unwrap_err()
            .is_request_validation()
    );
    let product: Product = "DELIVERY".parse().unwrap();
    assert!(
        c.holdings(HoldingsOptions::default().product(product))
            .await
            .unwrap_err()
            .is_request_validation()
    );
    assert!(
        c.historical_data(
            Exchange::Nse,
            "22",
            HistoricalDataOptions::default().interval(7)
        )
        .await
        .unwrap_err()
        .is_request_validation()
    );
    assert_eq!(transport.count(), 0);
}

#[tokio::test]
async fn an_unreadable_daily_candle_or_alert_list_is_a_response_parse_error() {
    let (c, transport) = mem_client();
    transport.script([
        MemReply::ok(r#"["not json"]"#),
        MemReply::ok(r#"[5]"#),
        MemReply::ok(r#"{"stat":"Ok","ai_ts":[{"ai_t":5}]}"#),
        MemReply::ok(r#"{"stat":"Ok","ai_ts":"x"}"#),
        MemReply::ok(r#"{"stat":"Ok"}"#),
        MemReply::ok(r#"{"stat":"Ok"}"#),
    ]);
    let (from, to) = (TimeInput::epoch(1), TimeInput::epoch(2));
    for _ in 0..2 {
        let err = c
            .daily_history(Exchange::Nse, "X", from, to)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::ResponseParse(_)), "{err:?}");
    }
    for _ in 0..2 {
        let err = c.gtt_alert_types().await.unwrap_err();
        assert!(matches!(err, Error::ResponseParse(_)), "{err:?}");
    }
    // An Ok object without ai_ts has no families; a values-less search is unreadable.
    assert!(c.gtt_alert_types().await.unwrap().is_empty());
    let err = c.search_instruments("X").await.unwrap_err();
    assert!(matches!(err, Error::ResponseParse(_)), "{err:?}");
}

#[tokio::test]
async fn a_row_that_is_not_an_object_is_a_response_parse_error() {
    let (c, transport) = mem_client();
    transport.script([MemReply::ok(r#"[{"norenordno":"1"},3]"#)]);
    let err = c.orders().await.unwrap_err();
    assert!(matches!(err, Error::ResponseParse(_)), "{err:?}");
}

/// The `ResponseParse` attributes of `err`.
fn parse_error(err: &Error) -> &crate::error::ResponseParseError {
    let Error::ResponseParse(e) = err else {
        panic!("{err:?}");
    };
    e
}

#[tokio::test]
async fn a_malformed_row_error_carries_the_redacted_row_and_no_http_status() {
    // Contract §4.3: `body` is the redacted item, as Python's per-record parse (`http_status` None).
    let (c, transport) = mem_client();
    transport.script([
        MemReply::ok(r#"[{"norenordno":"1"},3]"#),
        MemReply::ok(
            r#"[{"norenordno":"1"},{"norenordno":{},"access_token":"synthetic-secret-row"}]"#,
        ),
    ]);
    let err = c.orders().await.unwrap_err();
    let e = parse_error(&err);
    assert_eq!((e.http_status, e.body.as_str()), (None, "3"));
    let err = c.orders().await.unwrap_err();
    let e = parse_error(&err);
    assert_eq!(e.http_status, None);
    assert_eq!(e.body, r#"{"norenordno":{},"access_token":"***"}"#);
}

#[tokio::test]
async fn an_unreadable_daily_candle_element_carries_the_redacted_element() {
    let (c, transport) = mem_client();
    transport.script([
        MemReply::ok(r#"["not json access_token=abc"]"#),
        MemReply::ok(r#"[5]"#),
        MemReply::ok(r#"["[1]"]"#),
    ]);
    let (from, to) = (TimeInput::epoch(1), TimeInput::epoch(2));
    let mut errors = Vec::new();
    for _ in 0..3 {
        errors.push(
            c.daily_history(Exchange::Nse, "X", from, to)
                .await
                .unwrap_err(),
        );
    }
    let seen: Vec<(Option<u16>, &str)> = errors
        .iter()
        .map(|err| {
            let e = parse_error(err);
            (e.http_status, e.body.as_str())
        })
        .collect();
    assert_eq!(
        seen,
        [
            (None, "not json access_token=***"),
            (None, "5"),
            (None, "[1]")
        ]
    );
    assert_eq!(
        parse_error(&errors[0]).message,
        "EODChartData: element is not valid JSON"
    );
    assert_eq!(
        parse_error(&errors[2]).message,
        "EODChartData: element is not a JSON object"
    );
}

#[tokio::test]
async fn search_instruments_answered_404_no_data_is_an_empty_list() {
    let (c, transport) = mem_client();
    transport.script([MemReply::status(
        404,
        r#"{"stat":"Not_Ok","emsg":"No Data"}"#,
    )]);
    assert!(c.search_instruments("ZZZ").await.unwrap().is_empty());
    assert_eq!(transport.count(), 1);
}
