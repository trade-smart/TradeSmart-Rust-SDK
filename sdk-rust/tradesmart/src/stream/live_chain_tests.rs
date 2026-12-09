//! The live option chain end to end (contract §9.4, §9.9): the public async stream over the in-memory WebSocket server,
//! its script master from a loopback HTTP server through the client's row cache, and a counting in-memory REST
//! transport that must see no request. Covers building, reading, recentring, reconnecting and closing (no REST
//! request), rows and `on_update` on the dispatcher, the refusals before anything is downloaded or subscribed, the
//! holders on close, the first window from the underlying, the 5-second automatic-recentre rule, the limit refusals,
//! the stream's stop, and a chain closed by its own first `on_update` before the factory
//! returned. Every test ends with the task-leak check, called from the test's own future.

use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use chrono::{NaiveDate, Utc};
use rust_decimal::Decimal;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::net::TcpListener;
use tokio::runtime::Handle;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

use super::dial::DuplexDial;
use super::engine::{Credentials, StreamToken};
use super::{
    AsyncTradeSmartStream, ChainRow, LiveOptionChain, OptionChainOptions, ScripKey, StreamMessage,
    StreamOptions,
};
use crate::client::{AsyncTradeSmart, ClientOptions, utc_now};
use crate::config::ClientConfig;
use crate::core::json::parse_json;
use crate::error::Error;
use crate::models::Exchange;
use crate::price::Price;
use crate::secret::Secret;
use crate::testsupport::memory_transport::MemoryTransport;
use crate::testsupport::script_master::{write_cached, zip_of};
use crate::testsupport::ws_server::{DuplexWsServer, Received, WsPeer};
use crate::testsupport::{assert_no_task_leak, capture_logs, object, string, test_env};
use crate::time_input::TimeInput;

const ID: &str = "TEST123";
const EXPIRY: &str = "30-DEC-2099";

// ---- the script master ----

/// An NFO script master of NIFTY options expiring `expiry` at `strikes`: the CE of strike `s` has token `1s`, the PE
/// `2s` (strike 150: `1150` and `2150`), plus a future and another symbol.
fn nfo_text(strikes: &[u32], expiry: &str) -> String {
    let mut text = String::from(
        "Exchange,Token,LotSize,Symbol,TradingSymbol,Expiry,Instrument,OptionType,StrikePrice,TickSize,\n\
         NFO,9001,65,NIFTY,NIFTYFUT,30-DEC-2099,FUTIDX,XX,0,0.10,\n\
         NFO,9002,15,BANKNIFTY,BANKNIFTYX,30-DEC-2099,OPTIDX,CE,50000,0.05,\n",
    );
    for s in strikes {
        for (kind, digit) in [("PE", 2), ("CE", 1)] {
            text.push_str(&format!(
                "NFO,{digit}{s},65,NIFTY,NIFTY{s}{kind},{expiry},OPTIDX,{kind},{s},0.05,\n"
            ));
        }
    }
    text
}

fn strikes_100_to_200() -> Vec<u32> {
    (10..=20).map(|i| i * 10).collect()
}

/// A loopback HTTP server answering every request with the NFO zip (fresh: `Last-Modified` now) and counting them.
struct Http {
    base: String,
    count: Arc<Mutex<usize>>,
    task: JoinHandle<()>,
}

impl Http {
    async fn start(text: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let count = Arc::new(Mutex::new(0));
        let seen = count.clone();
        let body = zip_of(&[("NFO_symbols.txt", text.as_bytes())]);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                *seen.lock().unwrap() += 1;
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let date = utc_now().format("%a, %d %b %Y %H:%M:%S GMT");
                let mut reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nLast-Modified: {date}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .into_bytes();
                reply.extend_from_slice(&body);
                let _ = sock.write_all(&reply).await;
                let _ = sock.shutdown().await;
            }
        });
        Self { base, count, task }
    }

    fn count(&self) -> usize {
        *self.count.lock().unwrap()
    }
}

impl Drop for Http {
    fn drop(&mut self) {
        self.task.abort();
    }
}

// ---- events ----

/// What the handlers saw, in order, with a signal on every change.
struct Events {
    items: Mutex<Vec<String>>,
    tick: watch::Sender<usize>,
}

impl Events {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            items: Mutex::new(Vec::new()),
            tick: watch::Sender::new(0),
        })
    }

    fn push(&self, item: impl Into<String>) {
        self.items.lock().unwrap().push(item.into());
        self.tick.send_modify(|n| *n += 1);
    }

    fn all(&self) -> Vec<String> {
        self.items.lock().unwrap().clone()
    }

    /// Waits until `item` was seen; fails (never hangs) after 10 s.
    async fn until_has(&self, item: &str) {
        let mut rx = self.tick.subscribe();
        let seen = async {
            loop {
                if self.items.lock().unwrap().iter().any(|i| i == item) {
                    return;
                }
                rx.changed().await.unwrap();
            }
        };
        if within(seen).await.is_none() {
            panic!("{item} not seen: {:?}", self.all());
        }
    }
}

/// `fut`'s output, or `None` when it has not completed within 10 s (a regression fails instead of hanging).
async fn within<F: std::future::Future>(fut: F) -> Option<F::Output> {
    tokio::time::timeout(Duration::from_secs(10), fut)
        .await
        .ok()
}

