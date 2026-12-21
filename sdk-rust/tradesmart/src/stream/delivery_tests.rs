//! The public async stream end to end (contract §9.6–9.8) over the in-memory duplex dialer, in virtual
//! time on a `current_thread` runtime: handlers in the contract's order, one at a time; (a handler that
//! panics, awaits forever, or calls `stop`, `subscribe_touchline`, an order or `run_forever` from inside) and Review
//! Focus 4 (a `messages()` taker dropped early, never polled, taken twice; the terminal error last; the end after
//! `stop()`; handlers first). Every test ends with the task-leak check, called from the test's own future.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures_util::StreamExt;
use tokio::io::DuplexStream;
use tokio::runtime::Handle;
use tokio::sync::{Notify, watch};

use super::backlog::wire_of;
use super::dial::DuplexDial;
use super::engine::{Credentials, StreamToken};
use super::{AsyncTradeSmartStream, ScripKey, StreamMessage, StreamOptions};
use crate::auth::AccessToken;
use crate::client::{AsyncTradeSmart, ClientOptions, PlaceOrderParams};
use crate::config::ClientConfig;
use crate::error::Error;
use crate::models::{Exchange, OrderType, Product, StreamState, TransactionType};
use crate::price::Price;
use crate::raw::RawValue;
use crate::secret::Secret;
use crate::testsupport::memory_transport::{MemReply, MemoryTransport};
use crate::testsupport::ws_server::{DuplexWsServer, Received, WsPeer};
use crate::testsupport::{FakeEnv, assert_no_task_leak, capture_logs, logged, test_env};

const HK: &str = r#"{"t":"hk","ft":"1730966400"}"#;
const HEARTBEAT: &str = r#"{"t":"h"}"#;
const TOKEN: &str = "synthetic-stream-token";
const ID: &str = "TEST123";

// ---- events recorded by the handlers ----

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

    async fn until(&self, pred: impl Fn(&[String]) -> bool) {
        let mut rx = self.tick.subscribe();
        loop {
            if pred(&self.items.lock().unwrap()) {
                return;
            }
            rx.changed().await.unwrap();
        }
    }

    async fn until_has(&self, item: &str) {
        self.until(|items| items.iter().any(|i| i == item)).await;
    }
}

/// A message as a short text: its `t`, then its `lp` (feeds), `norenordno` (orders) or nothing.
fn tag(msg: &StreamMessage) -> String {
    let wire = wire_of(msg);
    let field = ["lp", "norenordno"].iter().find_map(|k| match wire.get(k) {
        Some(RawValue::String(s)) => Some(s.clone()),
        _ => None,
    });
    match field {
        Some(f) => format!("{}:{f}", msg.message_type()),
        None => msg.message_type().to_owned(),
    }
}

fn tf(lp: usize) -> String {
    format!(r#"{{"t":"tf","e":"NSE","tk":"22","lp":"{lp}"}}"#)
}

/// One frame of `ws_messages.json`.
fn fixture(name: &str) -> String {
    let root = crate::models::tests::fixture("ws_messages.json");
    crate::testsupport::object(&root)
        .get(name)
        .unwrap()
        .to_json_string()
}

// ---- rigs ----

fn config(change: impl FnOnce(&mut ClientConfig)) -> ClientConfig {
    let mut cfg = ClientConfig {
        ws_url: "ws://127.0.0.1:9/NorenWSAPI/".to_owned(),
        ..ClientConfig::default()
    };
    change(&mut cfg);
    cfg
}

fn creds() -> Credentials {
    Credentials {
        client_id: ID.to_owned(),
        token: StreamToken::Plain(Secret::new(TOKEN)),
    }
}

struct Rig {
    stream: AsyncTradeSmartStream,
    server: DuplexWsServer,
    dial: Arc<DuplexDial>,
}

fn rig_with(cfg: ClientConfig, options: StreamOptions) -> Rig {
    let (dial, rx) = DuplexDial::new();
    let dial = Arc::new(dial);
    let stream = AsyncTradeSmartStream::with_deps(creds(), cfg, dial.clone(), options).unwrap();
    Rig {
        stream,
        server: DuplexWsServer::new(rx),
        dial,
    }
}

fn rig(options: StreamOptions) -> Rig {
    rig_with(config(|_| {}), options)
}

/// Starts the stream; returns the server side.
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

/// Stops the stream while the server completes the close handshake.
async fn stop(stream: &AsyncTradeSmartStream, peer: WsPeer<DuplexStream>) {
    tokio::join!(stream.stop(), peer.finish());
}

fn baseline() -> (Handle, usize) {
    let handle = Handle::current();
    let alive = handle.metrics().num_alive_tasks();
    (handle, alive)
}

fn key(text: &str) -> ScripKey {
    text.parse().unwrap()
}

/// Options recording every handler, each as `<handler>:<tag>`.
fn recording(events: &Arc<Events>) -> StreamOptions {
    let e = |name: &'static str| {
        let events = events.clone();
        move |m: StreamMessage| {
            let events = events.clone();
            async move { events.push(format!("{name}:{}", tag(&m))) }
        }
    };
    let (e1, e2, e3, e4, e5) = (
        events.clone(),
        events.clone(),
        events.clone(),
        events.clone(),
        events.clone(),
    );
    StreamOptions::default()
        .on_message(e("message"))
        .on_touchline(e("touchline"))
        .on_depth(e("depth"))
        .on_order_update(e("order"))
        .on_position(e("position"))
        .on_state_change(move |s: StreamState| {
            let e1 = e1.clone();
            async move { e1.push(format!("state:{}", s.as_str())) }
        })
        .on_connect(move || {
            let e2 = e2.clone();
            async move { e2.push("connect") }
        })
        .on_disconnect(move || {
            let e3 = e3.clone();
            async move { e3.push("disconnect") }
        })
        .on_reconnect(move || {
            let e4 = e4.clone();
            async move { e4.push("reconnect") }
        })
        .on_error(move |err: Error| {
            let e5 = e5.clone();
            async move { e5.push(format!("error:{}:{err}", err.contract_name())) }
        })
}

