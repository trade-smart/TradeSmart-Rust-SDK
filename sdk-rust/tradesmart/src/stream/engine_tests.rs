//! The stream engine end to end (contract §9.1–9.6): over real loopback (connect and authentication, the handshake
//! `User-Agent`, a frame over 64 KiB) and, in virtual time (`start_paused`), over the in-memory duplex dialer (the
//! auth timeout, heartbeats and liveness, reconnect with back-off and replay, a failed write, the limits, the close).
//! Every test ends with the task-leak check, called from the test's own future.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use tokio::io::DuplexStream;
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::time::Instant;

use super::dial::{DuplexDial, NetDial};
use super::engine::{
    CLOSED_MESSAGE, Credentials, Sink, StreamEngine, StreamEvent, StreamToken, SubKind,
};
use super::{ScripKey, StreamMessage};
use crate::auth::AccessToken;
use crate::config::ClientConfig;
use crate::error::Error;
use crate::models::{Exchange, StreamState};
use crate::net::connect::TcpTlsConnect;
use crate::secret::Secret;
use crate::testsupport::ws_server::{DuplexWsServer, LoopbackWsServer, Received, WsPeer};
use crate::testsupport::{assert_no_task_leak, capture_logs};

use StreamState::{Authenticating, Closed, Connected, Connecting, Reconnecting};

const AK_OK: &str = r#"{"t":"ak","uid":"TEST123","s":"OK"}"#;
const HK: &str = r#"{"t":"hk","ft":"1730966400"}"#;
const HEARTBEAT: &str = r#"{"t":"h"}"#;
const TOKEN: &str = "synthetic-stream-token";

// ---- the recording sink ----

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
enum Item {
    Msg(StreamMessage),
    State(StreamState),
    Ended(Option<Error>),
}

struct Recorder {
    items: Mutex<Vec<(Instant, Item)>>,
    tick: watch::Sender<usize>,
}

impl Default for Recorder {
    fn default() -> Self {
        Self {
            items: Mutex::new(Vec::new()),
            tick: watch::Sender::new(0),
        }
    }
}

impl Sink for Recorder {
    fn push(&self, msg: StreamMessage) {
        self.items
            .lock()
            .unwrap()
            .push((Instant::now(), Item::Msg(msg)));
        self.tick.send_modify(|n| *n += 1);
    }

    fn event(&self, ev: StreamEvent) {
        let item = match ev {
            StreamEvent::State(s) => Item::State(s),
            StreamEvent::Ended(e) => Item::Ended(e),
        };
        self.items.lock().unwrap().push((Instant::now(), item));
        self.tick.send_modify(|n| *n += 1);
    }
}

impl Recorder {
    fn states(&self) -> Vec<StreamState> {
        self.items
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(_, i)| match i {
                Item::State(s) => Some(*s),
                _ => None,
            })
            .collect()
    }

    /// The `t` of every message pushed, in order.
    fn message_types(&self) -> Vec<String> {
        self.items
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(_, i)| match i {
                Item::Msg(m) => Some(m.message_type().to_owned()),
                _ => None,
            })
            .collect()
    }

    /// Every item as a short text: `state:CONNECTED`, `msg:tk`, `ended:<contract name or ->`.
    fn trace(&self) -> Vec<String> {
        self.items
            .lock()
            .unwrap()
            .iter()
            .map(|(_, i)| match i {
                Item::Msg(m) => format!("msg:{}", m.message_type()),
                Item::State(s) => format!("state:{}", s.as_str()),
                Item::Ended(e) => format!("ended:{}", e.as_ref().map_or("-", Error::contract_name)),
            })
            .collect()
    }

    /// The end: `None` while running; `Some(None)` after a close; `Some(Some(error text))` after a terminal error.
    fn ended(&self) -> Option<Option<(String, String)>> {
        self.items
            .lock()
            .unwrap()
            .iter()
            .find_map(|(_, i)| match i {
                Item::Ended(e) => Some(
                    e.as_ref()
                        .map(|e| (e.contract_name().to_owned(), e.to_string())),
                ),
                _ => None,
            })
    }

    /// When the state first became `state`.
    fn time_of(&self, state: StreamState, nth: usize) -> Instant {
        self.items
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, i)| matches!(i, Item::State(s) if *s == state))
            .nth(nth)
            .map(|(t, _)| *t)
            .unwrap()
    }

    /// Waits until `pred` holds for the items.
    async fn until(&self, pred: impl Fn(&[(Instant, Item)]) -> bool) {
        let mut rx = self.tick.subscribe();
        loop {
            if pred(&self.items.lock().unwrap()) {
                return;
            }
            rx.changed().await.unwrap();
        }
    }

    async fn until_state(&self, state: StreamState, count: usize) {
        self.until(|items| {
            items
                .iter()
                .filter(|(_, i)| matches!(i, Item::State(s) if *s == state))
                .count()
                >= count
        })
        .await;
    }

    async fn until_ended(&self) {
        self.until(|items| items.iter().any(|(_, i)| matches!(i, Item::Ended(_))))
            .await;
    }

    async fn until_messages(&self, count: usize) {
        self.until(|items| {
            items
                .iter()
                .filter(|(_, i)| matches!(i, Item::Msg(_)))
                .count()
                >= count
        })
        .await;
    }

    fn messages(&self) -> Vec<String> {
        self.items
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(_, i)| match i {
                Item::Msg(m) => Some(format!("{m:?}")),
                _ => None,
            })
            .collect()
    }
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
        client_id: "TEST123".to_owned(),
        token: StreamToken::Plain(Secret::new(TOKEN)),
    }
}

struct Rig {
    engine: StreamEngine,
    sink: Arc<Recorder>,
    dial: Arc<DuplexDial>,
    server: DuplexWsServer,
}

fn rig_with(
    cfg: &ClientConfig,
    creds: Credentials,
    now: Box<dyn Fn() -> DateTime<Utc> + Send + Sync>,
) -> Rig {
    let (dial, rx) = DuplexDial::new();
    let dial = Arc::new(dial);
    let sink = Arc::new(Recorder::default());
    let engine = StreamEngine::build(creds, cfg, dial.clone(), sink.clone(), |_| 0, now).unwrap();
    Rig {
        engine,
        sink,
        dial,
        server: DuplexWsServer::new(rx),
    }
}

fn rig(cfg: &ClientConfig) -> Rig {
    rig_with(
        cfg,
        creds(),
        Box::new(|| DateTime::<Utc>::from(std::time::SystemTime::now())),
    )
}