impl Events {
    /// Waits until `item` was seen `count` times after the first `skip` items; fails after 10 s.
    async fn until_count_after(&self, skip: usize, item: &str, count: usize) {
        let mut rx = self.tick.subscribe();
        let seen = async {
            loop {
                let n = self
                    .items
                    .lock()
                    .unwrap()
                    .iter()
                    .skip(skip)
                    .filter(|i| *i == item)
                    .count();
                if n >= count {
                    return;
                }
                rx.changed().await.unwrap();
            }
        };
        if within(seen).await.is_none() {
            panic!("{item} not seen {count} times: {:?}", self.all());
        }
    }
}

/// A short text of a row: `<token>:<last price or ->`.
fn row_tag(row: &ChainRow) -> String {
    let lp = row
        .last_price
        .map_or_else(|| "-".to_owned(), |d| d.to_string());
    format!("{}:{lp}", row.token)
}

// ---- the rig ----

struct Rig {
    stream: AsyncTradeSmartStream,
    server: DuplexWsServer,
    http: Http,
    rest: Arc<MemoryTransport>,
    /// The script-master folder of the client's environment.
    folder: PathBuf,
}

fn config() -> ClientConfig {
    ClientConfig {
        ws_url: "ws://127.0.0.1:9/NorenWSAPI/".to_owned(),
        heartbeat_interval: Duration::from_secs(60),
        reconnect_backoff_base: Duration::from_millis(10),
        reconnect_backoff_cap: Duration::from_millis(20),
        ..ClientConfig::default()
    }
}

async fn rig_with(options: StreamOptions, text: String) -> Rig {
    let http = Http::start(text).await;
    let env = test_env();
    let folder = env.root().join("cache").join("tradesmart");
    let rest = MemoryTransport::new();
    let client = AsyncTradeSmart::with_deps(
        ID,
        ClientOptions::default()
            .config(ClientConfig {
                script_master_base_url: http.base.clone(),
                ..config()
            })
            .access_token("tok"),
        rest.clone(),
        Arc::new(env),
    )
    .unwrap();
    let (dial, rx) = DuplexDial::new();
    let creds = Credentials {
        client_id: ID.to_owned(),
        token: StreamToken::Plain(Secret::new("synthetic-stream-token")),
    };
    let stream =
        AsyncTradeSmartStream::with_deps(creds, config(), Arc::new(dial), options).unwrap();
    stream.set_script_client(client);
    Rig {
        stream,
        server: DuplexWsServer::new(rx),
        http,
        rest,
        folder,
    }
}

async fn rig(options: StreamOptions) -> Rig {
    rig_with(options, nfo_text(&strikes_100_to_200(), EXPIRY)).await
}

async fn start(rig: &mut Rig) -> WsPeer<DuplexStream> {
    let Rig { stream, server, .. } = rig;
    let (result, peer) = tokio::join!(stream.start(), async {
        let mut peer = server.accept().await;
        peer.auth_ok().await;
        peer
    });
    result.unwrap();
    peer
}

async fn stop(stream: &AsyncTradeSmartStream, peer: WsPeer<DuplexStream>) {
    tokio::join!(stream.stop(), peer.finish());
}

fn baseline() -> (Handle, usize) {
    let handle = Handle::current();
    let alive = handle.metrics().num_alive_tasks();
    (handle, alive)
}

/// The next subscription frame from the client (heartbeats skipped): its `t` and its keys (none for `o`).
async fn frame(peer: &mut WsPeer<DuplexStream>) -> (String, Vec<String>) {
    loop {
        let text = peer.recv_text().await;
        let tree = parse_json(text.as_bytes()).unwrap();
        let obj = object(&tree);
        let t = string(obj.get("t").unwrap()).to_owned();
        if t == "h" {
            continue;
        }
        let keys = obj.get("k").map_or_else(Vec::new, |k| {
            string(k).split('#').map(str::to_owned).collect()
        });
        return (t, keys);
    }
}

/// Sends an underlying (`NSE|26000`) tick at `lp`, waits until the stream has merged it, then until the automatic move
/// it may have started has finished: a move it did not start can no longer come after this returns.
async fn underlying_tick(
    stream: &AsyncTradeSmartStream,
    peer: &mut WsPeer<DuplexStream>,
    lp: &str,
) {
    let key: ScripKey = "NSE|26000".parse().unwrap();
    peer.send_text(&tick("tf", "NSE|26000", lp)).await;
    loop {
        let merged = stream
            .snapshot(&key)
            .unwrap()
            .is_some_and(|fields| fields.iter().any(|(k, v)| k == "lp" && v == lp));
        if merged {
            break;
        }
        tokio::task::yield_now().await;
    }
    stream.inner.delivery.chains.moves_settled().await;
}

/// Subscribes the orders as a fence and asserts that the next frame is that `o`: nothing else was sent before it.
async fn nothing_sent(stream: &AsyncTradeSmartStream, peer: &mut WsPeer<DuplexStream>) {
    stream.subscribe_orders().await.unwrap();
    assert_eq!(frame(peer).await, ("o".to_owned(), Vec::new()));
}

fn keys(list: &[&str]) -> Vec<String> {
    list.iter().map(|k| (*k).to_owned()).collect()
}

fn dec(n: i64) -> Decimal {
    Decimal::from(n)
}

