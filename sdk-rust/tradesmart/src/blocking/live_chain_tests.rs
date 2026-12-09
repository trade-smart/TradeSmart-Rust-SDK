//! The blocking live option chain (contract §9.9) over a loopback WebSocket server in real time: its
//! script master read through the blocking client's row cache, no REST request; `on_update` a plain closure on the
//! `tradesmart-dispatch` thread; a chain closed from outside (its keys released, no `on_update` after `close()`
//! returns) and one closed by its own `on_update`; and the method parity with the async chain.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures_util::future::BoxFuture;
use http::HeaderMap;
use tokio::net::TcpStream;
use tokio::runtime::Runtime;

use super::{LiveOptionChain, OptionChainOptions, StreamOptions, TradeSmart, TradeSmartStream};
use crate::client::{AsyncTradeSmart, ClientOptions};
use crate::config::ClientConfig;
use crate::instruments::download::Fetch;
use crate::models::Exchange;
use crate::net::failure::TransportFailure;
use crate::net::transport::RawResponse;
use crate::price::Price;
use crate::stream::ChainRow;
use crate::testsupport::memory_transport::MemoryTransport;
use crate::testsupport::script_master::zip_of;
use crate::testsupport::test_env;
use crate::testsupport::ws_server::{LoopbackWsServer, WsPeer};

const ID: &str = "TEST123";
const TOKEN: &str = "synthetic-stream-token";
const WAIT: Duration = Duration::from_secs(10);

/// An NFO script master of NIFTY options at strikes 100..=200 (step 10): the CE of strike `s` has token `1s`, the PE
/// `2s`.
fn nfo_text() -> String {
    let mut text = String::from(
        "Exchange,Token,LotSize,Symbol,TradingSymbol,Expiry,Instrument,OptionType,StrikePrice,TickSize,\n\
         NFO,9001,65,NIFTY,NIFTYFUT,30-DEC-2099,FUTIDX,XX,0,0.10,\n",
    );
    for s in (10..=20).map(|i| i * 10) {
        for (kind, digit) in [("PE", 2), ("CE", 1)] {
            text.push_str(&format!(
                "NFO,{digit}{s},65,NIFTY,NIFTY{s}{kind},30-DEC-2099,OPTIDX,{kind},{s},0.05,\n"
            ));
        }
    }
    text
}

/// Answers every script-master download with the NFO zip, counting them.
struct ZipFetch(AtomicUsize);

impl Fetch for ZipFetch {
    fn fetch(
        &self,
        _: String,
        _: HeaderMap,
    ) -> BoxFuture<'static, Result<RawResponse, TransportFailure>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        let body = zip_of(&[("NFO_symbols.txt", nfo_text().as_bytes())]);
        Box::pin(async move {
            Ok(RawResponse {
                status: 200,
                headers: HeaderMap::new(),
                body: Bytes::from(body),
            })
        })
    }
}

