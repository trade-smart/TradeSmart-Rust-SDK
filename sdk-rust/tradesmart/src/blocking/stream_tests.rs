//! The blocking stream (contract §9.8) over a loopback WebSocket server in real time: handlers on the
//! `tradesmart-dispatch` thread; a handler that subscribes, places a blocking order and stops its own stream; a slow
//! handler that never delays the heartbeats; a panicking handler; the refusals inside a handler; an outside close that
//! bounds a handler that never returns; `messages()` as a blocking iterator; the 10 s bound of a hop; and `close()`
//! joining the dispatcher and runtime threads.

use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use tokio::net::TcpStream;
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

use super::{StreamOptions, TradeSmart, TradeSmartStream};
use crate::client::{AsyncTradeSmart, ClientOptions, PlaceOrderParams};
use crate::config::ClientConfig;
use crate::error::Error;
use crate::models::{Exchange, OrderType, Product, StreamState, TransactionType};
use crate::price::Price;
use crate::stream::{ScripKey, StreamMessage};
use crate::testsupport::memory_transport::{MemReply, MemoryTransport};
use crate::testsupport::test_env;
use crate::testsupport::ws_server::{LoopbackWsServer, Received, WsPeer};

const ID: &str = "TEST123";
const TOKEN: &str = "synthetic-stream-token";
const WAIT: Duration = Duration::from_secs(10);

fn tf(lp: usize) -> String {
    format!(r#"{{"t":"tf","e":"NSE","tk":"22","lp":"{lp}"}}"#)
}

fn key(text: &str) -> ScripKey {
    text.parse().unwrap()
}

/// A message as `<t>:<lp>` (feeds) or its `t`.
fn tag(msg: &StreamMessage) -> String {
    match msg {
        StreamMessage::TouchlineFeed(feed) => format!(
            "tf:{}",
            feed.last_price.map(|p| p.to_string()).unwrap_or_default()
        ),
        other => other.message_type().to_owned(),
    }
}

// ---- events recorded from any thread ----

#[derive(Default)]
struct Events {
    items: Mutex<Vec<String>>,
    changed: Condvar,
}

impl Events {
    fn new() -> Arc<Self> {
        Arc::default()
    }

    fn push(&self, item: impl Into<String>) {
        self.items.lock().unwrap().push(item.into());
        self.changed.notify_all();
    }

    fn all(&self) -> Vec<String> {
        self.items.lock().unwrap().clone()
    }

    /// Waits (at most [`WAIT`]) until `pred` holds.
    fn until(&self, pred: impl Fn(&[String]) -> bool) {
        let items = self.items.lock().unwrap();
        let (items, timeout) = self
            .changed
            .wait_timeout_while(items, WAIT, |items| !pred(items))
            .unwrap();
        assert!(!timeout.timed_out(), "still waiting; seen {items:?}");
    }

    fn until_has(&self, item: &str) {
        self.until(|items| items.iter().any(|i| i == item));
    }
}

// ---- the server side, on a runtime of the test's own ----

/// A loopback WebSocket server driven from the test's thread.
struct Ws {
    rt: Runtime,
    server: Arc<LoopbackWsServer>,
}

impl Ws {
    fn new() -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let server = Arc::new(rt.block_on(LoopbackWsServer::bind()));
        Self { rt, server }
    }

    fn config(&self) -> ClientConfig {
        ClientConfig {
            ws_url: self.server.url(),
            ..ClientConfig::default()
        }
    }

    fn options(&self) -> StreamOptions {
        StreamOptions::default()
            .access_token(TOKEN)
            .config(self.config())
    }

    /// Accepts the next connection and its login, in the background.
    fn accept(&self) -> JoinHandle<WsPeer<TcpStream>> {
        let server = self.server.clone();
        self.rt.spawn(async move {
            let mut peer = server.accept().await;
            peer.auth_ok().await;
            peer
        })
    }

    /// Starts `stream` against this server; returns the server side.
    fn start(&self, stream: &TradeSmartStream) -> WsPeer<TcpStream> {
        let peer = self.accept();
        stream.start().unwrap();
        self.rt.block_on(peer).unwrap()
    }

    fn send(&self, peer: &mut WsPeer<TcpStream>, text: &str) {
        self.rt.block_on(peer.send_text(text));
    }

    /// Answers heartbeats in the background until the client sends anything else.
    fn answer_heartbeats(&self, mut peer: WsPeer<TcpStream>) -> JoinHandle<Received> {
        self.rt
            .spawn(async move { peer.answer_heartbeats_until_other().await })
    }

    /// Completes the close handshake in the background.
    fn finish(&self, peer: WsPeer<TcpStream>) -> JoinHandle<()> {
        self.rt.spawn(peer.finish())
    }
}