fn decs(list: &[i64]) -> Vec<Decimal> {
    list.iter().copied().map(Decimal::from).collect()
}

fn expiry() -> NaiveDate {
    NaiveDate::from_ymd_opt(2099, 12, 30).unwrap()
}

fn tick(t: &str, key: &str, lp: &str) -> String {
    let (e, tk) = key.split_once('|').unwrap();
    format!(
        r#"{{"t":"{t}","e":"{e}","tk":"{tk}","lp":"{lp}","oi":"7","v":"9","c":"1.5","bp1":"{lp}","sp1":"9.9","poi":"6"}}"#
    )
}

/// Options recording every `on_update` as `update:<token>:<lp>:<on the dispatcher>`.
fn recording_updates(
    events: &Arc<Events>,
    stream: &Arc<Mutex<Option<AsyncTradeSmartStream>>>,
) -> OptionChainOptions {
    let events = events.clone();
    let stream = stream.clone();
    OptionChainOptions::default().on_update(move |_chain: LiveOptionChain, row: ChainRow| {
        let events = events.clone();
        let on_dispatcher = stream
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|s| s.inner.delivery.on_dispatcher());
        async move { events.push(format!("update:{}:{on_dispatcher}", row_tag(&row))) }
    })
}

// ---- building, reading, recentring, reconnecting and closing: no REST request ----

#[tokio::test]
async fn a_chain_sends_no_rest_request_while_built_read_recentred_reconnected_and_closed() {
    let mut rig = rig(StreamOptions::default()).await;
    let (handle, base) = baseline();
    let mut peer = start(&mut rig).await;
    let events = Events::new();
    let holder = Arc::new(Mutex::new(Some(rig.stream.clone())));

    let chain = rig
        .stream
        .option_chain(
            Exchange::Nfo,
            "nifty",
            recording_updates(&events, &holder)
                .strike(dec(150))
                .count(2),
        )
        .await
        .unwrap();
    // The window: two listed strikes at or below the pivot and two above, each with its CE and PE.
    assert_eq!(
        frame(&mut peer).await,
        (
            "t".to_owned(),
            keys(&[
                "NFO|1140", "NFO|2140", "NFO|1150", "NFO|2150", "NFO|1160", "NFO|2160", "NFO|1170",
                "NFO|2170"
            ])
        )
    );
    assert_eq!(chain.exchange(), Exchange::Nfo);
    assert_eq!(chain.symbol(), "nifty");
    assert_eq!(chain.expiry(), expiry());
    assert_eq!(chain.centre(), Some(dec(150)));
    assert_eq!(chain.strikes(), decs(&[140, 150, 160, 170]));
    let rows = chain.rows();
    assert_eq!(rows.len(), 8);
    assert_eq!(
        rows.iter()
            .map(|r| format!("{}{}", r.strike, r.option_type))
            .collect::<Vec<_>>(),
        [
            "140CE", "140PE", "150CE", "150PE", "160CE", "160PE", "170CE", "170PE"
        ]
    );
    assert!(
        rows.iter()
            .all(|r| r.last_price.is_none() && r.updated_at.is_none())
    );
    assert_eq!(rows[2].tradingsymbol, "NIFTY150CE");

    // Acknowledgements fill the rows; a feed changes them.
    peer.send_text(&tick("tk", "NFO|1160", "12.5")).await;
    peer.send_text(&tick("tf", "NFO|1160", "13")).await;
    events.until_has("update:1160:13:true").await;
    let row = chain
        .rows()
        .into_iter()
        .find(|r| r.token == "1160")
        .unwrap();
    assert_eq!(row.last_price, Some(dec(13)));
    assert_eq!(row.open_interest, Some(dec(7)));
    assert_eq!(row.volume, Some(dec(9)));
    assert_eq!(row.close, Decimal::from_str("1.5").ok());
    assert_eq!(row.bid, Some(dec(13)));
    assert_eq!(row.ask, Decimal::from_str("9.9").ok());
    assert_eq!(row.previous_open_interest, Some(dec(6)));
    let updated = row.updated_at.unwrap();
    assert_eq!(updated.offset().local_minus_utc(), 19_800);
    assert!(
        (utc_now() - updated.with_timezone(&Utc))
            .num_seconds()
            .abs()
            < 60
    );

    // An explicit recentre: the new contracts first, the dropped ones after; 160 and 170 keep their values.
    chain.recenter(dec(175)).await.unwrap();
    assert_eq!(
        frame(&mut peer).await,
        (
            "t".to_owned(),
            keys(&["NFO|1180", "NFO|2180", "NFO|1190", "NFO|2190"])
        )
    );
    assert_eq!(
        frame(&mut peer).await,
        (
            "u".to_owned(),
            keys(&["NFO|1140", "NFO|1150", "NFO|2140", "NFO|2150"])
        )
    );
    assert_eq!(chain.centre(), Some(dec(170)));
    assert_eq!(chain.strikes(), decs(&[160, 170, 180, 190]));
    assert_eq!(chain.rows()[0].last_price, Some(dec(13)));

    // A reconnect re-subscribes every held key once; the rows keep their values and their old time.
    let before = chain.rows()[0].updated_at;
    peer.drop_connection();
    let mut peer = rig.server.accept().await;
    peer.auth_ok().await;
    assert_eq!(
        frame(&mut peer).await,
        (
            "t".to_owned(),
            keys(&[
                "NFO|1160", "NFO|1170", "NFO|1180", "NFO|1190", "NFO|2160", "NFO|2170", "NFO|2180",
                "NFO|2190"
            ])
        )
    );
    assert_eq!(chain.rows()[0].last_price, Some(dec(13)));
    assert_eq!(chain.rows()[0].updated_at, before);

    // Closing releases every key it holds.
    chain.close().await;
    assert_eq!(
        frame(&mut peer).await,
        (
            "u".to_owned(),
            keys(&[
                "NFO|1160", "NFO|1170", "NFO|1180", "NFO|1190", "NFO|2160", "NFO|2170", "NFO|2180",
                "NFO|2190"
            ])
        )
    );
    assert!(chain.is_closed());
    chain.close().await; // idempotent
    assert_eq!(
        chain.rows()[0].last_price,
        Some(dec(13)),
        "a closed chain reads its last values"
    );
    nothing_sent(&rig.stream, &mut peer).await;

    assert_eq!(rig.rest.count(), 0, "no REST request");
    assert_eq!(rig.http.count(), 1, "one script-master download");
    *holder.lock().unwrap() = None;
    stop(&rig.stream, peer).await;
    assert_no_task_leak(&handle, base).await;
}