// ---- the type ----

#[test]
fn the_stream_is_send_sync_clone_and_its_futures_are_send() {
    fn assert_send_sync_clone<T: Send + Sync + Clone + 'static>() {}
    fn assert_send<F: std::future::Future + Send>(_: F) {}
    fn assert_stream<
        S: futures_core::Stream<Item = Result<StreamMessage, Error>> + Send + Unpin,
    >(
        _: &S,
    ) {
    }
    assert_send_sync_clone::<AsyncTradeSmartStream>();
    let rig = rig(StreamOptions::default());
    let s = &rig.stream;
    assert_send(s.start());
    assert_send(s.stop());
    assert_send(s.close());
    assert_send(s.run_forever());
    assert_send(s.subscribe_touchline(&[]));
    assert_stream(&s.messages());
}

#[test]
fn debug_shows_the_client_id_and_state_never_the_token() {
    let rig = rig(StreamOptions::default().access_token("not-this-one"));
    let shown = format!("{:?}", rig.stream);
    assert_eq!(
        shown,
        r#"AsyncTradeSmartStream { client_id: "TEST123", environment: production, state: DISCONNECTED }"#
    );
    let options = format!("{:?}", StreamOptions::default().access_token(TOKEN));
    assert!(!options.contains(TOKEN), "{options}");
}

#[test]
fn the_default_start_bound_is_twice_the_auth_timeout_plus_5_s() {
    assert_eq!(
        super::start_timeout(Duration::from_secs(10)),
        Duration::from_secs(25)
    );
    assert_eq!(super::start_timeout(Duration::MAX), Duration::MAX);
}

// ---- constructors ----

#[tokio::test]
async fn new_needs_exactly_one_token_and_a_client_id() {
    let err = AsyncTradeSmartStream::new(ID, StreamOptions::default()).unwrap_err();
    assert!(err.is_configuration(), "{err}");
    assert!(err.to_string().contains("No access token"), "{err}");
    let err =
        AsyncTradeSmartStream::new(ID, StreamOptions::default().access_token("  ")).unwrap_err();
    assert!(err.is_configuration(), "{err}");
    let both = StreamOptions::default()
        .access_token(TOKEN)
        .token(AccessToken::new(TOKEN, crate::client::utc_now()).unwrap());
    assert!(
        AsyncTradeSmartStream::new(ID, both)
            .unwrap_err()
            .is_configuration()
    );
    assert!(
        AsyncTradeSmartStream::new("", StreamOptions::default().access_token(TOKEN))
            .unwrap_err()
            .is_configuration()
    );
    let bad = StreamOptions::default()
        .access_token("tok\u{7f}en")
        .config(config(|_| {}));
    assert!(
        AsyncTradeSmartStream::new(ID, bad)
            .unwrap_err()
            .is_configuration()
    );
    let ok = AsyncTradeSmartStream::new(ID, StreamOptions::default().access_token(TOKEN)).unwrap();
    assert_eq!(ok.client_id(), ID);
    assert_eq!(ok.state(), StreamState::Disconnected);
    ok.close().await;
    assert_eq!(ok.state(), StreamState::Closed);
}

#[tokio::test]
async fn from_env_reads_the_client_id_and_token_and_names_the_login_without_one() {
    let mut env = test_env();
    env.set("TRADESMART_CLIENT_ID", ID);
    env.set("TRADESMART_ACCESS_TOKEN", TOKEN);
    let stream =
        AsyncTradeSmartStream::from_env_deps(StreamOptions::default(), Arc::new(env)).unwrap();
    assert_eq!(stream.client_id(), ID);
    stream.close().await;
    let err = AsyncTradeSmartStream::from_env_deps(StreamOptions::default(), Arc::new(test_env()))
        .unwrap_err();
    assert!(err.is_configuration(), "{err}");
    assert!(err.to_string().contains("login"), "{err}");
}

fn memory_client(options: ClientOptions) -> (AsyncTradeSmart, Arc<MemoryTransport>) {
    let transport = MemoryTransport::new();
    let options = options.config(ClientConfig {
        base_url: "http://127.0.0.1:1/api".to_owned(),
        ws_url: "ws://127.0.0.1:9/NorenWSAPI/".to_owned(),
        ..ClientConfig::default()
    });
    let env: Arc<FakeEnv> = Arc::new(test_env());
    let client = AsyncTradeSmart::with_deps(ID, options, transport.clone(), env).unwrap();
    (client, transport)
}

#[tokio::test]
async fn from_client_takes_the_client_id_token_and_config() {
    let (client, _) = memory_client(ClientOptions::default().access_token(TOKEN));
    let stream = AsyncTradeSmartStream::from_client(&client, StreamOptions::default()).unwrap();
    assert_eq!(stream.client_id(), ID);
    stream.close().await;

    let (no_token, _) = memory_client(ClientOptions::default());
    let err = AsyncTradeSmartStream::from_client(&no_token, StreamOptions::default()).unwrap_err();
    assert!(err.is_authentication(), "{err}");

    let issued = crate::client::utc_now() - chrono::TimeDelta::days(3);
    let (expired, _) =
        memory_client(ClientOptions::default().token(AccessToken::new(TOKEN, issued).unwrap()));
    let err = AsyncTradeSmartStream::from_client(&expired, StreamOptions::default()).unwrap_err();
    assert!(err.is_authentication(), "{err}");
    assert!(
        err.to_string().starts_with("Access token expired at"),
        "{err}"
    );
}