/// A blocking client over the in-memory transport, every order answered with one id.
fn order_client() -> (TradeSmart, Arc<MemoryTransport>) {
    let transport = MemoryTransport::new();
    transport.set_fallback(MemReply::ok(
        r#"{"stat":"Ok","norenordno":"26111000000001"}"#,
    ));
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

fn order() -> PlaceOrderParams {
    PlaceOrderParams::new(
        Exchange::Nse,
        "TESTCO-EQ",
        1,
        TransactionType::Buy,
        Product::Mis,
        OrderType::Limit,
    )
    .price(Price::text("101.10"))
}

// ---- the type ----

#[test]
fn the_stream_is_send_sync_clone_and_its_debug_shows_no_token() {
    fn assert_send_sync_clone<T: Send + Sync + Clone + 'static>() {}
    assert_send_sync_clone::<TradeSmartStream>();
    // Also at the crate root, like `TradeSmart`.
    assert_send_sync_clone::<crate::TradeSmartStream>();
    assert_send_sync_clone::<StreamOptions>();
    let ws = Ws::new();
    let stream = TradeSmartStream::new(ID, ws.options()).unwrap();
    let shown = format!("{stream:?}");
    assert_eq!(
        shown,
        r#"TradeSmartStream { client_id: "TEST123", environment: production, state: DISCONNECTED }"#
    );
    let options = format!("{:?}", ws.options().on_touchline(|_m: StreamMessage| {}));
    assert!(!options.contains(TOKEN), "{options}");
    assert!(options.contains("on_touchline"), "{options}");
    stream.close();
}

#[test]
fn new_needs_a_token() {
    let err = TradeSmartStream::new(ID, StreamOptions::default()).unwrap_err();
    assert!(err.is_configuration(), "{err}");
}

// ---- handlers ----

#[test]
fn handlers_run_one_at_a_time_on_the_dispatch_thread() {
    let ws = Ws::new();
    let events = Events::new();
    let (e1, e2) = (events.clone(), events.clone());
    let options = ws
        .options()
        .on_touchline(move |m: StreamMessage| {
            let thread = std::thread::current().name().unwrap_or("").to_owned();
            e1.push(format!("{}@{thread}", tag(&m)));
        })
        .on_state_change(move |s: StreamState| {
            let thread = std::thread::current().name().unwrap_or("").to_owned();
            e2.push(format!("{}@{thread}", s.as_str()));
        });
    let stream = TradeSmartStream::new(ID, options).unwrap();
    let mut peer = ws.start(&stream);
    ws.send(&mut peer, &tf(1));
    ws.send(&mut peer, &tf(2));
    events.until_has("tf:2@tradesmart-dispatch");
    let finished = ws.finish(peer);
    stream.close();
    ws.rt.block_on(finished).unwrap();
    assert_eq!(
        events.all(),
        [
            "CONNECTING@tradesmart-dispatch",
            "AUTHENTICATING@tradesmart-dispatch",
            "CONNECTED@tradesmart-dispatch",
            "tf:1@tradesmart-dispatch",
            "tf:2@tradesmart-dispatch",
            "CLOSED@tradesmart-dispatch",
        ]
    );
}

#[test]
fn a_handler_subscribes_places_a_blocking_order_and_stops_its_own_stream() {
    let ws = Ws::new();
    let events = Events::new();
    let (client, transport) = order_client();
    let slot: Arc<OnceLock<TradeSmartStream>> = Arc::new(OnceLock::new());
    let (ev, s, orders) = (events.clone(), slot.clone(), client.clone());
    let options = ws.options().on_touchline(move |_m: StreamMessage| {
        let stream = s.get().unwrap();
        let sub = stream.subscribe_touchline(&[key("NSE|23")]);
        ev.push(format!("subscribe:{}", sub.is_ok()));
        let id = orders
            .place_order(order())
            .unwrap_or_else(|e| format!("error {e}"));
        ev.push(format!("order:{id}"));
        let before = Instant::now();
        stream.stop();
        ev.push(format!(
            "stopped:{}",
            before.elapsed() < Duration::from_millis(500)
        ));
    });
    let stream = TradeSmartStream::from_client(&client, options).unwrap();
    slot.set(stream.clone()).unwrap();
    let mut peer = ws.start(&stream);
    ws.send(&mut peer, &tf(1));
    assert_eq!(
        ws.rt.block_on(peer.recv_text()),
        r#"{"t":"t","k":"NSE|23"}"#
    );
    assert_eq!(ws.rt.block_on(peer.recv()), Received::Close);
    let finished = ws.finish(peer);
    assert_eq!(stream.run_forever().map_err(|e| e.to_string()), Ok(()));
    ws.rt.block_on(finished).unwrap();
    assert_eq!(
        events.all(),
        ["subscribe:true", "order:26111000000001", "stopped:true"]
    );
    assert_eq!(transport.count(), 1);
    assert_eq!(stream.state(), StreamState::Closed);
    stream.close();
    client.close();
}

#[test]
fn a_slow_handler_never_delays_the_heartbeats() {
    let ws = Ws::new();
    let events = Events::new();
    let slot: Arc<OnceLock<TradeSmartStream>> = Arc::new(OnceLock::new());
    let (ev, s) = (events.clone(), slot.clone());
    let options = StreamOptions::default()
        .access_token(TOKEN)
        .config(ClientConfig {
            heartbeat_interval: Duration::from_millis(100),
            ..ws.config()
        })
        .on_touchline(move |_m: StreamMessage| {
            let stream = s.get().unwrap();
            let before = stream.heartbeat_acks();
            std::thread::sleep(Duration::from_millis(500));
            let during = stream.heartbeat_acks() - before;
            ev.push(format!("acks:{}", during >= 3));
        });
    let stream = TradeSmartStream::new(ID, options).unwrap();
    slot.set(stream.clone()).unwrap();
    let mut peer = ws.start(&stream);
    ws.send(&mut peer, &tf(1));
    let answering = ws.answer_heartbeats(peer);
    events.until(|items| !items.is_empty());
    assert_eq!(events.all(), ["acks:true"]);
    stream.close();
    assert_eq!(ws.rt.block_on(answering).unwrap(), Received::Close);
}

#[test]
fn a_panicking_handler_goes_to_on_error_and_the_stream_continues() {
    let ws = Ws::new();
    let events = Events::new();
    let (e1, e2) = (events.clone(), events.clone());
    let options = ws
        .options()
        .on_touchline(move |m: StreamMessage| {
            let tag = tag(&m);
            assert_ne!(tag, "tf:1", "synthetic handler failure");
            e1.push(tag);
        })
        .on_error(move |err: Error| e2.push(format!("error:{}", err.contract_name())));
    let stream = TradeSmartStream::new(ID, options).unwrap();
    let mut peer = ws.start(&stream);
    ws.send(&mut peer, &tf(1));
    ws.send(&mut peer, &tf(2));
    events.until_has("tf:2");
    assert_eq!(events.all(), ["error:TradeSmartError", "tf:2"]);
    let finished = ws.finish(peer);
    stream.close();
    ws.rt.block_on(finished).unwrap();
}

#[test]
fn run_forever_and_messages_are_refused_inside_a_handler() {
    let ws = Ws::new();
    let events = Events::new();
    let slot: Arc<OnceLock<TradeSmartStream>> = Arc::new(OnceLock::new());
    let (ev, s) = (events.clone(), slot.clone());
    let options = ws.options().on_message(move |_m: StreamMessage| {
        let stream = s.get().unwrap();
        let err = stream.run_forever().unwrap_err();
        ev.push(format!("run_forever:{}:{err}", err.contract_name()));
        let mut taker = stream.messages();
        let first = taker.next().unwrap().unwrap_err();
        ev.push(format!("messages:{}", first.contract_name()));
        ev.push(format!("then:{}", taker.next().is_none()));
    });
    let stream = TradeSmartStream::new(ID, options).unwrap();
    slot.set(stream.clone()).unwrap();
    let mut peer = ws.start(&stream);
    ws.send(&mut peer, &tf(1));
    events.until_has("then:true");
    assert_eq!(
        events.all(),
        [
            "run_forever:TradeSmartError:run_forever() cannot be called from a stream handler",
            "messages:TradeSmartError",
            "then:true"
        ]
    );
    let finished = ws.finish(peer);
    stream.close();
    ws.rt.block_on(finished).unwrap();
}

#[test]
fn an_outside_close_bounds_a_handler_that_never_returns() {
    let ws = Ws::new();
    let events = Events::new();
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let (ev, gate) = (events.clone(), release.clone());
    let options = ws.options().on_touchline(move |m: StreamMessage| {
        ev.push(tag(&m));
        let (open, cv) = &*gate;
        let _open = cv.wait_while(open.lock().unwrap(), |o| !*o).unwrap();
        ev.push("released");
    });
    let stream = TradeSmartStream::new(ID, options).unwrap();
    let mut peer = ws.start(&stream);
    ws.send(&mut peer, &tf(1));
    events.until_has("tf:1");
    let finished = ws.finish(peer);
    let started = Instant::now();
    stream.close();
    // The async stop's 2 s for the handler, then up to 2 s more for its thread.
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(stream.state(), StreamState::Closed);
    ws.rt.block_on(finished).unwrap();
    // The handler is let go: it finishes on its own thread, which then ends.
    *release.0.lock().unwrap() = true;
    release.1.notify_all();
    events.until_has("released");
}

// ---- messages() ----

#[test]
fn messages_is_a_blocking_iterator_that_ends_after_stop() {
    let ws = Ws::new();
    let stream = TradeSmartStream::new(ID, ws.options()).unwrap();
    let mut peer = ws.start(&stream);
    let mut messages = stream.messages();
    let mut second = stream.messages();
    let refused = second.next().unwrap().unwrap_err();
    assert!(refused.is_configuration(), "{refused}");
    assert!(second.next().is_none());
    ws.send(&mut peer, &tf(1));
    ws.send(&mut peer, &tf(2));
    let first: Vec<String> = messages
        .by_ref()
        .take(2)
        .map(|m| tag(&m.unwrap()))
        .collect();
    assert_eq!(first, ["tf:1", "tf:2"]);
    let finished = ws.finish(peer);
    stream.stop();
    assert!(messages.next().is_none());
    ws.rt.block_on(finished).unwrap();
    stream.close();
}

// ---- the hop's bound ----

#[test]
fn a_hop_waits_at_most_its_bound() {
    let ws = Ws::new();
    let stream = TradeSmartStream::new(ID, ws.options()).unwrap();
    let started = Instant::now();
    let err = stream
        .hop(
            Box::pin(std::future::pending::<Result<(), Error>>()),
            Some(test_bound(50)),
        )
        .unwrap_err();
    assert!(err.is_request_timeout(), "{err}");
    assert_eq!(err.to_string(), "on the runtime: 0.05s");
    assert!(started.elapsed() < Duration::from_secs(2));
    stream.close();
}

fn test_bound(ms: u64) -> super::stream::Bound {
    super::stream::Bound {
        wait: Duration::from_millis(ms),
        message: "on the runtime: {timeout}s",
        inline_message: "inline: {timeout}s",
    }
}

/// A hop made inside a handler runs inline on the async dispatcher, where it cannot be cancelled;
/// its timeout says so, and a result that arrives after the caller gave up goes to the clean-up.
#[test]
fn an_inline_hop_that_times_out_says_so_and_cleans_up_its_late_result() {
    let ws = Ws::new();
    let events = Events::new();
    let slot: Arc<OnceLock<TradeSmartStream>> = Arc::new(OnceLock::new());
    let (ev, s) = (events.clone(), slot.clone());
    let options = ws.options().on_touchline(move |_m: StreamMessage| {
        let stream = s.get().unwrap();
        let late = ev.clone();
        let err = stream
            .hop_with(
                Box::pin(async {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    Ok(42u32)
                }),
                Some(test_bound(50)),
                Some(Box::new(move |value: u32| {
                    late.push(format!("orphan:{value}"));
                    Box::pin(async {}) as BoxFuture<'static, ()>
                })),
            )
            .unwrap_err();
        ev.push(format!("err:{err}"));
    });
    let stream = TradeSmartStream::new(ID, options).unwrap();
    slot.set(stream.clone()).unwrap();
    let mut peer = ws.start(&stream);
    ws.send(&mut peer, &tf(1));
    // Each on its own (their order depends on timing, not on the rule).
    events.until_has("err:inline: 0.05s");
    events.until_has("orphan:42");
    assert_eq!(events.all().len(), 2, "{:?}", events.all());
    let finished = ws.finish(peer);
    stream.close();
    ws.rt.block_on(finished).unwrap();
}

/// A handler the async stop gave up on, which then ends within the thread's own 2 s, is joined.
#[cfg(target_os = "linux")]
#[test]
fn close_joins_a_handler_that_ends_soon_after_it_was_given_up_on() {
    let ws = Ws::new();
    let events = Events::new();
    let dispatch: Arc<OnceLock<std::path::PathBuf>> = Arc::new(OnceLock::new());
    let (ev, d) = (events.clone(), dispatch.clone());
    let options = ws.options().on_touchline(move |_m: StreamMessage| {
        let _ = d.set(this_thread());
        ev.push("started");
        std::thread::sleep(Duration::from_millis(2500));
        ev.push("ended");
    });
    let stream = TradeSmartStream::new(ID, options).unwrap();
    let mut peer = ws.start(&stream);
    ws.send(&mut peer, &tf(1));
    events.until_has("started");
    let finished = ws.finish(peer);
    stream.close();
    assert_eq!(events.all(), ["started", "ended"]);
    let dispatch = dispatch.get().unwrap();
    assert!(gone_within(dispatch), "the dispatch thread was not joined");
    ws.rt.block_on(finished).unwrap();
}

// ---- close joins the threads ----

/// The `/proc/<pid>/task/<tid>` folder of the calling thread.
#[cfg(target_os = "linux")]
fn this_thread() -> std::path::PathBuf {
    std::path::PathBuf::from("/proc").join(std::fs::read_link("/proc/thread-self").unwrap())
}

/// Whether the thread folder `dir` (`/proc/<pid>/task/<tid>`) is gone within about 1 s: under load the kernel can
/// remove a joined thread's folder a moment after the join returns.
#[cfg(target_os = "linux")]
pub(super) fn gone_within(dir: &std::path::Path) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    loop {
        if !dir.exists() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn close_joins_the_dispatch_and_runtime_threads() {
    let ws = Ws::new();
    let dispatch: Arc<OnceLock<std::path::PathBuf>> = Arc::new(OnceLock::new());
    let seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (d, s) = (dispatch.clone(), seen.clone());
    let options = ws.options().on_connect(move || {
        let _ = d.set(this_thread());
        s.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let stream = TradeSmartStream::new(ID, options).unwrap();
    let runtime = stream
        .runtime()
        .run(
            async { Ok(this_thread()) },
            super::runtime::Lost::Read("test"),
        )
        .unwrap();
    let peer = ws.start(&stream);
    let deadline = Instant::now() + WAIT;
    while !seen.load(std::sync::atomic::Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "on_connect never ran");
        std::thread::sleep(Duration::from_millis(5));
    }
    let dispatch = dispatch.get().unwrap().clone();
    assert_eq!(
        std::fs::read_to_string(dispatch.join("comm"))
            .unwrap()
            .trim(),
        "tradesmart-disp"
    );
    assert_eq!(
        std::fs::read_to_string(runtime.join("comm"))
            .unwrap()
            .trim(),
        "tradesmart-rt"
    );
    let finished = ws.finish(peer);
    stream.close();
    assert!(
        gone_within(&dispatch),
        "the dispatch thread is still running"
    );
    assert!(gone_within(&runtime), "the runtime thread is still running");
    ws.rt.block_on(finished).unwrap();
    // Idempotent, and every later call is refused.
    stream.close();
    assert!(stream.subscribe_orders().is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn a_stream_from_a_client_keeps_the_runtime_until_both_are_closed() {
    let ws = Ws::new();
    let (client, _) = order_client();
    let stream = TradeSmartStream::from_client(&client, ws.options()).unwrap();
    let runtime = stream
        .runtime()
        .run(
            async { Ok(this_thread()) },
            super::runtime::Lost::Read("test"),
        )
        .unwrap();
    let peer = ws.start(&stream);
    client.close();
    assert!(runtime.exists(), "the stream still needs the runtime");
    assert_eq!(stream.state(), StreamState::Connected);
    let finished = ws.finish(peer);
    stream.close();
    assert!(gone_within(&runtime), "the runtime thread is still running");
    ws.rt.block_on(finished).unwrap();
}

// ---- the two streams cannot drift ----

#[test]
fn the_blocking_and_async_streams_have_the_same_methods() {
    let asynchronous = super::blocking_tests::pinned_methods("AsyncTradeSmartStream");
    assert!(
        asynchronous.contains("subscribe_touchline"),
        "{asynchronous:?}"
    );
    assert_eq!(
        super::blocking_tests::pinned_methods("TradeSmartStream"),
        asynchronous
    );
}

/// A handler that records `<name>:<message type>`.
fn recorder(
    events: &Arc<Events>,
    name: &'static str,
) -> impl Fn(StreamMessage) + Send + Sync + 'static {
    let events = events.clone();
    move |m: StreamMessage| events.push(format!("{name}:{}", m.message_type()))
}

/// The next frame the server reads that is not a heartbeat.
fn frame(ws: &Ws, peer: &mut WsPeer<TcpStream>) -> String {
    loop {
        let text = ws.rt.block_on(peer.recv_text());
        if text != r#"{"t":"h"}"# {
            return text;
        }
    }
}

#[test]
fn every_blocking_subscription_call_sends_its_frame_and_each_typed_handler_gets_its_message() {
    let ws = Ws::new();
    let events = Events::new();
    let token = crate::auth::AccessToken::new(TOKEN, crate::client::utc_now()).unwrap();
    let options = StreamOptions::default()
        .token(token)
        .config(ws.config())
        .on_message(recorder(&events, "message"))
        .on_touchline(recorder(&events, "touchline"))
        .on_depth(recorder(&events, "depth"))
        .on_order_update(recorder(&events, "order"))
        .on_position(recorder(&events, "position"))
        .on_reconnect(|| {})
        .on_error(|_e: Error| {})
        .on_disconnect({
            let e = events.clone();
            move || e.push("disconnect")
        })
        .on_connect({
            let e = events.clone();
            move || e.push("connect")
        });
    let shown = format!("{options:?}");
    for name in [
        "on_depth",
        "on_order_update",
        "on_position",
        "on_disconnect",
        "on_reconnect",
    ] {
        assert!(shown.contains(name), "{shown}");
    }
    assert!(shown.contains("<set>") && !shown.contains(TOKEN), "{shown}");
    let stream = TradeSmartStream::new(ID, options).unwrap();
    let mut peer = ws.start(&stream);
    let k = [key("NSE|22")];
    type Call<'a> = (&'a str, &'a dyn Fn() -> Result<(), Error>, &'a str);
    let calls: [Call<'_>; 8] = [
        (
            "t",
            &|| stream.subscribe_touchline(&k),
            r#"{"t":"t","k":"NSE|22"}"#,
        ),
        (
            "u",
            &|| stream.unsubscribe_touchline(&k),
            r#"{"t":"u","k":"NSE|22"}"#,
        ),
        (
            "d",
            &|| stream.subscribe_depth(&k),
            r#"{"t":"d","k":"NSE|22"}"#,
        ),
        (
            "ud",
            &|| stream.unsubscribe_depth(&k),
            r#"{"t":"ud","k":"NSE|22"}"#,
        ),
        (
            "o",
            &|| stream.subscribe_orders(),
            r#"{"t":"o","actid":"TEST123"}"#,
        ),
        ("uo", &|| stream.unsubscribe_orders(), r#"{"t":"uo"}"#),
        (
            "p",
            &|| stream.subscribe_positions(),
            r#"{"t":"p","uid":"TEST123"}"#,
        ),
        ("up", &|| stream.unsubscribe_positions(), r#"{"t":"up"}"#),
    ];
    for (name, call, expected) in calls {
        call().unwrap();
        assert_eq!(frame(&ws, &mut peer), expected, "{name}");
    }
    // An invalid key is refused before anything is sent.
    let bad = ScripKey::new(Exchange::Unknown("XX".into()), "1");
    assert!(
        stream
            .subscribe_touchline(&[bad])
            .unwrap_err()
            .is_request_validation()
    );
    for text in [
        tf(7),
        r#"{"t":"df","e":"NSE","tk":"22","bp1":"1156.05"}"#.to_owned(),
        r#"{"t":"om","norenordno":"1","status":"OPEN"}"#.to_owned(),
        r#"{"t":"pm","child_orders":[]}"#.to_owned(),
    ] {
        ws.send(&mut peer, &text);
    }
    events.until_has("position:pm");
    let seen = events.all();
    for expected in [
        "connect",
        "message:tf",
        "touchline:tf",
        "message:df",
        "depth:df",
        "message:om",
        "order:om",
        "message:pm",
        "position:pm",
    ] {
        assert!(
            seen.iter().any(|i| i == expected),
            "{expected} not in {seen:?}"
        );
    }
    assert_eq!(stream.reconnect_count(), 0);
    assert_eq!(stream.client_id(), ID);
    // The merged fields of the feed are readable, a key that never arrived has none, a bad key is refused.
    let fields = stream.snapshot(&key("NSE|22")).unwrap().unwrap();
    assert!(
        fields.contains(&("lp".to_owned(), "7".to_owned())),
        "{fields:?}"
    );
    assert_eq!(stream.snapshot(&key("NSE|99")).unwrap(), None);
    let bad = ScripKey::new(Exchange::Nse, "2 2");
    assert!(stream.snapshot(&bad).unwrap_err().is_request_validation());
    let finished = ws.finish(peer);
    stream.close();
    ws.rt.block_on(finished).unwrap();
    events.until_has("disconnect");
}

#[test]
fn a_messages_iterator_taken_outside_is_refused_when_read_inside_a_handler() {
    // Options without a token show it unset.
    let unset = format!("{:?}", StreamOptions::default());
    assert!(unset.contains("<unset>"), "{unset}");
    let ws = Ws::new();
    let events = Events::new();
    let taker: Arc<Mutex<Option<super::Messages>>> = Arc::new(Mutex::new(None));
    let (ev, slot) = (events.clone(), taker.clone());
    let options = ws.options().on_message(move |_m: StreamMessage| {
        let mut messages = slot.lock().unwrap().take().unwrap();
        let first = messages.next().unwrap().unwrap_err();
        ev.push(format!(
            "inside:{}:{}",
            first.contract_name(),
            first
                .to_string()
                .contains("messages() cannot be read inside a stream handler")
        ));
        ev.push(format!("then:{}", messages.next().is_none()));
    });
    let stream = TradeSmartStream::new(ID, options).unwrap();
    let messages = stream.messages();
    assert!(format!("{messages:?}").starts_with("Messages"));
    *taker.lock().unwrap() = Some(messages);
    let mut peer = ws.start(&stream);
    ws.send(&mut peer, &tf(1));
    events.until_has("then:true");
    assert_eq!(events.all(), ["inside:TradeSmartError:true", "then:true"]);
    let finished = ws.finish(peer);
    stream.close();
    ws.rt.block_on(finished).unwrap();
}