// ---- ticks, rows and on_update ----

#[tokio::test]
async fn ticks_update_rows_and_on_update_runs_on_the_dispatcher_after_the_clients_handler() {
    let events = Events::new();
    let e = events.clone();
    let options = StreamOptions::default().on_touchline(move |m: StreamMessage| {
        let e = e.clone();
        async move {
            if let StreamMessage::TouchlineFeed(f) = &m {
                e.push(format!(
                    "touchline:{}|{}",
                    f.exchange.as_deref().unwrap_or(""),
                    f.token.as_deref().unwrap_or("")
                ));
            }
        }
    });
    let mut rig = rig(options).await;
    let (handle, base) = baseline();
    let mut peer = start(&mut rig).await;
    let holder = Arc::new(Mutex::new(Some(rig.stream.clone())));
    rig.stream
        .subscribe_touchline(&["NFO|1150".parse().unwrap()])
        .await
        .unwrap();
    assert_eq!(
        frame(&mut peer).await,
        ("t".to_owned(), keys(&["NFO|1150"]))
    );

    let chain = rig
        .stream
        .option_chain(
            Exchange::Nfo,
            "NIFTY",
            recording_updates(&events, &holder)
                .strike(dec(151))
                .count(1),
        )
        .await
        .unwrap();
    // The client already holds NFO|1150: the chain sends t only for the others.
    assert_eq!(
        frame(&mut peer).await,
        ("t".to_owned(), keys(&["NFO|2150", "NFO|1160", "NFO|2160"]))
    );

    // A tick the client also holds: the client's handler first, then on_update, both on the dispatcher.
    peer.send_text(&tick("tf", "NFO|1150", "5")).await;
    // A tick only the chain holds: on_update alone; the client's handlers never see it.
    peer.send_text(&tick("tf", "NFO|2150", "6")).await;
    // A tick no one holds reaches the client (the fence).
    peer.send_text(&tick("tf", "NSE|99", "1")).await;
    events.until_has("touchline:NSE|99").await;
    events.until_has("update:2150:6:true").await;
    let all = events.all();
    let client = all.iter().position(|i| i == "touchline:NFO|1150").unwrap();
    let update = all.iter().position(|i| i == "update:1150:5:true").unwrap();
    assert!(client < update, "{all:?}");
    assert!(!all.iter().any(|i| i == "touchline:NFO|2150"), "{all:?}");

    let rows = chain.rows();
    assert_eq!(
        rows.iter().map(row_tag).collect::<Vec<_>>(),
        ["1150:5", "2150:6", "1160:-", "2160:-"]
    );
    assert!(rows[0].updated_at.is_some() && rows[2].updated_at.is_none());
    let snap = chain.snapshot();
    assert_eq!(snap.exchange, "NFO");
    assert_eq!(snap.tradingsymbol, "NIFTY");
    assert_eq!(snap.rows.len(), 2);
    assert_eq!(snap.missing, ["NIFTY160CE", "NIFTY160PE"]);
    assert_eq!(snap.fetched_at.offset().local_minus_utc(), 19_800);

    chain.close().await;
    assert_eq!(
        frame(&mut peer).await,
        ("u".to_owned(), keys(&["NFO|1160", "NFO|2150", "NFO|2160"]))
    );
    // After close no on_update runs.
    let count = events.all().len();
    peer.send_text(&tick("tf", "NFO|1150", "8")).await;
    peer.send_text(&tick("tf", "NSE|99", "2")).await;
    events
        .until_count_after(count, "touchline:NFO|1150", 1)
        .await;
    events.until_count_after(count, "touchline:NSE|99", 1).await;
    assert!(
        !events
            .all()
            .iter()
            .skip(count)
            .any(|i| i.starts_with("update:")),
        "{:?}",
        events.all()
    );
    assert_eq!(rig.rest.count(), 0);
    *holder.lock().unwrap() = None;
    stop(&rig.stream, peer).await;
    assert_no_task_leak(&handle, base).await;
}

// ---- refusals before anything is downloaded or subscribed ----