// ---- handlers (§9.8) ----

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn handlers_run_in_the_contract_order_one_at_a_time() {
    let (handle, base) = baseline();
    let events = Events::new();
    let running = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    let (r, m) = (running.clone(), most.clone());
    let ev = events.clone();
    // on_message is slow: the typed handler of the same message waits for it, and so does the next message.
    let options = recording(&events).on_message(move |msg: StreamMessage| {
        let (r, m, ev) = (r.clone(), m.clone(), ev.clone());
        async move {
            let now = r.fetch_add(1, Ordering::SeqCst) + 1;
            m.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(1)).await;
            ev.push(format!("message:{}", tag(&msg)));
            r.fetch_sub(1, Ordering::SeqCst);
        }
    });
    let mut rig = rig(options);
    let mut peer = start(&mut rig).await;
    for name in ["tk", "tf", "dk", "df", "om", "pk", "pm"] {
        peer.send_text(&fixture(name)).await;
    }
    events.until_has("position:pm").await;
    stop(&rig.stream, peer).await;
    assert_eq!(most.load(Ordering::SeqCst), 1, "one handler at a time");
    assert_eq!(
        events.all(),
        [
            "state:CONNECTING",
            "state:AUTHENTICATING",
            "state:CONNECTED",
            "connect",
            "message:tk:1156.00",
            "touchline:tk:1156.00",
            "message:tf:1156.50",
            "touchline:tf:1156.50",
            "message:dk:1156.00",
            "depth:dk:1156.00",
            "message:df",
            "depth:df",
            "message:om:24110700000001",
            "order:om:24110700000001",
            "message:pk",
            "position:pk",
            "message:pm",
            "position:pm",
            "state:CLOSED",
            "disconnect",
        ]
    );
    assert_eq!(
        rig.stream.run_forever().await.map_err(|e| e.to_string()),
        Ok(())
    );
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_reconnect_reports_disconnect_connect_and_reconnect() {
    let (handle, base) = baseline();
    let events = Events::new();
    let mut rig = rig(recording(&events));
    let peer = start(&mut rig).await;
    peer.drop_connection();
    let mut next = rig.server.accept().await;
    next.auth_ok().await;
    events.until_has("reconnect").await;
    assert_eq!(rig.stream.reconnect_count(), 1);
    stop(&rig.stream, next).await;
    assert_eq!(
        events.all(),
        [
            "state:CONNECTING",
            "state:AUTHENTICATING",
            "state:CONNECTED",
            "connect",
            "state:RECONNECTING",
            "disconnect",
            "state:CONNECTED",
            "connect",
            "reconnect",
            "state:CLOSED",
            "disconnect",
        ]
    );
    assert_no_task_leak(&handle, base).await;
}