/// Connects and authenticates; returns the server side.
async fn connect(rig: &mut Rig) -> WsPeer<DuplexStream> {
    let Rig { engine, server, .. } = rig;
    let (result, peer) = tokio::join!(engine.connect(), async {
        let mut peer = server.accept().await;
        peer.auth_ok().await;
        peer
    });
    result.unwrap();
    peer
}

/// Closes the engine while the server completes the close handshake.
async fn close(engine: &StreamEngine, peer: WsPeer<DuplexStream>) {
    tokio::join!(engine.close(), peer.finish());
}

fn baseline() -> (Handle, usize) {
    let handle = Handle::current();
    let alive = handle.metrics().num_alive_tasks();
    (handle, alive)
}

fn key(text: &str) -> ScripKey {
    text.parse().unwrap()
}

fn since(t0: Instant, times: &[Instant]) -> Vec<Duration> {
    times.iter().map(|t| *t - t0).collect()
}

// ---- real loopback ----

fn net_dial() -> Arc<NetDial> {
    Arc::new(NetDial::new(Arc::new(TcpTlsConnect::new(&[]).unwrap())))
}

#[tokio::test]
async fn loopback_connect_authenticates_with_the_user_agent() {
    let (handle, base) = baseline();
    let server = LoopbackWsServer::bind().await;
    let cfg = config(|c| c.ws_url = server.url());
    let sink = Arc::new(Recorder::default());
    let engine = StreamEngine::new(creds(), &cfg, net_dial(), sink.clone()).unwrap();
    let (result, (mut peer, frame)) = tokio::join!(engine.connect(), async {
        let mut peer = server.accept().await;
        let frame = peer.expect_auth().await;
        peer.send_text(AK_OK).await;
        (peer, frame)
    });
    result.unwrap();
    assert_eq!(peer.user_agent.as_deref(), Some("tradesmart-rust/2.4.0"));
    assert_eq!(
        frame,
        format!(
            r#"{{"t":"a","uid":"TEST123","actid":"TEST123","source":"API","accesstoken":"{TOKEN}"}}"#
        )
    );
    assert_eq!(engine.state(), Connected);
    assert_eq!(sink.states(), [Connecting, Authenticating, Connected]);
    engine.subscribe(SubKind::Orders, &[]).await.unwrap();
    assert_eq!(peer.recv_text().await, r#"{"t":"o","actid":"TEST123"}"#);
    let ((), closed) = tokio::join!(engine.close(), async {
        let got = peer.recv().await;
        peer.finish().await;
        got
    });
    assert_eq!(closed, Received::Close);
    assert_eq!(
        sink.states(),
        [Connecting, Authenticating, Connected, Closed]
    );
    assert_eq!(sink.ended(), Some(None));
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test]
async fn loopback_a_configured_user_agent_keeps_the_sdk_token() {
    let (handle, base) = baseline();
    let server = LoopbackWsServer::bind().await;
    let cfg = config(|c| {
        c.ws_url = server.url();
        c.user_agent = "my-strategy/1.0".to_owned();
    });
    let engine =
        StreamEngine::new(creds(), &cfg, net_dial(), Arc::new(Recorder::default())).unwrap();
    let (result, peer) = tokio::join!(engine.connect(), async {
        let mut peer = server.accept().await;
        peer.auth_ok().await;
        peer
    });
    result.unwrap();
    assert_eq!(
        peer.user_agent.as_deref(),
        Some("my-strategy/1.0 tradesmart-rust/2.4.0")
    );
    tokio::join!(engine.close(), peer.finish());
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test]
async fn loopback_a_frame_larger_than_64_kib_is_accepted() {
    let (handle, base) = baseline();
    let server = LoopbackWsServer::bind().await;
    let cfg = config(|c| c.ws_url = server.url());
    let sink = Arc::new(Recorder::default());
    let engine = StreamEngine::new(creds(), &cfg, net_dial(), sink.clone()).unwrap();
    let (result, mut peer) = tokio::join!(engine.connect(), async {
        let mut peer = server.accept().await;
        peer.auth_ok().await;
        peer
    });
    result.unwrap();
    let symbol = "X".repeat(200 * 1024);
    let frame = format!(r#"{{"t":"tk","e":"NSE","tk":"22","ts":"{symbol}","lp":"1.5"}}"#);
    assert!(frame.len() > 64 * 1024);
    peer.send_text(&frame).await;
    sink.until_messages(1).await;
    let symbol_len = {
        let items = sink.items.lock().unwrap();
        items.iter().find_map(|(_, i)| match i {
            Item::Msg(StreamMessage::TouchlineAck(tk)) => tk.tradingsymbol.as_deref().map(str::len),
            _ => None,
        })
    };
    assert_eq!(symbol_len, Some(200 * 1024), "{:?}", sink.trace());
    assert_eq!(engine.reconnect_count(), 0);
    tokio::join!(engine.close(), peer.finish());
    assert_no_task_leak(&handle, base).await;
}

// ---- virtual time over the duplex dialer: connect (§9.1) ----

#[tokio::test(start_paused = true)]
async fn the_auth_timeout_is_a_request_timeout_and_the_stream_closes() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let t0 = Instant::now();
    let Rig { engine, server, .. } = &mut rig;
    let (result, close_seen_at) = tokio::join!(engine.connect(), async {
        let mut peer = server.accept().await;
        peer.expect_auth().await;
        assert_eq!(peer.recv().await, Received::Close);
        let at = Instant::now();
        peer.finish().await;
        at
    });
    let err = result.unwrap_err();
    assert!(err.is_request_timeout(), "{err:?}");
    assert_eq!(err.to_string(), "No connect acknowledgement within 10.0s");
    assert_eq!(close_seen_at - t0, Duration::from_secs(10));
    assert_eq!(rig.sink.states(), [Connecting, Authenticating, Closed]);
    assert_eq!(rig.sink.ended(), Some(None));
    assert_eq!(
        rig.dial.dial_times().len(),
        1,
        "the initial connect never retries"
    );
    let err = rig
        .engine
        .subscribe(SubKind::Orders, &[])
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), CLOSED_MESSAGE);
    rig.engine.close().await;
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn a_rejected_ack_is_an_authentication_error_with_the_status_cleaned() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let Rig { engine, server, .. } = &mut rig;
    let (result, ()) = tokio::join!(engine.connect(), async {
        let mut peer = server.accept().await;
        peer.expect_auth().await;
        peer.send_text(r#"{"t":"ak","s":"Not\u001b_Ok"}"#).await;
        peer.finish().await;
    });
    let err = result.unwrap_err();
    assert!(err.is_authentication(), "{err:?}");
    assert_eq!(
        err.to_string(),
        "WebSocket authentication rejected (s=Not _Ok) (this stream: production, 127.0.0.1:9)"
    );
    assert_eq!(err.as_api().unwrap().endpoint, "WebSocket");
    assert_eq!(rig.sink.states(), [Connecting, Authenticating, Closed]);
    assert_eq!(rig.dial.dial_times().len(), 1);
    rig.engine.close().await;
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn messages_before_the_ack_are_delivered_first() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let Rig { engine, server, .. } = &mut rig;
    let (result, peer) = tokio::join!(engine.connect(), async {
        let mut peer = server.accept().await;
        peer.expect_auth().await;
        peer.send_text(r#"{"t":"om","norenordno":"1","status":"OPEN"}"#)
            .await;
        peer.send_text(AK_OK).await;
        peer
    });
    result.unwrap();
    assert_eq!(
        rig.sink.trace(),
        [
            "state:CONNECTING",
            "state:AUTHENTICATING",
            "msg:om",
            "state:CONNECTED"
        ]
    );
    close(&rig.engine, peer).await;
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_open_is_a_network_error_and_the_stream_closes() {
    let (handle, base) = baseline();
    let rig = rig(&config(|_| {}));
    rig.dial.refuse_next(1);
    let err = rig.engine.connect().await.unwrap_err();
    assert!(err.is_network(), "{err:?}");
    assert_eq!(
        err.to_string(),
        "WebSocket connection failed: connection error"
    );
    assert_eq!(rig.sink.states(), [Connecting, Closed]);
    assert_eq!(rig.engine.state(), Closed);
    rig.engine.close().await;
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn an_open_that_takes_too_long_is_a_network_timeout() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let t0 = Instant::now();
    // The server side is never accepted: the handshake never completes.
    let err = rig.engine.connect().await.unwrap_err();
    assert_eq!(Instant::now() - t0, Duration::from_secs(10));
    assert!(err.is_network(), "{err:?}");
    assert_eq!(err.to_string(), "WebSocket connection failed: timeout");
    assert!(rig.server.has_pending());
    rig.engine.close().await;
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn connect_is_allowed_once_and_never_after_close() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let peer = connect(&mut rig).await;
    let err = rig.engine.connect().await.unwrap_err();
    assert_eq!(err.contract_name(), "TradeSmartError");
    assert_eq!(
        err.to_string(),
        "connect() can only be called once per stream"
    );
    close(&rig.engine, peer).await;
    let err = rig.engine.connect().await.unwrap_err();
    assert_eq!(err.to_string(), CLOSED_MESSAGE);
    for kind in [SubKind::Touchline, SubKind::Depth] {
        let err = rig
            .engine
            .subscribe(kind, &[key("NSE|22")])
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), CLOSED_MESSAGE);
        let err = rig
            .engine
            .unsubscribe(kind, &[key("NSE|22")])
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), CLOSED_MESSAGE);
    }
    rig.engine.close().await;
    assert_eq!(
        rig.sink.states(),
        [Connecting, Authenticating, Connected, Closed]
    );
    assert_no_task_leak(&handle, base).await;

    // A stream closed before it connected goes straight to CLOSED.
    let rig = self::rig(&config(|_| {}));
    rig.engine.close().await;
    rig.engine.close().await;
    assert_eq!(rig.sink.states(), [Closed]);
    assert_eq!(rig.sink.ended(), Some(None));
    assert_eq!(
        rig.engine.connect().await.unwrap_err().to_string(),
        CLOSED_MESSAGE
    );
    assert!(rig.dial.dial_times().is_empty());
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn close_during_authentication_ends_the_connect() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let Rig { engine, server, .. } = &mut rig;
    let (result, ()) = tokio::join!(engine.connect(), async {
        let mut peer = server.accept().await;
        peer.expect_auth().await;
        tokio::join!(engine.close(), peer.finish());
    });
    let err = result.unwrap_err();
    assert_eq!(err.contract_name(), "TradeSmartError");
    assert_eq!(err.to_string(), "stream closed while connecting");
    assert_eq!(rig.sink.states(), [Connecting, Authenticating, Closed]);
    assert_eq!(rig.sink.ended(), Some(None));
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn dropping_the_connect_future_closes_the_stream() {
    let (handle, base) = baseline();
    let rig = rig(&config(|_| {}));
    let outcome = tokio::time::timeout(Duration::from_secs(1), rig.engine.connect()).await;
    assert!(outcome.is_err());
    rig.sink.until_ended().await;
    assert_eq!(rig.engine.state(), Closed);
    rig.engine.close().await;
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn an_expired_token_refuses_the_connect_without_opening_a_socket() {
    let (handle, base) = baseline();
    let issued = Utc.with_ymd_and_hms(2026, 11, 10, 4, 0, 0).unwrap();
    let token = AccessToken::new(TOKEN, issued).unwrap();
    let creds = Credentials {
        client_id: "TEST123".to_owned(),
        token: StreamToken::Access(token),
    };
    let later = Utc.with_ymd_and_hms(2026, 11, 11, 1, 0, 0).unwrap();
    let rig = rig_with(&config(|_| {}), creds, Box::new(move || later));
    let err = rig.engine.connect().await.unwrap_err();
    assert!(err.is_authentication(), "{err:?}");
    assert!(
        err.to_string()
            .starts_with("Access token expired at 2026-11-11T06:00:00+05:30 (tokens are valid until 06:00 IST); log in again"),
        "{err}"
    );
    assert!(!err.to_string().contains(TOKEN));
    assert!(rig.dial.dial_times().is_empty());
    assert_eq!(rig.sink.states(), [Closed]);
    assert_no_task_leak(&handle, base).await;

    // check_token_expiry off: the same token connects.
    let issued = Utc.with_ymd_and_hms(2026, 11, 10, 4, 0, 0).unwrap();
    let creds = Credentials {
        client_id: "TEST123".to_owned(),
        token: StreamToken::Access(AccessToken::new(TOKEN, issued).unwrap()),
    };
    let mut rig = rig_with(
        &config(|c| c.check_token_expiry = false),
        creds,
        Box::new(move || later),
    );
    let peer = connect(&mut rig).await;
    close(&rig.engine, peer).await;
    assert_no_task_leak(&handle, base).await;
}

// ---- messages and snapshots (§9.2, §9.3) ----

#[tokio::test(start_paused = true)]
async fn every_fixture_message_reaches_the_sink_but_ak_and_hk() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let mut peer = connect(&mut rig).await;
    let root = crate::models::tests::fixture("ws_messages.json");
    let mut expected = Vec::new();
    let mut heartbeats = 0;
    for (_, value) in crate::testsupport::object(&root).iter() {
        let frame = value.to_json_string();
        let t = crate::testsupport::string(crate::testsupport::object(value).get("t").unwrap())
            .to_owned();
        match t.as_str() {
            "ak" => {}
            "hk" => heartbeats += 1,
            _ => expected.push(t),
        }
        peer.send_text(&frame).await;
    }
    peer.send_text("not json").await;
    expected.push(String::new());
    rig.sink.until_messages(expected.len()).await;
    assert_eq!(rig.sink.message_types(), expected);
    let messages = rig.sink.messages();
    let (last, typed) = messages.split_last().unwrap();
    assert!(last.starts_with("Unknown"), "{last}");
    assert!(!typed.iter().any(|m| m.starts_with("Unknown")), "{typed:?}");
    assert_eq!(rig.engine.heartbeat_acks(), heartbeats);
    assert_eq!(heartbeats, 1);
    close(&rig.engine, peer).await;
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn a_message_failing_its_model_is_unknown_with_a_warning_naming_fields_only() {
    let (logs, _guard) = capture_logs();
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let mut peer = connect(&mut rig).await;
    peer.send_text(r#"{"t":"om","norenordno":{"secret":"v4lue"},"status":"OPEN"}"#)
        .await;
    rig.sink.until_messages(1).await;
    assert_eq!(rig.sink.message_types(), ["om"]);
    assert!(rig.sink.messages()[0].starts_with("Unknown"));
    let text = logs.text();
    assert!(
        text.contains("Unparseable 'om' stream message delivered as UnknownMessage"),
        "{text}"
    );
    assert!(text.contains("tradesmart.stream"), "{text}");
    assert!(!text.contains("v4lue"), "{text}");
    close(&rig.engine, peer).await;
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn snapshots_merge_acks_and_feeds_before_delivery() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let mut peer = connect(&mut rig).await;
    peer.send_text(r#"{"t":"tk","e":"NSE","tk":"22","lp":"1156.00","v":"819881"}"#)
        .await;
    peer.send_text(r#"{"t":"tf","e":"NSE","tk":"22","lp":"1156.50"}"#)
        .await;
    peer.send_text(r#"{"t":"dk","e":"NSE","tk":"22","bp1":"1156.00"}"#)
        .await;
    peer.send_text(r#"{"t":"df","e":"NSE","tk":"22","bp1":"1156.05"}"#)
        .await;
    peer.send_text(r#"{"t":"om","e":"NSE","tk":"22","norenordno":"1","status":"OPEN"}"#)
        .await;
    rig.sink.until_messages(5).await;
    let snapshot = rig.engine.snapshot(&key("nse|22")).unwrap();
    let pairs: Vec<(&str, &str)> = snapshot
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    assert_eq!(
        pairs,
        [
            ("e", "NSE"),
            ("tk", "22"),
            ("lp", "1156.50"),
            ("v", "819881"),
            ("bp1", "1156.05")
        ]
    );
    assert_eq!(rig.engine.snapshot(&key("NSE|23")), None);
    assert_eq!(
        rig.engine
            .snapshot(&ScripKey::new(Exchange::Unknown("XYZ".into()), "22")),
        None
    );
    close(&rig.engine, peer).await;
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn a_server_ping_is_answered_and_is_not_a_message() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let mut peer = connect(&mut rig).await;
    peer.send_ping().await;
    assert_eq!(peer.recv().await, Received::Pong);
    assert!(rig.sink.message_types().is_empty());
    close(&rig.engine, peer).await;
    assert_no_task_leak(&handle, base).await;
}

// ---- heartbeat, liveness and reconnect (§9.5) ----

#[tokio::test(start_paused = true)]
async fn heartbeats_go_out_on_schedule_and_acks_are_counted() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let mut peer = connect(&mut rig).await;
    let t0 = Instant::now();
    for n in 1..=3u32 {
        assert_eq!(peer.recv_text().await, HEARTBEAT);
        assert_eq!(Instant::now() - t0, Duration::from_secs(30) * n);
        peer.send_text(HK).await;
    }
    assert_eq!(peer.recv_text().await, HEARTBEAT);
    assert_eq!(Instant::now() - t0, Duration::from_secs(120));
    assert_eq!(rig.engine.heartbeat_acks(), 3);
    assert_eq!(rig.engine.state(), Connected);
    assert_eq!(rig.engine.reconnect_count(), 0);
    assert_eq!(rig.dial.dial_times().len(), 1);
    assert!(rig.sink.message_types().is_empty(), "hk is never delivered");
    close(&rig.engine, peer).await;
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn two_heartbeats_of_silence_mark_the_connection_dead_and_reconnect() {
    let (logs, _guard) = capture_logs();
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let peer = connect(&mut rig).await;
    let t0 = Instant::now();
    let Rig { sink, server, .. } = &mut rig;
    // The old server reads (heartbeats) but never answers.
    let (next, ()) = tokio::join!(
        async {
            sink.until_state(Reconnecting, 1).await;
            let mut next = server.accept().await;
            next.auth_ok().await;
            next
        },
        async {
            let mut peer = peer;
            while matches!(peer.recv().await, Received::Text(_)) {}
        }
    );
    sink.until_state(Connected, 2).await;
    assert_eq!(sink.time_of(Reconnecting, 0) - t0, Duration::from_secs(60));
    assert_eq!(
        since(t0, &rig.dial.dial_times()[1..]),
        [Duration::from_millis(60_500)]
    );
    assert_eq!(rig.engine.reconnect_count(), 1);
    let text = logs.text();
    assert!(
        text.contains("No WebSocket message for 60.0s; reconnecting"),
        "{text}"
    );
    close(&rig.engine, next).await;
    assert_no_task_leak(&handle, base).await;
}

/// Any frame keeps the connection alive, control frames included: a server that answers no heartbeat but pings every
/// 20 s is never declared silent.
#[tokio::test(start_paused = true)]
async fn a_ping_keeps_the_connection_alive() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let mut peer = connect(&mut rig).await;
    let t0 = Instant::now();
    let mut next_ping = t0 + Duration::from_secs(20);
    while Instant::now() < t0 + Duration::from_secs(150) {
        match tokio::time::timeout_at(next_ping, peer.recv()).await {
            Ok(Received::End | Received::Close) => panic!("the client dropped the connection"),
            Ok(_) => {}
            Err(_) => {
                peer.send_ping().await;
                next_ping += Duration::from_secs(20);
            }
        }
    }
    assert_eq!(rig.engine.reconnect_count(), 0);
    assert_eq!(rig.dial.dial_times().len(), 1);
    assert_eq!(rig.engine.state(), Connected);
    close(&rig.engine, peer).await;
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn a_normal_close_by_the_server_names_the_likely_second_stream() {
    const HINT: &str = "WebSocket connection closed by the server (code 1000); reconnecting. \
                        If this repeats, another stream is probably using this login: \
                        TradeSmart keeps only the newest stream connection of a login";
    const LOST: &str = "WebSocket connection lost; reconnecting";
    for (code, expected, other) in [(1000, HINT, LOST), (1001, LOST, HINT)] {
        let (logs, _guard) = capture_logs();
        let mut rig = rig(&config(|_| {}));
        let mut peer = connect(&mut rig).await;
        peer.send_close(code).await;
        rig.sink.until_state(Reconnecting, 1).await;
        peer.finish().await;
        let mut next = rig.server.accept().await;
        next.auth_ok().await;
        rig.sink.until_state(Connected, 2).await;
        let text = logs.text();
        assert_eq!(text.matches(expected).count(), 1, "{code}: {text}");
        assert!(!text.contains(other), "{code}: {text}");
        close(&rig.engine, next).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_dropped_connection_reconnects_with_backoff_and_resubscribes_once() {
    let (logs, _guard) = capture_logs();
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let mut peer = connect(&mut rig).await;
    let engine = &rig.engine;
    engine
        .subscribe(SubKind::Touchline, &[key("NSE|3"), key("NSE|1")])
        .await
        .unwrap();
    engine
        .subscribe(SubKind::Depth, &[key("NFO|7")])
        .await
        .unwrap();
    engine.subscribe(SubKind::Orders, &[]).await.unwrap();
    engine.subscribe(SubKind::Positions, &[]).await.unwrap();
    assert_eq!(peer.recv_text().await, r#"{"t":"t","k":"NSE|3#NSE|1"}"#);
    assert_eq!(peer.recv_text().await, r#"{"t":"d","k":"NFO|7"}"#);
    assert_eq!(peer.recv_text().await, r#"{"t":"o","actid":"TEST123"}"#);
    assert_eq!(peer.recv_text().await, r#"{"t":"p","uid":"TEST123"}"#);

    rig.dial.refuse_next(2);
    let lost_at = Instant::now();
    peer.drop_connection();
    rig.sink.until_state(Reconnecting, 1).await;
    // A subscription while reconnecting only registers: the replay sends it, once.
    engine
        .subscribe(SubKind::Touchline, &[key("NSE|9")])
        .await
        .unwrap();
    let mut next = rig.server.accept().await;
    next.auth_ok().await;
    assert_eq!(
        next.recv_text().await,
        r#"{"t":"t","k":"NSE|1#NSE|3#NSE|9"}"#
    );
    assert_eq!(next.recv_text().await, r#"{"t":"d","k":"NFO|7"}"#);
    assert_eq!(next.recv_text().await, r#"{"t":"o","actid":"TEST123"}"#);
    assert_eq!(next.recv_text().await, r#"{"t":"p","uid":"TEST123"}"#);
    rig.sink.until_state(Connected, 2).await;
    assert_eq!(
        since(lost_at, &rig.dial.dial_times()[1..]),
        [
            Duration::from_millis(500),
            Duration::from_millis(1500),
            Duration::from_millis(3500)
        ]
    );
    assert_eq!(engine.reconnect_count(), 1);
    assert_eq!(
        rig.sink.states(),
        [
            Connecting,
            Authenticating,
            Connected,
            Reconnecting,
            Connected
        ]
    );
    // Nothing else was sent: the next frame is the heartbeat, 30 s after the reconnect.
    assert_eq!(next.recv_text().await, HEARTBEAT);
    let text = logs.text();
    assert!(
        text.contains("WebSocket connection lost; reconnecting"),
        "{text}"
    );
    assert!(
        text.contains("Reconnect attempt 1 failed: WebSocket connection failed: connection error"),
        "{text}"
    );
    assert!(text.contains("Reconnect attempt 2 failed"), "{text}");
    close(&rig.engine, next).await;
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn an_exhausted_budget_ends_the_stream_with_a_network_error() {
    let (logs, _guard) = capture_logs();
    let (handle, base) = baseline();
    let mut rig = rig(&config(|c| c.reconnect_max_attempts = Some(3)));
    let peer = connect(&mut rig).await;
    rig.dial.refuse_next(usize::MAX);
    let lost_at = Instant::now();
    peer.drop_connection();
    rig.sink.until_ended().await;
    assert_eq!(
        rig.sink.ended(),
        Some(Some((
            "NetworkError".to_owned(),
            "reconnect attempts exhausted".to_owned()
        )))
    );
    assert_eq!(
        since(lost_at, &rig.dial.dial_times()[1..]),
        [
            Duration::from_millis(500),
            Duration::from_millis(1500),
            Duration::from_millis(3500)
        ]
    );
    assert_eq!(
        rig.sink.states(),
        [Connecting, Authenticating, Connected, Reconnecting, Closed]
    );
    assert!(
        logs.text()
            .contains("Stream stopped: reconnect attempts exhausted")
    );
    let err = rig
        .engine
        .subscribe(SubKind::Orders, &[])
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), CLOSED_MESSAGE);
    rig.engine.close().await;
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn the_budget_refills_only_after_a_connection_that_held() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|c| c.reconnect_max_attempts = Some(1)));
    let peer = connect(&mut rig).await;

    // Lost at once, reconnected by the one attempt the budget allows.
    peer.drop_connection();
    let mut second = rig.server.accept().await;
    second.auth_ok().await;
    rig.sink.until_state(Connected, 2).await;

    // This connection holds for 2 x the heartbeat interval: the budget refills, so the next loss reconnects.
    for _ in 0..3 {
        assert_eq!(second.recv_text().await, HEARTBEAT);
        second.send_text(HK).await;
    }
    second.drop_connection();
    let mut third = rig.server.accept().await;
    third.auth_ok().await;
    rig.sink.until_state(Connected, 3).await;
    assert_eq!(rig.engine.reconnect_count(), 2);

    // Lost at once again: the one attempt was used and not refilled, so the stream ends.
    third.drop_connection();
    rig.dial.refuse_next(usize::MAX);
    rig.sink.until_ended().await;
    assert_eq!(
        rig.sink.ended(),
        Some(Some((
            "NetworkError".to_owned(),
            "reconnect attempts exhausted".to_owned()
        )))
    );
    rig.engine.close().await;
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn an_expired_token_before_a_reconnect_ends_the_stream_without_a_socket() {
    let (handle, base) = baseline();
    let issued = Utc.with_ymd_and_hms(2026, 11, 10, 4, 0, 0).unwrap();
    let clock = Arc::new(Mutex::new(
        Utc.with_ymd_and_hms(2026, 11, 10, 5, 0, 0).unwrap(),
    ));
    let read = clock.clone();
    let creds = Credentials {
        client_id: "TEST123".to_owned(),
        token: StreamToken::Access(AccessToken::new(TOKEN, issued).unwrap()),
    };
    let mut rig = rig_with(
        &config(|_| {}),
        creds,
        Box::new(move || *read.lock().unwrap()),
    );
    let peer = connect(&mut rig).await;
    // Past 06:00 IST the next morning: a connected stream is not ended by the SDK ...
    *clock.lock().unwrap() = Utc.with_ymd_and_hms(2026, 11, 11, 1, 0, 0).unwrap();
    assert_eq!(rig.engine.state(), Connected);
    // ... but the reconnect after a loss checks the token first.
    peer.drop_connection();
    rig.sink.until_ended().await;
    let (name, text) = rig.sink.ended().unwrap().unwrap();
    assert_eq!(name, "AuthenticationError");
    assert!(text.starts_with("Access token expired at"), "{text}");
    assert_eq!(rig.dial.dial_times().len(), 1, "no socket opened");
    assert_eq!(
        rig.sink.states(),
        [Connecting, Authenticating, Connected, Reconnecting, Closed]
    );
    rig.engine.close().await;
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn a_rejection_on_a_reconnect_is_terminal() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let peer = connect(&mut rig).await;
    peer.drop_connection();
    let mut next = rig.server.accept().await;
    next.expect_auth().await;
    next.send_text(r#"{"t":"ak","s":"Not_Ok"}"#).await;
    let ((), ()) = tokio::join!(rig.sink.until_ended(), next.finish());
    assert_eq!(
        rig.sink.ended(),
        Some(Some((
            "AuthenticationError".to_owned(),
            "WebSocket authentication rejected (s=Not_Ok) (this stream: production, 127.0.0.1:9)"
                .to_owned()
        )))
    );
    assert_eq!(rig.dial.dial_times().len(), 2);
    rig.engine.close().await;
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn an_ack_timeout_on_a_reconnect_is_a_failed_attempt() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let peer = connect(&mut rig).await;
    let lost_at = Instant::now();
    peer.drop_connection();
    // First attempt: the server never answers the connect frame (a timeout after 10 s, a failed attempt).
    let mut silent = rig.server.accept().await;
    silent.expect_auth().await;
    let (mut next, ()) = tokio::join!(rig.server.accept(), silent.finish());
    next.auth_ok().await;
    rig.sink.until_state(Connected, 2).await;
    // 0.5 s back-off, 10 s timeout and the close handshake the server answers at once, then 1 s back-off.
    assert_eq!(
        since(lost_at, &rig.dial.dial_times()[1..]),
        [Duration::from_millis(500), Duration::from_millis(11_500)]
    );
    close(&rig.engine, next).await;
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_write_reconnects() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let peer = connect(&mut rig).await;
    let t0 = Instant::now();
    peer.fail_client_writes();
    // The heartbeat at 30 s cannot be written: the connection is lost and the stream reconnects.
    let mut next = rig.server.accept().await;
    next.auth_ok().await;
    rig.sink.until_state(Connected, 2).await;
    assert_eq!(
        rig.sink.time_of(Reconnecting, 0) - t0,
        Duration::from_secs(30)
    );
    assert_eq!(
        since(t0, &rig.dial.dial_times()[1..]),
        [Duration::from_millis(30_500)]
    );
    assert_eq!(rig.engine.reconnect_count(), 1);
    assert_eq!(rig.sink.ended(), None);
    drop(peer);
    close(&rig.engine, next).await;
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn a_message_over_the_limit_drops_the_connection_and_reconnects() {
    let (logs, _guard) = capture_logs();
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let mut peer = connect(&mut rig).await;
    let big = format!(r#"{{"t":"tk","ts":"{}"}}"#, "x".repeat(1 << 20));
    let Rig { server, .. } = &mut rig;
    let (_, mut next) = tokio::join!(peer.try_send_text(&big), server.accept());
    next.auth_ok().await;
    rig.sink.until_state(Connected, 2).await;
    assert!(rig.sink.message_types().is_empty());
    assert!(
        logs.text()
            .contains("WebSocket message over 1048576 bytes; connection dropped")
    );
    drop(peer);
    close(&rig.engine, next).await;
    assert_no_task_leak(&handle, base).await;
}

// ---- subscriptions (§9.4) ----

#[tokio::test(start_paused = true)]
async fn the_1001st_subscription_is_refused_and_nothing_is_sent() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let mut peer = connect(&mut rig).await;
    let engine = &rig.engine;
    let keys: Vec<ScripKey> = (0..1000).map(|n| key(&format!("NSE|{n}"))).collect();
    engine.subscribe(SubKind::Touchline, &keys).await.unwrap();
    let frame = peer.recv_text().await;
    assert!(frame.starts_with(r#"{"t":"t","k":"NSE|0#NSE|1#"#));
    assert_eq!(frame.matches('#').count(), 999);

    for (kind, k) in [(SubKind::Depth, "NSE|1"), (SubKind::Touchline, "NSE|1000")] {
        let err = engine.subscribe(kind, &[key(k)]).await.unwrap_err();
        assert!(err.is_subscription_limit(), "{err:?}");
        assert_eq!(
            err.to_string(),
            "Subscription limit exceeded: 1001 > 1000 per connection"
        );
    }
    // A key already held does not count again, and is sent again (a fresh acknowledgement).
    engine
        .subscribe(SubKind::Touchline, &[key("NSE|5")])
        .await
        .unwrap();
    assert_eq!(peer.recv_text().await, r#"{"t":"t","k":"NSE|5"}"#);
    // Unsubscribing frees room.
    engine
        .unsubscribe(SubKind::Touchline, &[key("NSE|0")])
        .await
        .unwrap();
    assert_eq!(peer.recv_text().await, r#"{"t":"u","k":"NSE|0"}"#);
    engine
        .subscribe(SubKind::Depth, &[key("NSE|1")])
        .await
        .unwrap();
    assert_eq!(peer.recv_text().await, r#"{"t":"d","k":"NSE|1"}"#);
    close(&rig.engine, peer).await;
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn subscriptions_before_connect_are_replayed_and_unsubscribe_frames_are_exact() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let engine = &rig.engine;
    engine
        .subscribe(
            SubKind::Touchline,
            &[key("nse|22"), key("NSE|22"), key("BSE|1")],
        )
        .await
        .unwrap();
    engine.subscribe(SubKind::Positions, &[]).await.unwrap();
    engine.subscribe(SubKind::Touchline, &[]).await.unwrap();
    let mut peer = connect(&mut rig).await;
    assert_eq!(peer.recv_text().await, r#"{"t":"t","k":"BSE|1#NSE|22"}"#);
    assert_eq!(peer.recv_text().await, r#"{"t":"p","uid":"TEST123"}"#);

    let engine = &rig.engine;
    let err = engine
        .subscribe(
            SubKind::Depth,
            &[key("NSE|1"), ScripKey::new(Exchange::Nse, "a b")],
        )
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Invalid request parameters: instruments.1 (invalid token)"
    );
    engine
        .unsubscribe(SubKind::Touchline, &[key("NSE|22"), key("NSE|23")])
        .await
        .unwrap();
    engine
        .subscribe(SubKind::Depth, &[key("MCX|9")])
        .await
        .unwrap();
    engine
        .unsubscribe(SubKind::Depth, &[key("MCX|9")])
        .await
        .unwrap();
    engine.subscribe(SubKind::Orders, &[]).await.unwrap();
    engine.unsubscribe(SubKind::Orders, &[]).await.unwrap();
    engine.unsubscribe(SubKind::Positions, &[]).await.unwrap();
    for want in [
        r#"{"t":"u","k":"NSE|22#NSE|23"}"#,
        r#"{"t":"d","k":"MCX|9"}"#,
        r#"{"t":"ud","k":"MCX|9"}"#,
        r#"{"t":"o","actid":"TEST123"}"#,
        r#"{"t":"uo"}"#,
        r#"{"t":"up"}"#,
    ] {
        assert_eq!(peer.recv_text().await, want);
    }
    close(&rig.engine, peer).await;
    assert_no_task_leak(&handle, base).await;
}

// ---- close (§9.6, §9.7) ----

#[tokio::test(start_paused = true)]
async fn close_with_a_silent_server_gives_up_after_the_close_timeout() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let peer = connect(&mut rig).await;
    let t0 = Instant::now();
    rig.engine.close().await;
    assert_eq!(Instant::now() - t0, Duration::from_secs(2));
    assert_eq!(rig.engine.state(), Closed);
    assert_eq!(rig.sink.ended(), Some(None));
    drop(peer);
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn close_is_idempotent_and_concurrent_closes_wait_for_the_same_end() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let peer = connect(&mut rig).await;
    tokio::join!(rig.engine.close(), rig.engine.close(), peer.finish());
    rig.engine.close().await;
    assert_eq!(
        rig.sink.trace(),
        [
            "state:CONNECTING",
            "state:AUTHENTICATING",
            "state:CONNECTED",
            "state:CLOSED",
            "ended:-"
        ]
    );
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn dropping_the_engine_ends_its_tasks() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let peer = connect(&mut rig).await;
    let Rig { engine, .. } = rig;
    drop(engine);
    peer.finish().await;
    assert_no_task_leak(&handle, base).await;
}

// ---- lock scope, heartbeat catch-up, concurrency ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_reader_keeps_delivering_while_a_subscribe_checks_its_keys() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let mut peer = connect(&mut rig).await;
    let Rig { engine, sink, .. } = rig;
    let engine = Arc::new(engine);
    // The subscription's key check is held open by a test hook (called right after the keys are checked, on the
    // subscribing thread) until the reader has delivered a frame sent meanwhile, or 5 s have passed. No timer
    // resolution and no machine speed decide the outcome: only whether the check blocks the reader.
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let entered_tx = Mutex::new(Some(entered_tx));
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    engine.set_validated_hook(move || {
        if let Some(entered) = entered_tx.lock().unwrap().take() {
            let _ = entered.send(());
        }
        let _ = release_rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10));
    });
    let subscriber = std::thread::spawn({
        let engine = engine.clone();
        move || {
            futures_util::FutureExt::now_or_never(
                engine.subscribe(SubKind::Touchline, &[key("NSE|22")]),
            )
            .unwrap()
        }
    });
    entered_rx.await.unwrap();
    peer.send_text(r#"{"t":"om","norenordno":"1","status":"OPEN"}"#)
        .await;
    let delivered = tokio::time::timeout(Duration::from_secs(5), sink.until_messages(1))
        .await
        .is_ok();
    release_tx.send(()).unwrap();
    subscriber.join().unwrap().unwrap();
    assert!(
        delivered,
        "the reader was blocked while the subscription checked its keys"
    );
    assert_eq!(peer.recv_text().await, r#"{"t":"t","k":"NSE|22"}"#);
    close(&engine, peer).await;
    drop(engine);
    assert_no_task_leak(&handle, base).await;
}

#[tokio::test(start_paused = true)]
async fn a_stalled_schedule_sends_one_heartbeat_not_a_burst() {
    let (handle, base) = baseline();
    let mut rig = rig(&config(|_| {}));
    let mut peer = connect(&mut rig).await;
    let t0 = Instant::now();
    // A frame waits for the reader when the clock jumps 5 x the interval, so the connection is alive afterwards.
    peer.send_text(r#"{"t":"om","norenordno":"1","status":"OPEN"}"#)
        .await;
    tokio::time::advance(Duration::from_secs(150)).await;
    let mut at_stall = 0;
    loop {
        assert_eq!(peer.recv_text().await, HEARTBEAT);
        let at = Instant::now() - t0;
        if at == Duration::from_secs(150) {
            at_stall += 1;
        } else {
            assert_eq!(at, Duration::from_secs(180));
            break;
        }
    }
    assert_eq!(
        at_stall, 1,
        "one heartbeat after the stall, then the schedule"
    );
    assert_eq!(rig.engine.state(), Connected);
    assert_eq!(rig.engine.reconnect_count(), 0);
    close(&rig.engine, peer).await;
    assert_no_task_leak(&handle, base).await;
}

/// The keys of a `t` or `u` frame, with its type.
fn keyed(frame: &str) -> Option<(&str, Vec<&str>)> {
    let rest = frame.strip_prefix(r#"{"t":""#)?;
    let (t, rest) = rest.split_once(r#"","k":""#)?;
    let keys = rest.strip_suffix(r#""}"#)?;
    Some((t, keys.split('#').collect()))
}

/// The server of the stress test: drops each connection after a few milliseconds until `stop` is set, then reads the
/// next connection until the orders frame (the client's last request) and returns every connection's frames.
async fn serve_churn(
    mut server: DuplexWsServer,
    first: WsPeer<DuplexStream>,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> (Vec<Vec<String>>, WsPeer<DuplexStream>) {
    let mut connections = Vec::new();
    let mut peer = first;
    let mut n = 0u64;
    loop {
        let mut frames = Vec::new();
        if stop.load(std::sync::atomic::Ordering::SeqCst) {
            loop {
                let frame = peer.recv_text().await;
                let done = frame.starts_with(r#"{"t":"o""#);
                frames.push(frame);
                if done {
                    connections.push(frames);
                    return (connections, peer);
                }
            }
        }
        let deadline = Instant::now() + Duration::from_millis(2 + n % 5);
        while let Ok(Received::Text(frame)) = tokio::time::timeout_at(deadline, peer.recv()).await {
            frames.push(frame);
        }
        connections.push(frames);
        drop(peer);
        peer = server.accept().await;
        peer.auth_ok().await;
        n += 1;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subscriptions_racing_reconnects_are_sent_exactly_once_per_connection() {
    let (handle, base) = baseline();
    let cfg = config(|c| {
        c.reconnect_backoff_base = Duration::from_millis(1);
        c.reconnect_backoff_cap = Duration::from_millis(2);
        c.reconnect_max_attempts = None;
    });
    let mut rig = rig(&cfg);
    let peer = connect(&mut rig).await;
    let Rig {
        engine,
        sink,
        server,
        ..
    } = rig;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let server_task = tokio::spawn(serve_churn(server, peer, stop.clone()));

    let mut expected = std::collections::BTreeSet::new();
    for i in 0..400usize {
        engine
            .subscribe(SubKind::Touchline, &[key(&format!("NSE|{i}"))])
            .await
            .unwrap();
        expected.insert(format!("NSE|{i}"));
        if i >= 5 && i % 2 == 0 {
            let gone = format!("NSE|{}", i - 5);
            engine
                .unsubscribe(SubKind::Touchline, &[key(&gone)])
                .await
                .unwrap();
            expected.remove(&gone);
        }
        if i % 8 == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    engine.subscribe(SubKind::Orders, &[]).await.unwrap();
    let (connections, last) = server_task.await.unwrap();

    assert!(
        connections.len() >= 5,
        "only {} connections",
        connections.len()
    );
    for (c, frames) in connections.iter().enumerate() {
        let mut subscribed = std::collections::HashSet::new();
        let mut unsubscribed = std::collections::HashSet::new();
        for frame in frames {
            match keyed(frame) {
                Some(("t", keys)) => {
                    for k in keys {
                        assert!(subscribed.insert(k), "connection {c}: {k} subscribed twice");
                    }
                }
                Some(("u", keys)) => {
                    for k in keys {
                        assert!(
                            subscribed.contains(k),
                            "connection {c}: {k} unsubscribed, never subscribed"
                        );
                        assert!(
                            unsubscribed.insert(k),
                            "connection {c}: {k} unsubscribed twice"
                        );
                    }
                }
                _ => {}
            }
        }
    }
    // The last connection ends with exactly the keys the client holds.
    let mut held = std::collections::BTreeSet::new();
    for frame in connections.last().unwrap() {
        match keyed(frame) {
            Some(("t", keys)) => held.extend(keys.into_iter().map(str::to_owned)),
            Some(("u", keys)) => {
                for k in keys {
                    held.remove(k);
                }
            }
            _ => {}
        }
    }
    assert_eq!(held, expected);
    assert!(engine.reconnect_count() >= 4);
    assert_eq!(sink.ended(), None);
    close(&engine, last).await;
    assert_no_task_leak(&handle, base).await;
}

#[test]
fn an_empty_client_id_or_a_bad_config_is_refused() {
    let (dial, _rx) = DuplexDial::new();
    let dial = Arc::new(dial);
    let sink = Arc::new(Recorder::default());
    let mut creds = creds();
    creds.client_id = " ".to_owned();
    let err = StreamEngine::new(creds, &config(|_| {}), dial.clone(), sink.clone())
        .err()
        .unwrap();
    assert!(err.is_configuration());
    let err = StreamEngine::new(
        self::creds(),
        &config(|c| c.ws_url = "http://x/".to_owned()),
        dial,
        sink,
    )
    .err()
    .unwrap();
    assert!(err.is_configuration());
}

#[test]
fn connect_outside_a_runtime_is_a_configuration_error() {
    let (dial, _rx) = DuplexDial::new();
    let engine = StreamEngine::new(
        creds(),
        &config(|_| {}),
        Arc::new(dial),
        Arc::new(Recorder::default()),
    )
    .unwrap();
    let err = futures_util::FutureExt::now_or_never(engine.connect())
        .unwrap()
        .unwrap_err();
    assert!(err.is_configuration(), "{err:?}");
    assert_eq!(engine.state(), StreamState::Disconnected);
}

/// A sink that panics when told `RECONNECTING`, which the supervisor task reports (a stand-in for any panic inside
/// that task).
struct PanickingSink(Arc<Recorder>);

impl Sink for PanickingSink {
    fn push(&self, msg: StreamMessage) {
        self.0.push(msg);
    }

    fn event(&self, ev: StreamEvent) {
        if matches!(ev, StreamEvent::State(Reconnecting)) {
            panic!("synthetic panic inside the supervisor");
        }
        self.0.event(ev);
    }
}

/// The supervisor task ending early (here a panic) still ends the stream with an internal error, so `close()` and
/// every wait for the end return instead of hanging.
#[tokio::test]
async fn a_supervisor_that_ends_early_still_ends_the_stream() {
    let (dial, rx) = DuplexDial::new();
    let recorder = Arc::new(Recorder::default());
    let engine = StreamEngine::build(
        creds(),
        &config(|_| {}),
        Arc::new(dial),
        Arc::new(PanickingSink(recorder.clone())),
        |_| 0,
        Box::new(|| DateTime::<Utc>::from(std::time::SystemTime::now())),
    )
    .unwrap();
    let mut server = DuplexWsServer::new(rx);
    let (result, peer) = tokio::join!(engine.connect(), async {
        let mut peer = server.accept().await;
        peer.auth_ok().await;
        peer
    });
    result.unwrap();
    // The connection is lost: the supervisor reports RECONNECTING, and the sink panics there.
    drop(peer);
    tokio::time::timeout(Duration::from_secs(5), recorder.until_ended())
        .await
        .expect("the stream never ended after its supervisor stopped");
    let (name, _) = recorder.ended().unwrap().unwrap();
    assert_eq!(name, "TradeSmartError");
    tokio::time::timeout(Duration::from_secs(5), engine.close())
        .await
        .expect("close() hung after the supervisor stopped");
}