#[tokio::test]
async fn invalid_arguments_are_refused_before_anything_is_downloaded_or_subscribed() {
    let mut rig = rig(StreamOptions::default()).await;
    let (handle, base) = baseline();
    let mut peer = start(&mut rig).await;
    let strike = || OptionChainOptions::default().strike(dec(150));
    let cases: Vec<(&str, Exchange, &str, OptionChainOptions)> = vec![
        ("count", Exchange::Nfo, "NIFTY", strike().count(51)),
        ("count", Exchange::Nfo, "NIFTY", strike().count(0)),
        (
            "auto_recenter",
            Exchange::Nfo,
            "NIFTY",
            strike().auto_recenter(true),
        ),
        (
            "strike",
            Exchange::Nfo,
            "NIFTY",
            OptionChainOptions::default(),
        ),
        ("exchange", Exchange::Nse, "NIFTY", strike()),
        (
            "exchange",
            Exchange::Unknown("XYZ".to_owned()),
            "NIFTY",
            strike(),
        ),
        ("symbol", Exchange::Nfo, "  ", strike()),
        (
            "underlying",
            Exchange::Nfo,
            "NIFTY",
            strike().underlying("NSE22"),
        ),
        (
            "strike",
            Exchange::Nfo,
            "NIFTY",
            OptionChainOptions::default().strike(Price::text("abc")),
        ),
        (
            "expiry",
            Exchange::Nfo,
            "NIFTY",
            strike().expiry(TimeInput::text("not a date")),
        ),
    ];
    for (field, exchange, symbol, options) in cases {
        let err = rig
            .stream
            .option_chain(exchange, symbol, options)
            .await
            .unwrap_err();
        let Error::RequestValidation(rve) = &err else {
            panic!("{field}: {err:?}");
        };
        assert_eq!(rve.errors[0].loc, [field.to_owned()], "{err:?}");
    }
    assert_eq!(rig.http.count(), 0, "nothing downloaded");
    nothing_sent(&rig.stream, &mut peer).await;

    // A symbol with no contracts: refused after the download, nothing subscribed.
    let err = rig
        .stream
        .option_chain(
            Exchange::Nfo,
            "NIFTX",
            OptionChainOptions::default().strike(dec(150)),
        )
        .await
        .unwrap_err();
    assert!(err.is_request_validation(), "{err:?}");
    assert!(
        err.to_string().starts_with(
            "no option contracts for symbol \"NIFTX\" on NFO expiring the nearest unexpired expiry; option \
             symbols of NFO starting with \"N\": NIFTY"
        ),
        "{err}"
    );
    // An expiry not listed.
    let err = rig
        .stream
        .option_chain(
            Exchange::Nfo,
            "NIFTY",
            OptionChainOptions::default()
                .strike(dec(150))
                .expiry(NaiveDate::from_ymd_opt(2099, 12, 31).unwrap()),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("expiring 2099-12-31"), "{err}");
    nothing_sent(&rig.stream, &mut peer).await;
    assert_eq!(rig.rest.count(), 0);
    stop(&rig.stream, peer).await;
    assert_no_task_leak(&handle, base).await;
}

// ---- holders on close ----

#[tokio::test]
async fn closing_releases_only_the_keys_no_one_else_holds() {
    let mut rig = rig(StreamOptions::default()).await;
    let (handle, base) = baseline();
    let mut peer = start(&mut rig).await;
    rig.stream
        .subscribe_touchline(&["NFO|1150".parse().unwrap()])
        .await
        .unwrap();
    assert_eq!(frame(&mut peer).await.0, "t");
    let a = rig
        .stream
        .option_chain(
            Exchange::Nfo,
            "NIFTY",
            OptionChainOptions::default().strike(dec(150)).count(1),
        )
        .await
        .unwrap();
    assert_eq!(
        frame(&mut peer).await,
        ("t".to_owned(), keys(&["NFO|2150", "NFO|1160", "NFO|2160"]))
    );
    let b = rig
        .stream
        .option_chain(
            Exchange::Nfo,
            "NIFTY",
            OptionChainOptions::default().strike(dec(160)).count(1),
        )
        .await
        .unwrap();
    assert_eq!(
        frame(&mut peer).await,
        ("t".to_owned(), keys(&["NFO|1170", "NFO|2170"]))
    );
    let a2 = a.clone();
    a2.close().await;
    assert!(a.is_closed(), "clones share one chain");
    assert_eq!(
        frame(&mut peer).await,
        ("u".to_owned(), keys(&["NFO|2150"]))
    );
    b.close().await;
    assert_eq!(
        frame(&mut peer).await,
        (
            "u".to_owned(),
            keys(&["NFO|1160", "NFO|1170", "NFO|2160", "NFO|2170"])
        )
    );
    rig.stream
        .unsubscribe_touchline(&["NFO|1150".parse().unwrap()])
        .await
        .unwrap();
    assert_eq!(
        frame(&mut peer).await,
        ("u".to_owned(), keys(&["NFO|1150"]))
    );
    stop(&rig.stream, peer).await;
    assert_no_task_leak(&handle, base).await;
}

// ---- the first window from the underlying ----