fn tick(key: &str, lp: &str) -> String {
    let (e, tk) = key.split_once('|').unwrap();
    format!(r#"{{"t":"tf","e":"{e}","tk":"{tk}","lp":"{lp}"}}"#)
}

#[derive(Default)]
struct Events {
    items: Mutex<Vec<String>>,
    changed: Condvar,
}

impl Events {
    fn push(&self, item: impl Into<String>) {
        self.items.lock().unwrap().push(item.into());
        self.changed.notify_all();
    }

    fn all(&self) -> Vec<String> {
        self.items.lock().unwrap().clone()
    }

    fn until_has(&self, item: &str) {
        let items = self.items.lock().unwrap();
        let (items, timeout) = self
            .changed
            .wait_timeout_while(items, WAIT, |items| !items.iter().any(|i| i == item))
            .unwrap();
        assert!(!timeout.timed_out(), "{item} not seen; seen {items:?}");
    }
}

/// A blocking client whose REST must stay unused, its script master answered in memory, a stream built from it, and
/// a loopback WebSocket server on the test's own runtime.
struct Rig {
    rt: Runtime,
    server: Arc<LoopbackWsServer>,
    client: TradeSmart,
    rest: Arc<MemoryTransport>,
    fetch: Arc<ZipFetch>,
}

impl Rig {
    fn new() -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let server = Arc::new(rt.block_on(LoopbackWsServer::bind()));
        let rest = MemoryTransport::new();
        let options = ClientOptions::default()
            .config(ClientConfig {
                base_url: "http://127.0.0.1:1/api".to_owned(),
                ws_url: server.url(),
                ..ClientConfig::default()
            })
            .access_token(TOKEN);
        let client =
            AsyncTradeSmart::with_deps(ID, options, rest.clone(), Arc::new(test_env())).unwrap();
        let fetch = Arc::new(ZipFetch(AtomicUsize::new(0)));
        client.scripts().set_fetch(fetch.clone());
        Self {
            rt,
            server,
            client: TradeSmart::wrap(client).unwrap(),
            rest,
            fetch,
        }
    }

    /// The started stream and the server side.
    fn start(&self, options: StreamOptions) -> (TradeSmartStream, WsPeer<TcpStream>) {
        let stream = TradeSmartStream::from_client(&self.client, options).unwrap();
        let server = self.server.clone();
        let peer = self.rt.spawn(async move {
            let mut peer = server.accept().await;
            peer.auth_ok().await;
            peer
        });
        stream.start().unwrap();
        (stream, self.rt.block_on(peer).unwrap())
    }

    /// Options whose `on_touchline` records the `NSE|22` ticks in `seen` (the fence of [`Rig::fence`]).
    fn fenced(seen: &Arc<Events>) -> StreamOptions {
        let seen = seen.clone();
        StreamOptions::default().on_touchline(move |m| {
            if let crate::stream::StreamMessage::TouchlineFeed(f) = m {
                if f.token.as_deref() == Some("22") {
                    let lp = f.last_price.map(|d| d.to_string()).unwrap_or_default();
                    seen.push(format!("fence:{lp}"));
                }
            }
        })
    }

    /// Subscribes the stream to the fence instrument `NSE|22` (its frame read by the server).
    fn hold_fence(&self, stream: &TradeSmartStream, peer: &mut WsPeer<TcpStream>) {
        stream
            .subscribe_touchline(&["NSE|22".parse().unwrap()])
            .unwrap();
        assert_eq!(self.recv(peer), r#"{"t":"t","k":"NSE|22"}"#);
    }

    /// Sends a fence tick `n` and waits until its handler ran: every message the server sent before it has been
    /// dispatched (handlers run in arrival order).
    fn fence(&self, peer: &mut WsPeer<TcpStream>, seen: &Events, n: u32) {
        self.send(peer, &tick("NSE|22", &n.to_string()));
        seen.until_has(&format!("fence:{n}"));
    }

    fn send(&self, peer: &mut WsPeer<TcpStream>, text: &str) {
        self.rt.block_on(peer.send_text(text));
    }

    fn recv(&self, peer: &mut WsPeer<TcpStream>) -> String {
        loop {
            let text = self.rt.block_on(peer.recv_text());
            if text != r#"{"t":"h"}"# {
                return text;
            }
        }
    }

    /// Ends the test: the stream closed while the server completes the handshake, then the client.
    fn finish(self, stream: &TradeSmartStream, peer: WsPeer<TcpStream>) {
        let finished = self.rt.spawn(peer.finish());
        stream.close();
        self.rt.block_on(finished).unwrap();
        assert_eq!(self.rest.count(), 0, "no REST request");
        self.client.close();
    }
}

/// A row as `<token>:<last price>`.
fn row_tag(row: &ChainRow) -> String {
    let lp = row
        .last_price
        .map_or_else(|| "-".to_owned(), |d| d.to_string());
    format!("{}:{lp}", row.token)
}