// ---- handlers that panic, await forever or stop the stream ----

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_panicking_handler_goes_to_on_error_and_the_stream_continues() {
    let (logs, _guard) = capture_logs();
    let (handle, base) = baseline();
    let events = Events::new();
    let options = recording(&events).on_touchline(|m: StreamMessage| async move {
        if tag(&m) == "tf:1" {
            panic!("synthetic handler failure");
        }
    });
    let mut rig = rig(options);
    let mut peer = start(&mut rig).await;
    peer.send_text(&tf(1)).await;
    peer.send_text(&tf(2)).await;
    events.until_has("message:tf:2").await;
    stop(&rig.stream, peer).await;
    let all = events.all();
    let at = |item: &str| all.iter().position(|i| i == item).unwrap();
    assert!(at("message:tf:1") < at("message:tf:2"), "{all:?}");
    let error = all.iter().find(|i| i.starts_with("error:")).unwrap();
    assert_eq!(
        error,
        "error:TradeSmartError:on_touchline handler panicked: synthetic handler failure"
    );
    assert!(at(error) < at("message:tf:2"), "{all:?}");
    let text = logs.text();
    assert_eq!(
        logged(&text, "ERROR", "tradesmart.stream"),
        ["on_touchline handler panicked"]
    );
    assert!(!text.contains("synthetic handler failure"), "{text}");
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_panic_in_on_error_is_only_logged() {
    let (logs, _guard) = capture_logs();
    let (handle, base) = baseline();
    let events = Events::new();
    let ev = events.clone();
    let options = StreamOptions::default()
        .on_message(move |m: StreamMessage| {
            let ev = ev.clone();
            async move {
                ev.push(tag(&m));
                if tag(&m) == "tf:1" {
                    panic!("first");
                }
            }
        })
        .on_error(|_: Error| async { panic!("second") });
    let mut rig = rig(options);
    let mut peer = start(&mut rig).await;
    peer.send_text(&tf(1)).await;
    peer.send_text(&tf(2)).await;
    events.until_has("tf:2").await;
    stop(&rig.stream, peer).await;
    assert_eq!(
        logged(&logs.text(), "ERROR", "tradesmart.stream"),
        ["on_message handler panicked", "on_error handler panicked"]
    );
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_handler_awaiting_forever_never_stops_reading_and_stop_returns() {
    let (logs, _guard) = capture_logs();
    let (handle, base) = baseline();
    let events = Events::new();
    let ev = events.clone();
    let options = StreamOptions::default().on_message(move |m: StreamMessage| {
        let ev = ev.clone();
        async move {
            ev.push(tag(&m));
            std::future::pending::<()>().await;
        }
    });
    let mut rig = rig(options);
    let mut peer = start(&mut rig).await;
    peer.send_text(&tf(1)).await;
    events.until_has("tf:1").await;
    peer.send_text(&tf(2)).await;
    // Three heartbeat rounds (90 s): the reader reads every answer while the handler hangs.
    for _ in 0..3 {
        assert_eq!(peer.recv_text().await, HEARTBEAT);
        peer.send_text(HK).await;
    }
    while rig.stream.heartbeat_acks() < 3 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(rig.stream.state(), StreamState::Connected);
    assert_eq!(rig.stream.reconnect_count(), 0);
    let started = tokio::time::Instant::now();
    stop(&rig.stream, peer).await;
    assert!(
        started.elapsed() <= Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(rig.stream.state(), StreamState::Closed);
    assert_eq!(events.all(), ["tf:1"]);
    assert!(
        logged(&logs.text(), "WARN", "tradesmart.stream").contains(
            &"a stream handler was still running 2.0s after the stream stopped; it was cancelled"
                .to_owned()
        ),
        "{}",
        logs.text()
    );
    rig.stream.close().await;
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn stop_subscribe_and_an_order_work_from_inside_a_handler() {
    let (handle, base) = baseline();
    let events = Events::new();
    let (client, transport) = memory_client(ClientOptions::default().access_token(TOKEN));
    transport.set_fallback(MemReply::ok(
        r#"{"stat":"Ok","norenordno":"26111000000001"}"#,
    ));
    let slot: Arc<OnceLock<AsyncTradeSmartStream>> = Arc::new(OnceLock::new());
    let (ev, s) = (events.clone(), slot.clone());
    let options = StreamOptions::default().on_touchline(move |_m: StreamMessage| {
        let (ev, s, client) = (ev.clone(), s.clone(), client.clone());
        async move {
            let stream = s.get().unwrap();
            let sub = stream.subscribe_touchline(&[key("NSE|23")]).await;
            ev.push(format!("subscribe:{}", sub.is_ok()));
            let order = client
                .place_order(
                    PlaceOrderParams::new(
                        Exchange::Nse,
                        "TESTCO-EQ",
                        1,
                        TransactionType::Buy,
                        Product::Mis,
                        OrderType::Limit,
                    )
                    .price(Price::text("101.10")),
                )
                .await;
            ev.push(format!(
                "order:{}",
                order.unwrap_or_else(|e| format!("error {e}"))
            ));
            let before = tokio::time::Instant::now();
            stream.stop().await;
            ev.push(format!("stopped:{}", before.elapsed().is_zero()));
        }
    });
    let mut rig = rig(options);
    slot.set(rig.stream.clone()).unwrap();
    let mut peer = start(&mut rig).await;
    peer.send_text(&tf(1)).await;
    assert_eq!(peer.recv_text().await, r#"{"t":"t","k":"NSE|23"}"#);
    assert_eq!(peer.recv().await, Received::Close);
    peer.finish().await;
    assert_eq!(
        rig.stream.run_forever().await.map_err(|e| e.to_string()),
        Ok(())
    );
    assert_eq!(
        events.all(),
        ["subscribe:true", "order:26111000000001", "stopped:true"]
    );
    assert_eq!(transport.count(), 1);
    assert_eq!(rig.stream.state(), StreamState::Closed);
    rig.stream.stop().await;
    drop(slot);
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn run_forever_and_messages_are_refused_inside_a_handler() {
    let (handle, base) = baseline();
    let events = Events::new();
    let slot: Arc<OnceLock<AsyncTradeSmartStream>> = Arc::new(OnceLock::new());
    let (ev, s) = (events.clone(), slot.clone());
    let options = StreamOptions::default().on_message(move |_m: StreamMessage| {
        let (ev, s) = (ev.clone(), s.clone());
        async move {
            let stream = s.get().unwrap();
            let err = stream.run_forever().await.unwrap_err();
            ev.push(format!("run_forever:{}:{err}", err.contract_name()));
            let mut taker = stream.messages();
            let first = taker.next().await.unwrap().unwrap_err();
            ev.push(format!("messages:{}", first.contract_name()));
            ev.push(format!("then:{}", taker.next().await.is_none()));
        }
    });
    let mut rig = rig(options);
    slot.set(rig.stream.clone()).unwrap();
    let mut peer = start(&mut rig).await;
    peer.send_text(&tf(1)).await;
    events.until_has("then:true").await;
    stop(&rig.stream, peer).await;
    assert_eq!(
        events.all(),
        [
            "run_forever:TradeSmartError:run_forever() cannot be called from a stream handler",
            "messages:TradeSmartError",
            "then:true"
        ]
    );
    drop(slot);
    assert_no_task_leak(&handle, base).await;
}

// ---- stop and close (§9.7, §9.8) ----

/// A stream whose `on_message` waits at a gate for the first message; three messages wait behind it.
async fn gated() -> (Rig, WsPeer<DuplexStream>, Arc<Events>, Arc<Notify>) {
    let events = Events::new();
    let gate = Arc::new(Notify::new());
    let (ev, g) = (events.clone(), gate.clone());
    let options = StreamOptions::default().on_message(move |m: StreamMessage| {
        let (ev, g) = (ev.clone(), g.clone());
        async move {
            ev.push(format!("start:{}", tag(&m)));
            g.notified().await;
            ev.push(format!("end:{}", tag(&m)));
        }
    });
    let mut rig = rig(options);
    let mut peer = start(&mut rig).await;
    peer.send_text(&tf(1)).await;
    events.until_has("start:tf:1").await;
    peer.send_text(&tf(2)).await;
    peer.send_text(&fixture("om")).await;
    peer.send_text(&tf(3)).await;
    // The three are read and wait for the handler (heartbeat ack as the marker that the reader passed them).
    peer.send_text(HK).await;
    while rig.stream.heartbeat_acks() < 1 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    (rig, peer, events, gate)
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn after_stop_no_message_is_dispatched_and_the_skips_are_logged_at_debug() {
    let (logs, _guard) = capture_logs();
    let (handle, base) = baseline();
    let (rig, peer, events, gate) = gated().await;
    tokio::join!(rig.stream.stop(), peer.finish(), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        gate.notify_one();
    });
    assert_eq!(events.all(), ["start:tf:1", "end:tf:1"]);
    let text = logs.text();
    assert_eq!(
        logged(&text, "DEBUG", "tradesmart.stream")
            .into_iter()
            .filter(|l| l.starts_with("stream stopped"))
            .collect::<Vec<_>>(),
        [
            "stream stopped: 3 received messages were not delivered to the callbacks (1 order/position updates)"
        ]
    );
    assert!(
        logged(&text, "WARN", "tradesmart.stream").is_empty(),
        "{text}"
    );
    assert_no_task_leak(&handle, base).await;
}

/// Only a message some handler would have received counts as skipped: with `on_touchline` alone, the order update
/// waiting behind the gate had no handler, so it is not counted.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_message_no_handler_would_receive_is_not_counted_as_skipped() {
    let (logs, _guard) = capture_logs();
    let events = Events::new();
    let gate = Arc::new(Notify::new());
    let (ev, g) = (events.clone(), gate.clone());
    let options = StreamOptions::default().on_touchline(move |m: StreamMessage| {
        let (ev, g) = (ev.clone(), g.clone());
        async move {
            ev.push(format!("start:{}", tag(&m)));
            g.notified().await;
        }
    });
    let mut rig = rig(options);
    let mut peer = start(&mut rig).await;
    peer.send_text(&tf(1)).await;
    events.until_has("start:tf:1").await;
    peer.send_text(&tf(2)).await;
    peer.send_text(&fixture("om")).await;
    peer.send_text(&tf(3)).await;
    peer.send_text(HK).await;
    while rig.stream.heartbeat_acks() < 1 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    tokio::join!(rig.stream.stop(), peer.finish(), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        gate.notify_one();
    });
    assert_eq!(
        logged(&logs.text(), "DEBUG", "tradesmart.stream")
            .into_iter()
            .filter(|l| l.starts_with("stream stopped"))
            .collect::<Vec<_>>(),
        [
            "stream stopped: 2 received messages were not delivered to the callbacks (0 order/position updates)"
        ]
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn close_discards_waiting_messages_with_one_warning() {
    let (logs, _guard) = capture_logs();
    let (handle, base) = baseline();
    let (rig, peer, events, gate) = gated().await;
    tokio::join!(rig.stream.close(), peer.finish(), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        gate.notify_one();
    });
    rig.stream.close().await;
    assert_eq!(events.all(), ["start:tf:1", "end:tf:1"]);
    assert_eq!(
        logged(&logs.text(), "WARN", "tradesmart.stream"),
        [
            "Stream closed with 3 undelivered messages for the handlers (1 order/position updates); they were discarded"
        ]
    );
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn stop_before_start_reports_closed_and_start_is_then_refused() {
    let (handle, base) = baseline();
    let events = Events::new();
    let rig = rig(recording(&events));
    rig.stream.stop().await;
    rig.stream.stop().await;
    assert_eq!(rig.stream.state(), StreamState::Closed);
    assert_eq!(events.all(), ["state:CLOSED"]);
    assert!(rig.stream.start().await.is_err());
    let err = rig
        .stream
        .subscribe_touchline(&[key("NSE|22")])
        .await
        .unwrap_err();
    assert_eq!(err.contract_name(), "TradeSmartError");
    assert_eq!(
        rig.stream.run_forever().await.map_err(|e| e.to_string()),
        Ok(())
    );
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_second_start_is_refused() {
    let (handle, base) = baseline();
    let mut rig = rig(StreamOptions::default());
    let peer = start(&mut rig).await;
    let err = rig.stream.start().await.unwrap_err();
    assert_eq!(err.contract_name(), "TradeSmartError", "{err}");
    stop(&rig.stream, peer).await;
    assert_no_task_leak(&handle, base).await;
}

/// The only test that turns the WebSocket library's `log` targets on (for its own thread): the warning is once per
/// process, so no other test may consume it.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn start_warns_once_when_the_websocket_library_logs_frames_at_trace() {
    let (logs, _guard) = capture_logs();
    let (handle, base) = baseline();
    let warnings = || logged(&logs.text(), "WARN", "tradesmart.stream");
    // Off: no warning.
    let mut quiet = rig(StreamOptions::default());
    let peer = start(&mut quiet).await;
    stop(&quiet.stream, peer).await;
    assert!(warnings().is_empty(), "{}", logs.text());
    // On (here through a `log` logger taking `tungstenite::protocol` at TRACE): one warning, at the first start only.
    let _on = super::wire_trace::tests::trace_on(&["tungstenite::protocol"]);
    for _ in 0..2 {
        let mut traced = rig(StreamOptions::default());
        let peer = start(&mut traced).await;
        stop(&traced.stream, peer).await;
    }
    assert_eq!(
        warnings(),
        [
            "the WebSocket library logs every frame at TRACE, including the connect frame with the access token; \
             turn the targets tungstenite and tokio_tungstenite off"
        ],
        "{}",
        logs.text()
    );
    assert_no_task_leak(&handle, base).await;
}

#[test]
fn start_outside_a_runtime_is_a_configuration_error() {
    let rig = rig(StreamOptions::default());
    let err = futures_util::FutureExt::now_or_never(rig.stream.start())
        .unwrap()
        .unwrap_err();
    assert!(err.is_configuration(), "{err}");
}

// ---- subscriptions and snapshots ----

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn subscriptions_reach_the_server_and_snapshots_check_their_key() {
    let (handle, base) = baseline();
    let mut rig = rig(StreamOptions::default());
    let mut peer = start(&mut rig).await;
    let s = &rig.stream;
    s.subscribe_touchline(&[key("NSE|22")]).await.unwrap();
    assert_eq!(peer.recv_text().await, r#"{"t":"t","k":"NSE|22"}"#);
    s.unsubscribe_touchline(&[key("NSE|22")]).await.unwrap();
    assert_eq!(peer.recv_text().await, r#"{"t":"u","k":"NSE|22"}"#);
    s.subscribe_depth(&[key("NSE|22")]).await.unwrap();
    assert_eq!(peer.recv_text().await, r#"{"t":"d","k":"NSE|22"}"#);
    s.unsubscribe_depth(&[key("NSE|22")]).await.unwrap();
    assert_eq!(peer.recv_text().await, r#"{"t":"ud","k":"NSE|22"}"#);
    s.subscribe_orders().await.unwrap();
    assert_eq!(peer.recv_text().await, r#"{"t":"o","actid":"TEST123"}"#);
    s.unsubscribe_orders().await.unwrap();
    assert_eq!(peer.recv_text().await, r#"{"t":"uo"}"#);
    s.subscribe_positions().await.unwrap();
    assert_eq!(peer.recv_text().await, r#"{"t":"p","uid":"TEST123"}"#);
    s.unsubscribe_positions().await.unwrap();
    assert_eq!(peer.recv_text().await, r#"{"t":"up"}"#);
    let err = s
        .subscribe_touchline(&[ScripKey::new(Exchange::Unknown("XX".into()), "1")])
        .await
        .unwrap_err();
    assert!(err.is_request_validation(), "{err}");

    let bad = ScripKey::new(Exchange::Nse, "2 2");
    assert!(s.snapshot(&bad).unwrap_err().is_request_validation());
    assert_eq!(s.snapshot(&key("NSE|22")).unwrap(), None);
    peer.send_text(&tf(7)).await;
    peer.send_text(HK).await;
    while s.heartbeat_acks() < 1 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let snap = s.snapshot(&key("nse|22")).unwrap().unwrap();
    assert!(
        snap.iter().any(|(k, v)| k == "lp" && v.contains('7')),
        "{snap:?}"
    );
    stop(&rig.stream, peer).await;
    assert_no_task_leak(&handle, base).await;
}

// ---- messages() ----

/// Sends ticks `from..=to` of one instrument, then a heartbeat ack, and waits until the reader has read the ack
/// (the reader is not blocked: everything before it was read too).
async fn flood(
    stream: &AsyncTradeSmartStream,
    peer: &mut WsPeer<DuplexStream>,
    from: usize,
    to: usize,
) {
    let acks = stream.heartbeat_acks();
    for lp in from..=to {
        peer.send_text(&tf(lp)).await;
    }
    peer.send_text(HK).await;
    while stream.heartbeat_acks() <= acks {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_dropped_taker_never_blocks_the_reader_and_the_waiting_ticks_merge() {
    let (handle, base) = baseline();
    let mut rig = rig_with(
        config(|c| c.stream_backlog_limit = 10),
        StreamOptions::default(),
    );
    let mut peer = start(&mut rig).await;
    let mut taker = rig.stream.messages();
    for lp in 1..=3 {
        peer.send_text(&tf(lp)).await;
    }
    for lp in 1..=3 {
        assert_eq!(
            tag(&taker.next().await.unwrap().unwrap()),
            format!("tf:{lp}")
        );
    }
    drop(taker);
    flood(&rig.stream, &mut peer, 4, 5003).await;
    let (waiting, merged) = rig.stream.loop_backlog();
    assert!(waiting <= 12, "{waiting} waiting");
    assert_eq!(waiting as u64 + merged, 5000);
    // The next taker gets what waits: in order, ending with the latest value.
    let mut taker = rig.stream.messages();
    let mut got = Vec::new();
    for _ in 0..waiting {
        got.push(tag(&taker.next().await.unwrap().unwrap()));
    }
    assert_eq!(got.first().map(String::as_str), Some("tf:4"));
    assert_eq!(got.last().map(String::as_str), Some("tf:5003"));
    assert_eq!(rig.stream.state(), StreamState::Connected);
    stop(&rig.stream, peer).await;
    assert!(taker.next().await.is_none());
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_never_polled_taker_never_blocks_the_reader() {
    let (logs, _guard) = capture_logs();
    let (handle, base) = baseline();
    let mut rig = rig_with(
        config(|c| c.stream_backlog_limit = 10),
        StreamOptions::default(),
    );
    let mut peer = start(&mut rig).await;
    let taker = rig.stream.messages();
    flood(&rig.stream, &mut peer, 1, 5000).await;
    let (waiting, merged) = rig.stream.loop_backlog();
    assert!(waiting <= 12, "{waiting} waiting");
    assert_eq!(waiting as u64 + merged, 5000);
    assert_eq!(
        logged(&logs.text(), "WARN", "tradesmart.stream"),
        [
            "Stream consumer is falling behind (10 messages waiting); merging market-data updates per instrument"
        ]
    );
    stop(&rig.stream, peer).await;
    drop(taker);
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_second_taker_gets_one_error_and_ends() {
    let (handle, base) = baseline();
    let mut rig = rig(StreamOptions::default());
    let mut peer = start(&mut rig).await;
    let first = rig.stream.messages();
    let mut second = rig.stream.messages();
    let err = second.next().await.unwrap().unwrap_err();
    assert!(err.is_configuration(), "{err}");
    assert_eq!(
        err.to_string(),
        "messages() allows one taker at a time; drop the current one first"
    );
    assert!(second.next().await.is_none());
    assert!(second.next().await.is_none());
    drop(first);
    let mut third = rig.stream.messages();
    peer.send_text(&tf(1)).await;
    assert_eq!(tag(&third.next().await.unwrap().unwrap()), "tf:1");
    stop(&rig.stream, peer).await;
    assert!(third.next().await.is_none());
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_terminal_error_comes_after_the_earlier_messages() {
    let (handle, base) = baseline();
    let events = Events::new();
    let mut rig = rig_with(
        config(|c| c.reconnect_max_attempts = Some(1)),
        recording(&events),
    );
    let mut peer = start(&mut rig).await;
    let mut taker = rig.stream.messages();
    peer.send_text(&tf(1)).await;
    peer.send_text(&tf(2)).await;
    events.until_has("touchline:tf:2").await;
    rig.dial.refuse_next(usize::MAX);
    peer.drop_connection();
    assert_eq!(tag(&taker.next().await.unwrap().unwrap()), "tf:1");
    assert_eq!(tag(&taker.next().await.unwrap().unwrap()), "tf:2");
    let err = taker.next().await.unwrap().unwrap_err();
    assert_eq!(err.to_string(), "reconnect attempts exhausted");
    assert!(taker.next().await.is_none());
    let err = rig.stream.run_forever().await.unwrap_err();
    assert_eq!(err.to_string(), "reconnect attempts exhausted");
    let all = events.all();
    let at = |item: &str| all.iter().position(|i| i == item).unwrap();
    assert!(
        at("touchline:tf:2") < at("error:NetworkError:reconnect attempts exhausted"),
        "{all:?}"
    );
    rig.stream.close().await;
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn messages_end_after_stop_with_those_already_received() {
    let (handle, base) = baseline();
    let mut rig = rig(StreamOptions::default());
    let mut peer = start(&mut rig).await;
    let mut taker = rig.stream.messages();
    peer.send_text(&tf(1)).await;
    peer.send_text(&tf(2)).await;
    peer.send_text(HK).await;
    while rig.stream.heartbeat_acks() < 1 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    stop(&rig.stream, peer).await;
    assert_eq!(tag(&taker.next().await.unwrap().unwrap()), "tf:1");
    assert_eq!(tag(&taker.next().await.unwrap().unwrap()), "tf:2");
    assert!(taker.next().await.is_none());
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn handlers_see_each_message_before_messages_does() {
    let (handle, base) = baseline();
    let events = Events::new();
    let ev = events.clone();
    let options = StreamOptions::default().on_message(move |m: StreamMessage| {
        let ev = ev.clone();
        async move {
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(5)).await;
            ev.push(format!("h:{}", tag(&m)));
        }
    });
    let mut rig = rig(options);
    let mut peer = start(&mut rig).await;
    let mut taker = rig.stream.messages();
    for lp in 1..=3 {
        peer.send_text(&tf(lp)).await;
    }
    for _ in 1..=3 {
        let m = taker.next().await.unwrap().unwrap();
        events.push(format!("m:{}", tag(&m)));
    }
    stop(&rig.stream, peer).await;
    assert_eq!(
        events.all(),
        ["h:tf:1", "m:tf:1", "h:tf:2", "m:tf:2", "h:tf:3", "m:tf:3"]
    );
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn only_an_active_consumer_keeps_messages() {
    let (handle, base) = baseline();
    let mut rig = rig(StreamOptions::default());
    let mut peer = start(&mut rig).await;
    // No handler and no taker yet: nothing is kept.
    flood(&rig.stream, &mut peer, 1, 5).await;
    assert_eq!(rig.stream.loop_backlog(), (0, 0));
    let mut taker = rig.stream.messages();
    peer.send_text(&tf(6)).await;
    assert_eq!(tag(&taker.next().await.unwrap().unwrap()), "tf:6");
    stop(&rig.stream, peer).await;
    assert_no_task_leak(&handle, base).await;
}

// ---- a handler that stops its own stream ----

/// A stream whose `on_message` calls `stop()` on its own stream and then runs `after`.
fn stopping<F, Fut>(events: &Arc<Events>, after: F) -> (Rig, Arc<OnceLock<AsyncTradeSmartStream>>)
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let slot: Arc<OnceLock<AsyncTradeSmartStream>> = Arc::new(OnceLock::new());
    let (ev, s, after) = (events.clone(), slot.clone(), Arc::new(after));
    let options = StreamOptions::default().on_message(move |_m: StreamMessage| {
        let (ev, s, after) = (ev.clone(), s.clone(), after.clone());
        async move {
            s.get().unwrap().stop().await;
            ev.push("stopped");
            after().await;
            ev.push("end");
        }
    });
    let rig = rig(options);
    slot.set(rig.stream.clone()).unwrap();
    (rig, slot)
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_handler_that_stops_its_stream_is_not_cancelled_and_finishes_normally() {
    let (logs, _guard) = capture_logs();
    let (handle, base) = baseline();
    let events = Events::new();
    let (mut rig, slot) = stopping(&events, || tokio::time::sleep(Duration::from_secs(5)));
    let mut peer = start(&mut rig).await;
    peer.send_text(&tf(1)).await;
    assert_eq!(peer.recv().await, Received::Close);
    peer.finish().await;
    assert_eq!(
        rig.stream.run_forever().await.map_err(|e| e.to_string()),
        Ok(())
    );
    assert_eq!(events.all(), ["stopped", "end"]);
    let text = logs.text();
    assert!(!text.contains("cancelled"), "{text}");
    rig.stream.close().await;
    drop(slot);
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_handler_that_stops_then_awaits_forever_is_ended_by_an_outside_close() {
    let (logs, _guard) = capture_logs();
    let (handle, base) = baseline();
    let events = Events::new();
    let (mut rig, slot) = stopping(&events, std::future::pending::<()>);
    let mut peer = start(&mut rig).await;
    peer.send_text(&tf(1)).await;
    assert_eq!(peer.recv().await, Received::Close);
    peer.finish().await;
    events.until_has("stopped").await;
    let started = tokio::time::Instant::now();
    rig.stream.close().await;
    assert!(
        started.elapsed() <= Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(events.all(), ["stopped"]);
    assert!(
        logs.text().contains(
            "a stream handler was still running 2.0s after the stream stopped; it was cancelled"
        ),
        "{}",
        logs.text()
    );
    drop(slot);
    assert_no_task_leak(&handle, base).await;
}

/// A handler that blocks its thread (here `std::thread::sleep`, as a blocking client call or a `std` lock would) cannot
/// be cancelled: `close()` gives up on it after twice the 2 s bound, says so, and returns; the handler is left running
/// and its task ends at its next `.await` once it returns. On a multi-thread runtime, in real time: tokio's paused
/// clock needs a `current_thread` runtime, where a handler that blocks its thread blocks `close()` too, so the bound
/// cannot be shown there. The handler blocks 5 s, 1 s past the 4 s bound: `close()` must return before it does (the
/// WARNING is logged only when delivery has not ended at 4 s, and the order of the two instants shows `close()` did
/// not wait for it).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_returns_within_its_bound_when_a_handler_blocks_its_thread() {
    let (logs, _guard) = capture_logs();
    let (handle, base) = baseline();
    let events = Events::new();
    let ev = events.clone();
    let handler_returned = Arc::new(Mutex::new(None::<std::time::Instant>));
    let returned_at = Arc::clone(&handler_returned);
    let options = StreamOptions::default().on_message(move |m: StreamMessage| {
        let ev = ev.clone();
        let returned_at = Arc::clone(&returned_at);
        async move {
            ev.push(tag(&m));
            std::thread::sleep(Duration::from_secs(5));
            *returned_at.lock().unwrap() = Some(std::time::Instant::now());
            ev.push("returned");
        }
    });
    let mut rig = rig(options);
    let mut peer = start(&mut rig).await;
    peer.send_text(&tf(1)).await;
    events.until_has("tf:1").await;
    let started = std::time::Instant::now();
    tokio::join!(rig.stream.close(), peer.finish());
    let closed_at = std::time::Instant::now();
    let took = closed_at - started;
    assert!(
        took >= Duration::from_millis(3900) && took <= Duration::from_secs(7),
        "{took:?}"
    );
    assert_eq!(rig.stream.state(), StreamState::Closed);
    let warnings = logged(&logs.text(), "WARN", "tradesmart.stream");
    assert!(
        warnings.contains(
            &"a stream handler does not yield 4.0s after the stream stopped; it was left running"
                .to_owned()
        ),
        "{}",
        logs.text()
    );
    // The handler returns on its own, after `close()` returned; its task then ends at once.
    events.until_has("returned").await;
    let handler_returned = handler_returned
        .lock()
        .unwrap()
        .expect("the handler returned");
    assert!(
        closed_at < handler_returned,
        "close() waited for the blocked handler"
    );
    assert_no_task_leak(&handle, base).await;
}

#[test]
fn a_stop_outside_a_runtime_is_honoured_by_run_forever_and_start_inside_one() {
    let rig = rig(StreamOptions::default());
    assert_eq!(
        futures_util::FutureExt::now_or_never(rig.stream.stop()),
        Some(())
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        let ran = tokio::time::timeout(Duration::from_secs(10), rig.stream.run_forever()).await;
        assert_eq!(ran.map(|r| r.map_err(|e| e.to_string())), Ok(Ok(())));
        assert_eq!(rig.stream.state(), StreamState::Closed);
        let err = rig.stream.start().await.unwrap_err();
        assert_eq!(err.contract_name(), "TradeSmartError", "{err}");
    });

    let rig = rig_with(config(|_| {}), StreamOptions::default());
    assert_eq!(
        futures_util::FutureExt::now_or_never(rig.stream.close()),
        Some(())
    );
    runtime.block_on(async {
        let started = tokio::time::timeout(Duration::from_secs(10), rig.stream.start()).await;
        let err = started.unwrap().unwrap_err();
        assert_eq!(err.contract_name(), "TradeSmartError", "{err}");
        assert_eq!(rig.stream.state(), StreamState::Closed);
        assert_eq!(
            rig.stream.run_forever().await.map_err(|e| e.to_string()),
            Ok(())
        );
    });
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_stop_begun_inside_on_state_change_closed_is_awaited_by_the_outside_close() {
    let (handle, base) = baseline();
    let slot: Arc<OnceLock<AsyncTradeSmartStream>> = Arc::new(OnceLock::new());
    let s = slot.clone();
    let options = StreamOptions::default().on_state_change(move |state: StreamState| {
        let s = s.clone();
        async move {
            if state == StreamState::Closed {
                tokio::time::sleep(Duration::from_millis(100)).await;
                s.get().unwrap().stop().await;
            }
        }
    });
    let mut rig = rig(options);
    slot.set(rig.stream.clone()).unwrap();
    let peer = start(&mut rig).await;
    tokio::join!(rig.stream.close(), peer.finish());
    drop(slot);
    // Every task of the stream has ended when close() returns: no polling.
    assert_eq!(handle.metrics().num_alive_tasks(), base);
    assert_no_task_leak(&handle, base).await;
}