#[tokio::test]
async fn without_a_strike_the_first_window_comes_from_the_underlyings_first_tick() {
    let mut rig = rig(StreamOptions::default()).await;
    let (handle, base) = baseline();
    let mut peer = start(&mut rig).await;
    let chain = rig
        .stream
        .option_chain(
            Exchange::Nfo,
            "NIFTY",
            OptionChainOptions::default()
                .underlying("nse|26000")
                .count(1),
        )
        .await
        .unwrap();
    assert_eq!(
        frame(&mut peer).await,
        ("t".to_owned(), keys(&["NSE|26000"]))
    );
    assert_eq!(chain.centre(), None);
    assert!(chain.rows().is_empty() && chain.strikes().is_empty());
    // A non-positive price is ignored.
    peer.send_text(&tick("tk", "NSE|26000", "0")).await;
    peer.send_text(&tick("tf", "NSE|26000", "156")).await;
    assert_eq!(
        frame(&mut peer).await,
        (
            "t".to_owned(),
            keys(&["NFO|1160", "NFO|2160", "NFO|1170", "NFO|2170"])
        )
    );
    assert_eq!(chain.centre(), Some(dec(160)));
    assert_eq!(chain.strikes(), decs(&[160, 170]));

    // A second chain on the same underlying: it is already held with a price, so its first window is in place when
    // the factory returns.
    let second = rig
        .stream
        .option_chain(
            Exchange::Nfo,
            "NIFTY",
            OptionChainOptions::default()
                .underlying("NSE|26000")
                .count(1),
        )
        .await
        .unwrap();
    assert_eq!(second.centre(), Some(dec(160)));
    assert_eq!(second.rows().len(), 4);
    nothing_sent(&rig.stream, &mut peer).await;
    second.close().await;
    nothing_sent(&rig.stream, &mut peer).await;
    chain.close().await;
    assert_eq!(
        frame(&mut peer).await,
        (
            "u".to_owned(),
            keys(&["NFO|1160", "NFO|1170", "NFO|2160", "NFO|2170", "NSE|26000"])
        )
    );
    stop(&rig.stream, peer).await;
    assert_no_task_leak(&handle, base).await;
}

// ---- the automatic recentre ----

#[tokio::test]
async fn auto_recenter_moves_at_most_once_per_5_seconds() {
    let mut rig = rig(StreamOptions::default()).await;
    let (handle, base) = baseline();
    let mut peer = start(&mut rig).await;
    let chain = rig
        .stream
        .option_chain(
            Exchange::Nfo,
            "NIFTY",
            OptionChainOptions::default()
                .strike(dec(150))
                .count(1)
                .underlying("NSE|26000")
                .auto_recenter(true),
        )
        .await
        .unwrap();
    assert_eq!(
        frame(&mut peer).await,
        (
            "t".to_owned(),
            keys(&["NFO|1150", "NFO|2150", "NFO|1160", "NFO|2160", "NSE|26000"])
        )
    );
    tokio::time::pause();
    // One listed strike away: no move.
    underlying_tick(&rig.stream, &mut peer, "162").await;
    nothing_sent(&rig.stream, &mut peer).await;
    // Two listed strikes away: a move to 170.
    underlying_tick(&rig.stream, &mut peer, "172").await;
    assert_eq!(
        frame(&mut peer).await,
        (
            "t".to_owned(),
            keys(&["NFO|1170", "NFO|2170", "NFO|1180", "NFO|2180"])
        )
    );
    assert_eq!(
        frame(&mut peer).await,
        (
            "u".to_owned(),
            keys(&["NFO|1150", "NFO|1160", "NFO|2150", "NFO|2160"])
        )
    );
    assert_eq!(chain.centre(), Some(dec(170)));
    // Again two strikes away (a tie between 190 and 200 takes 190), but within 5 seconds of the last try: nothing.
    tokio::time::advance(Duration::from_millis(4_900)).await;
    underlying_tick(&rig.stream, &mut peer, "195").await;
    nothing_sent(&rig.stream, &mut peer).await;
    assert_eq!(chain.centre(), Some(dec(170)));
    // Five seconds after the last try, on the next underlying tick: the move.
    tokio::time::advance(Duration::from_millis(100)).await;
    underlying_tick(&rig.stream, &mut peer, "194").await;
    assert_eq!(
        frame(&mut peer).await,
        (
            "t".to_owned(),
            keys(&["NFO|1190", "NFO|2190", "NFO|1200", "NFO|2200"])
        )
    );
    assert_eq!(
        frame(&mut peer).await,
        (
            "u".to_owned(),
            keys(&["NFO|1170", "NFO|1180", "NFO|2170", "NFO|2180"])
        )
    );
    assert_eq!(chain.centre(), Some(dec(190)));
    tokio::time::resume();
    chain.close().await;
    assert_eq!(frame(&mut peer).await.0, "u");
    stop(&rig.stream, peer).await;
    assert_no_task_leak(&handle, base).await;
}

// ---- the subscription limit ----