#[test]
fn a_blocking_live_chain_receives_ticks_on_the_dispatch_thread_and_closes_cleanly() {
    let rig = Rig::new();
    let fences = Arc::new(Events::default());
    let (stream, mut peer) = rig.start(Rig::fenced(&fences));
    let events = Arc::new(Events::default());
    let ev = events.clone();
    let options = OptionChainOptions::default()
        .strike(Price::from(150))
        .count(1)
        .on_update(move |chain: &LiveOptionChain, row: &ChainRow| {
            let thread = std::thread::current().name().unwrap_or("").to_owned();
            ev.push(format!("{}@{thread}:{}", row_tag(row), chain.rows().len()));
        });
    let chain = stream
        .option_chain(Exchange::Nfo, "NIFTY", options)
        .unwrap();
    assert_eq!(chain.symbol(), "NIFTY");
    assert_eq!(chain.centre(), Some(150.into()));
    assert_eq!(chain.strikes(), [150.into(), 160.into()]);
    let subscribed = rig.recv(&mut peer);
    assert!(subscribed.starts_with(r#"{"t":"t","k":""#), "{subscribed}");
    for key in ["NFO|1150", "NFO|2150", "NFO|1160", "NFO|2160"] {
        assert!(subscribed.contains(key), "{subscribed}");
    }
    rig.hold_fence(&stream, &mut peer);
    rig.send(&mut peer, &tick("NFO|1150", "12.5"));
    events.until_has("1150:12.5@tradesmart-dispatch:4");
    assert_eq!(
        chain
            .rows()
            .iter()
            .find(|r| r.token == "1150")
            .and_then(|r| r.last_price)
            .map(|d| d.to_string()),
        Some("12.5".to_owned())
    );
    chain.close();
    assert!(chain.is_closed());
    let released = rig.recv(&mut peer);
    assert!(released.starts_with(r#"{"t":"u","k":""#), "{released}");
    // No on_update after close() returned: a tick of its contract, then a fence tick whose handler runs after every
    // handler of the earlier tick.
    rig.send(&mut peer, &tick("NFO|1150", "13.5"));
    rig.fence(&mut peer, &fences, 1);
    assert_eq!(events.all(), ["1150:12.5@tradesmart-dispatch:4"]);
    chain.close();
    assert_eq!(rig.fetch.0.load(Ordering::SeqCst), 1, "one download");
    #[cfg(target_os = "linux")]
    let runtime = stream
        .runtime()
        .run(
            async {
                Ok(std::path::PathBuf::from("/proc")
                    .join(std::fs::read_link("/proc/thread-self").unwrap()))
            },
            super::runtime::Lost::Read("test"),
        )
        .unwrap();
    rig.finish(&stream, peer);
    // The stream and the client closed: no thread of theirs is left.
    #[cfg(target_os = "linux")]
    assert!(
        super::stream_tests::gone_within(&runtime),
        "the runtime thread is still running"
    );
}

#[test]
fn a_chain_closed_by_its_own_on_update_stops_at_once() {
    let rig = Rig::new();
    let fences = Arc::new(Events::default());
    let (stream, mut peer) = rig.start(Rig::fenced(&fences));
    let events = Arc::new(Events::default());
    let ev = events.clone();
    let options = OptionChainOptions::default()
        .strike(Price::from(150))
        .count(1)
        .on_update(move |chain: &LiveOptionChain, row: &ChainRow| {
            chain.close();
            ev.push(format!("{}:closed={}", row_tag(row), chain.is_closed()));
        });
    let chain = stream
        .option_chain(Exchange::Nfo, "NIFTY", options)
        .unwrap();
    let _subscribed = rig.recv(&mut peer);
    rig.hold_fence(&stream, &mut peer);
    rig.send(&mut peer, &tick("NFO|1150", "12.5"));
    events.until_has("1150:12.5:closed=true");
    assert!(chain.is_closed());
    let released = rig.recv(&mut peer);
    assert!(released.starts_with(r#"{"t":"u","k":""#), "{released}");
    rig.send(&mut peer, &tick("NFO|1160", "20"));
    rig.fence(&mut peer, &fences, 1);
    assert_eq!(events.all(), ["1150:12.5:closed=true"]);
    rig.finish(&stream, peer);
}

#[test]
fn the_blocking_and_async_chains_have_the_same_methods() {
    use super::blocking_tests::pinned_methods;
    for (blocking, asynchronous) in [
        ("blocking::LiveOptionChain", "LiveOptionChain"),
        ("blocking::OptionChainOptions", "OptionChainOptions"),
    ] {
        let expected = pinned_methods(asynchronous);
        assert!(
            expected.contains("close") || expected.contains("count"),
            "{expected:?}"
        );
        assert_eq!(pinned_methods(blocking), expected, "{blocking}");
    }
}

#[test]
fn the_blocking_chain_reports_its_series_recentres_and_shows_its_settings() {
    let rig = Rig::new();
    let (stream, mut peer) = rig.start(StreamOptions::default());
    let expiry = chrono::NaiveDate::from_ymd_opt(2099, 12, 30).unwrap();
    let options = OptionChainOptions::default()
        .expiry(expiry)
        .strike(Price::from(150))
        .count(1)
        .auto_recenter(false)
        .on_update(|_: &LiveOptionChain, _: &ChainRow| {});
    let shown = format!("{options:?}");
    assert!(shown.contains("count: 1"), "{shown}");
    assert!(shown.contains("on_update: true"), "{shown}");
    let by_underlying = format!(
        "{:?}",
        OptionChainOptions::default().underlying("NSE|26000")
    );
    assert!(by_underlying.contains("NSE|26000"), "{by_underlying}");
    assert!(
        by_underlying.contains("on_update: false"),
        "{by_underlying}"
    );
    assert!(shown.contains("auto_recenter: false"), "{shown}");
    let chain = stream
        .option_chain(Exchange::Nfo, "NIFTY", options)
        .unwrap();
    let _subscribed = rig.recv(&mut peer);
    assert_eq!(chain.exchange(), Exchange::Nfo);
    assert_eq!(chain.expiry(), expiry);
    assert!(!chain.is_closed());
    // No tick yet: the snapshot has no values and names every contract as missing.
    let snapshot = chain.snapshot();
    assert_eq!(snapshot.tradingsymbol, "NIFTY");
    assert!(snapshot.rows.is_empty(), "{snapshot:?}");
    assert_eq!(snapshot.missing.len(), 4, "{snapshot:?}");
    let shown = format!("{chain:?}");
    assert!(shown.contains("NIFTY"), "{shown}");
    // A recentre to a disjoint window subscribes the new keys and releases the old ones.
    chain.recenter(Price::from(170)).unwrap();
    assert_eq!(chain.centre(), Some(170.into()));
    assert_eq!(chain.strikes(), [170.into(), 180.into()]);
    let mut frames = [rig.recv(&mut peer), rig.recv(&mut peer)];
    frames.sort();
    assert!(frames[0].starts_with(r#"{"t":"t","k":""#), "{frames:?}");
    assert!(frames[1].starts_with(r#"{"t":"u","k":""#), "{frames:?}");
    // The subscribe frame names the new window's contracts, the unsubscribe frame the old one's.
    for key in ["NFO|1170", "NFO|2170", "NFO|1180", "NFO|2180"] {
        assert!(frames[0].contains(key), "{key} not in {frames:?}");
        assert!(!frames[1].contains(key), "{key} in {frames:?}");
    }
    for key in ["NFO|1150", "NFO|2150", "NFO|1160", "NFO|2160"] {
        assert!(frames[1].contains(key), "{key} not in {frames:?}");
        assert!(!frames[0].contains(key), "{key} in {frames:?}");
    }
    chain.close();
    let _released = rig.recv(&mut peer);
    // A recentre of a closed chain is refused with the closed-chain error.
    let err = chain.recenter(Price::from(150)).unwrap_err();
    assert_eq!(err.contract_name(), "TradeSmartError", "{err}");
    assert!(err.to_string().contains("closed"), "{err}");
    assert!(format!("{chain:?}").contains("NIFTY"));
    rig.finish(&stream, peer);
}