#[tokio::test]
async fn over_the_limit_a_chain_is_refused_and_the_receive_path_keeps_the_old_window() {
    let mut rig = rig(StreamOptions::default()).await;
    let (handle, base) = baseline();
    let mut peer = start(&mut rig).await;
    let others: Vec<ScripKey> = (1..=995)
        .map(|i| format!("NSE|{i}").parse().unwrap())
        .collect();
    rig.stream.subscribe_touchline(&others).await.unwrap();
    assert_eq!(frame(&mut peer).await.1.len(), 995);
    // 995 + 9 keys (four strikes, each with its CE and PE, and the underlying) is over 1000: refused, nothing sent.
    let err = rig
        .stream
        .option_chain(
            Exchange::Nfo,
            "NIFTY",
            OptionChainOptions::default()
                .strike(dec(150))
                .count(2)
                .underlying("NSE|26000"),
        )
        .await
        .unwrap_err();
    assert!(err.is_subscription_limit(), "{err:?}");
    nothing_sent(&rig.stream, &mut peer).await;

    // 995 + 5 is exactly the limit; an automatic move would need 4 more: refused in the receive path, logged at
    // WARNING, the old window kept.
    let (logs, _guard) = capture_logs();
    let chain = rig
        .stream
        .option_chain(
            Exchange::Nfo,
            "NIFTY",
            OptionChainOptions::default()
                .strike(dec(150))
                .count(1)
                .underlying("NSE|26000")
                .auto_recenter(true),
        )
        .await
        .unwrap();
    assert_eq!(frame(&mut peer).await.1.len(), 5);
    peer.send_text(&tick("tf", "NSE|26000", "180")).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !logs.text().contains("live option chain window not moved") {
        assert!(tokio::time::Instant::now() < deadline, "{}", logs.text());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        logs.text().contains(" WARN tradesmart.stream:"),
        "{}",
        logs.text()
    );
    assert_eq!(chain.centre(), Some(dec(150)));
    nothing_sent(&rig.stream, &mut peer).await;
    // An explicit recentre over the limit is raised to the caller, the chain unchanged.
    let err = chain.recenter(dec(190)).await.unwrap_err();
    assert!(err.is_subscription_limit(), "{err:?}");
    assert_eq!(chain.strikes(), decs(&[150, 160]));
    nothing_sent(&rig.stream, &mut peer).await;
    chain.close().await;
    assert_eq!(frame(&mut peer).await.0, "u");
    stop(&rig.stream, peer).await;
    assert_no_task_leak(&handle, base).await;
}

// ---- an explicit recentre reads the current script master ----

#[tokio::test]
async fn an_explicit_recenter_uses_the_current_script_master() {
    let mut rig = rig(StreamOptions::default()).await;
    let (handle, base) = baseline();
    let mut peer = start(&mut rig).await;
    let chain = rig
        .stream
        .option_chain(
            Exchange::Nfo,
            "NIFTY",
            OptionChainOptions::default().strike(dec(200)).count(1),
        )
        .await
        .unwrap();
    assert_eq!(
        frame(&mut peer).await,
        ("t".to_owned(), keys(&["NFO|1200", "NFO|2200"]))
    );
    // A refreshed file lists strike 210: the recentre uses it.
    let path = rig.folder.join("NFO_symbols.txt");
    let mut strikes = strikes_100_to_200();
    strikes.push(210);
    let later = SystemTime::now() + Duration::from_secs(60);
    write_cached(&path, &nfo_text(&strikes, EXPIRY), later);
    // 205 is as near to 200 as to 210: the lower one is the pivot, and 210 is the strike above it.
    chain.recenter(dec(205)).await.unwrap();
    assert_eq!(chain.strikes(), decs(&[200, 210]));
    assert_eq!(
        frame(&mut peer).await,
        ("t".to_owned(), keys(&["NFO|1210", "NFO|2210"]))
    );
    // A refreshed file without the expiry: refused, the chain unchanged.
    write_cached(
        &path,
        &nfo_text(&strikes, "27-DEC-2099"),
        later + Duration::from_secs(60),
    );
    let err = chain.recenter(dec(150)).await.unwrap_err();
    assert!(err.is_request_validation(), "{err:?}");
    assert!(err.to_string().contains("expiring 2099-12-30"), "{err}");
    assert_eq!(chain.strikes(), decs(&[200, 210]));
    nothing_sent(&rig.stream, &mut peer).await;
    assert_eq!(rig.http.count(), 1);
    assert_eq!(rig.rest.count(), 0);
    chain.close().await;
    assert_eq!(frame(&mut peer).await.0, "u");
    stop(&rig.stream, peer).await;
    assert_no_task_leak(&handle, base).await;
}

// ---- the stream's stop ----

#[tokio::test]
async fn stopping_the_stream_closes_its_chains_without_sending_u() {
    let mut rig = rig(StreamOptions::default()).await;
    let (handle, base) = baseline();
    let mut peer = start(&mut rig).await;
    let chain = rig
        .stream
        .option_chain(
            Exchange::Nfo,
            "NIFTY",
            OptionChainOptions::default().strike(dec(150)).count(1),
        )
        .await
        .unwrap();
    assert_eq!(frame(&mut peer).await.0, "t");
    peer.send_text(&tick("tk", "NFO|1150", "4")).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while chain.rows()[0].last_price.is_none() {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let (_, frames) = tokio::join!(rig.stream.stop(), async {
        let mut frames = Vec::new();
        loop {
            match peer.recv().await {
                Received::Text(t) => frames.push(t),
                Received::End => return frames,
                _ => {}
            }
        }
    });
    assert!(
        frames.iter().all(|f| !f.starts_with(r#"{"t":"u""#)),
        "{frames:?}"
    );
    assert!(chain.is_closed());
    chain.close().await;
    assert_eq!(chain.rows()[0].last_price, Some(dec(4)));
    let err = chain.recenter(dec(160)).await.unwrap_err();
    assert_eq!(err.contract_name(), "TradeSmartError");
    let err = rig
        .stream
        .option_chain(
            Exchange::Nfo,
            "NIFTY",
            OptionChainOptions::default().strike(dec(150)),
        )
        .await
        .unwrap_err();
    assert_eq!(err.contract_name(), "TradeSmartError");
    assert_eq!(rig.rest.count(), 0);
    assert_no_task_leak(&handle, base).await;
}

// ---- a chain closed by its own first on_update before the factory returned ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chain_closed_by_its_first_on_update_before_the_factory_returns_is_returned_closed() {
    let mut rig = rig(StreamOptions::default()).await;
    let (handle, base) = baseline();
    let mut peer = start(&mut rig).await;
    let held = Arc::new(Notify::new());
    let go_on = Arc::new(Notify::new());
    {
        let held = held.clone();
        let go_on = go_on.clone();
        rig.stream.set_after_chain_held(move || {
            let held = held.clone();
            let go_on = go_on.clone();
            async move {
                held.notify_one();
                go_on.notified().await;
            }
        });
    }
    let closed_by_update = Arc::new(Notify::new());
    let signal = closed_by_update.clone();
    let options = OptionChainOptions::default()
        .strike(dec(150))
        .count(1)
        .on_update(move |chain: LiveOptionChain, _row: ChainRow| {
            let signal = signal.clone();
            async move {
                chain.close().await;
                signal.notify_one();
            }
        });
    let stream = rig.stream.clone();
    let factory =
        tokio::spawn(async move { stream.option_chain(Exchange::Nfo, "NIFTY", options).await });
    within(held.notified())
        .await
        .expect("the first window was never held");
    assert_eq!(within(frame(&mut peer)).await.unwrap().0, "t");
    // The first tick reaches on_update before the factory returned; on_update closes the chain.
    peer.send_text(&tick("tk", "NFO|1150", "4")).await;
    within(closed_by_update.notified())
        .await
        .expect("on_update never closed the chain");
    go_on.notify_one();
    let chain = within(factory)
        .await
        .expect("the factory never returned")
        .unwrap()
        .expect("a chain its own on_update closed is returned, not an error");
    assert!(chain.is_closed());
    assert_eq!(within(frame(&mut peer)).await.unwrap().0, "u");
    nothing_sent(&rig.stream, &mut peer).await;
    stop(&rig.stream, peer).await;
    assert_no_task_leak(&handle, base).await;
}

// ---- the stream's last clone dropped with a chain open ----

#[tokio::test]
async fn a_chain_does_not_keep_its_stream_alive() {
    let mut rig = rig(StreamOptions::default()).await;
    let (handle, base) = baseline();
    let mut peer = start(&mut rig).await;
    let chain = rig
        .stream
        .option_chain(
            Exchange::Nfo,
            "NIFTY",
            OptionChainOptions::default().strike(dec(150)).count(1),
        )
        .await
        .unwrap();
    assert_eq!(frame(&mut peer).await.0, "t");
    let Rig { stream, .. } = rig;
    drop(stream);
    // The stream stops on its own once its last clone is gone; the chain is closed with it.
    while !matches!(peer.recv().await, Received::End) {}
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !chain.is_closed() {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    chain.close().await;
    drop(chain);
    assert_no_task_leak(&handle, base).await;
}

// ---- a stream from the environment: its chains' own script-master client ----

/// A stream built by `from_env` makes its chains' client itself, from its configuration and environment, over a
/// transport that refuses every REST request: the chain downloads the script master into that environment's cache
/// folder and subscribes its window.
#[tokio::test]
async fn a_stream_from_the_environment_builds_its_chains_from_its_own_script_master() {
    let http = Http::start(nfo_text(&strikes_100_to_200(), EXPIRY)).await;
    let ws = crate::testsupport::ws_server::LoopbackWsServer::bind().await;
    let mut env = test_env();
    env.set("TRADESMART_CLIENT_ID", ID);
    env.set("TRADESMART_ACCESS_TOKEN", "synthetic-stream-token");
    let folder = env.root().join("cache").join("tradesmart");
    let options = StreamOptions::default().config(ClientConfig {
        ws_url: ws.url(),
        script_master_base_url: http.base.clone(),
        ..config()
    });
    let stream = AsyncTradeSmartStream::from_env_deps(options, Arc::new(env)).unwrap();
    let (result, mut peer) = tokio::join!(stream.start(), async {
        let mut peer = ws.accept().await;
        peer.auth_ok().await;
        peer
    });
    result.unwrap();
    let chain = within(stream.option_chain(
        Exchange::Nfo,
        "NIFTY",
        OptionChainOptions::default().strike(dec(150)).count(1),
    ))
    .await
    .expect("the factory never returned")
    .unwrap();
    assert_eq!(chain.strikes(), decs(&[150, 160]));
    assert_eq!(http.count(), 1);
    assert!(
        folder.read_dir().is_ok_and(|mut d| d.next().is_some()),
        "nothing cached in the environment's folder"
    );
    let subscribed = within(peer.recv_text()).await.unwrap();
    assert!(subscribed.starts_with(r#"{"t":"t","k":""#), "{subscribed}");
    chain.close().await;
    tokio::join!(stream.stop(), peer.finish());
}
