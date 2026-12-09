//! The broker's stream endpoint: WebSocket connections on the broker's own listener (a connection whose request
//! starts `GET /NorenWSAPI/` is handed to tokio-tungstenite's accept, every other one to the HTTP server), each with
//! its subscriptions and one ordered outgoing queue, so everything sent to a connection arrives in the order it was
//! queued. The state's messages (`om`, `pm`, `tf`, `df`) are queued while the state is locked, so they reach every
//! connection in the order the changes were made.
//!
//! Lock order: the state, then the hub. Nothing is written to a socket while a lock is held, and queuing never waits.

use std::collections::{HashMap, HashSet};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::future::{Either, select};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use super::replies::field;
use super::state::State;
use super::stream_routes::reply;
use crate::raw::RawObject;

/// The path of the stream URL.
pub(crate) const WS_PATH: &str = "/NorenWSAPI/";

/// How a stream connection's request starts (the method and [`WS_PATH`]).
const STREAM_REQUEST: &[u8] = b"GET /NorenWSAPI/";

/// The largest frame the broker reads from a client.
const MAX_FRAME: usize = 1 << 20;

/// How long to wait for more of a request's first bytes when they arrive split.
const PEEK_PAUSE: Duration = Duration::from_millis(1);

/// One connection's subscriptions and its outgoing queue.
pub(crate) struct Conn {
    pub(crate) touchline: HashSet<String>,
    pub(crate) depth: HashSet<String>,
    pub(crate) orders: bool,
    pub(crate) positions: bool,
    outbox: mpsc::UnboundedSender<String>,
    /// Dropped (or fired) to cut the connection with no closing handshake.
    cut: Option<oneshot::Sender<()>>,
}

impl Conn {
    /// Whether a state message goes to this connection.
    fn wants(&self, event: &RawObject) -> bool {
        let key = || format!("{}|{}", field(event, "e"), field(event, "tk"));
        match field(event, "t").as_str() {
            "om" => self.orders,
            "pm" => self.positions,
            "tf" => self.touchline.contains(&key()),
            "df" => self.depth.contains(&key()),
            _ => false,
        }
    }
}

/// The stream connections of one broker and the stream drills.
#[derive(Default)]
pub(crate) struct StreamHub {
    conns: Mutex<HashMap<u64, Conn>>,
    next_id: AtomicU64,
    /// The next connect is answered `Not_Ok`.
    refuse_login: AtomicBool,
    /// Heartbeats are not answered.
    silenced: AtomicBool,
}

impl StreamHub {
    fn conns(&self) -> MutexGuard<'_, HashMap<u64, Conn>> {
        self.conns.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Registers a connection; its id.
    fn add(&self, outbox: mpsc::UnboundedSender<String>, cut: oneshot::Sender<()>) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let conn = Conn {
            touchline: HashSet::new(),
            depth: HashSet::new(),
            orders: false,
            positions: false,
            outbox,
            cut: Some(cut),
        };
        self.conns().insert(id, conn);
        id
    }

    /// Changes the subscriptions of connection `id` (gone: nothing).
    pub(crate) fn update(&self, id: u64, change: impl FnOnce(&mut Conn)) {
        if let Some(conn) = self.conns().get_mut(&id) {
            change(conn);
        }
    }

    /// Queues each state message for every connection subscribed to it; never waits (called with the state locked).
    pub(crate) fn push(&self, events: &[RawObject]) {
        let conns = self.conns();
        if conns.is_empty() {
            return;
        }
        for event in events {
            let mut text = None;
            for conn in conns.values().filter(|c| c.wants(event)) {
                let data = text.get_or_insert_with(|| event.to_json_string()).clone();
                // A connection that has ended is forgotten by its own task.
                let _ = conn.outbox.send(data);
            }
        }
    }

    /// Cuts every open connection at once, with no closing handshake: the clients reconnect.
    pub(crate) fn drop_all(&self) {
        let cuts: Vec<_> = self
            .conns()
            .values_mut()
            .filter_map(|c| c.cut.take())
            .collect();
        drop(cuts);
    }

    /// Answers the next connect with `Not_Ok`.
    pub(crate) fn refuse_next_login(&self) {
        self.refuse_login.store(true, Ordering::SeqCst);
    }

    /// Whether this connect is refused (the refusal is used up).
    pub(crate) fn take_refusal(&self) -> bool {
        self.refuse_login.swap(false, Ordering::SeqCst)
    }

    pub(crate) fn set_silenced(&self, silenced: bool) {
        self.silenced.store(silenced, Ordering::SeqCst);
    }

    pub(crate) fn is_silenced(&self) -> bool {
        self.silenced.load(Ordering::SeqCst)
    }
}

/// Forgets the connection when its task ends (or is aborted).
struct Registered<'a> {
    hub: &'a StreamHub,
    id: u64,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        self.hub.conns().remove(&self.id);
    }
}

/// What a new connection is, from the start of its request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A WebSocket upgrade of the stream path: tokio-tungstenite's accept takes it.
    Stream,
    /// Anything else: the HTTP server takes it (a plain `GET` of the stream path is answered 404 there).
    Http,
}

/// What the connection is, read without consuming anything: a `GET /NorenWSAPI/...` whose request head holds an
/// `Upgrade: websocket` header is a stream connection, anything else HTTP. `None` when the head (as far as it decides)
/// has not arrived within [`CLASSIFY_LIMIT`]: the caller drops the connection.
pub(crate) async fn classify(stream: &TcpStream) -> Option<Kind> {
    tokio::time::timeout(CLASSIFY_LIMIT, peek_kind(stream))
        .await
        .ok()
}

/// How long a new connection may take to send the part of its request that decides what it is.
const CLASSIFY_LIMIT: Duration = Duration::from_secs(1);

/// The most of a stream request's head read to find its `Upgrade` header; a longer head is HTTP's to answer.
const MAX_HEAD: usize = 8 * 1024;

async fn peek_kind(stream: &TcpStream) -> Kind {
    let mut buf = vec![0_u8; MAX_HEAD];
    let mut seen_before = 0;
    loop {
        let n = match stream.peek(&mut buf).await {
            Ok(0) | Err(_) => return Kind::Http,
            Ok(n) => n,
        };
        let seen = buf.get(..n).unwrap_or_default();
        let prefix = seen.get(..STREAM_REQUEST.len().min(n)).unwrap_or_default();
        if !STREAM_REQUEST.starts_with(prefix) {
            return Kind::Http;
        }
        if n >= STREAM_REQUEST.len() {
            if let Some(end) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
                return if upgrades_to_websocket(seen.get(..end).unwrap_or_default()) {
                    Kind::Stream
                } else {
                    Kind::Http
                };
            }
            if n == MAX_HEAD {
                return Kind::Http;
            }
        }
        if n == seen_before {
            // Nothing new has arrived: look again shortly (bounded by the caller's deadline).
            tokio::time::sleep(PEEK_PAUSE).await;
        }
        seen_before = n;
    }
}

/// Whether a request head holds an `Upgrade` header naming `websocket` (letter case ignored).
fn upgrades_to_websocket(head: &[u8]) -> bool {
    head.split(|b| *b == b'\n').any(|line| {
        let line = String::from_utf8_lossy(line).to_ascii_lowercase();
        line.strip_prefix("upgrade:")
            .is_some_and(|value| value.contains("websocket"))
    })
}

/// What woke the connection's task.
enum Wake {
    Frame(Option<Result<Message, tokio_tungstenite::tungstenite::Error>>),
    Send(Option<String>),
    Cut,
}

/// Serves one stream connection: the WebSocket handshake, then the client's frames and the queued messages, until the
/// client closes it, it breaks, or it is cut (`drop_stream`, or the broker stops and aborts this task).
pub(crate) async fn serve_stream(stream: TcpStream, state: Arc<State>) {
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME))
        .max_frame_size(Some(MAX_FRAME));
    let Ok(mut ws) = tokio_tungstenite::accept_async_with_config(stream, Some(config)).await else {
        return; // not a WebSocket handshake: the connection ends
    };
    let (outbox, mut queued) = mpsc::unbounded_channel();
    let (cut, mut cut_signal) = oneshot::channel();
    let id = state.hub.add(outbox.clone(), cut);
    let _registered = Registered {
        hub: &state.hub,
        id,
    };
    loop {
        let wake = {
            let frame = ws.next();
            let send = pin!(queued.recv());
            match select(select(frame, send), &mut cut_signal).await {
                Either::Left((Either::Left((frame, _)), _)) => Wake::Frame(frame),
                Either::Left((Either::Right((text, _)), _)) => Wake::Send(text),
                Either::Right(_) => Wake::Cut,
            }
        };
        match wake {
            Wake::Frame(Some(Ok(Message::Text(text)))) => {
                reply(&state, id, &outbox, text.as_bytes());
            }
            Wake::Frame(Some(Ok(Message::Binary(data)))) => reply(&state, id, &outbox, &data),
            // Ping, pong and close are answered by tungstenite; after a close, the next read ends the connection.
            Wake::Frame(Some(Ok(_))) => {}
            Wake::Send(Some(text)) => {
                if ws.send(Message::text(text)).await.is_err() {
                    break;
                }
            }
            // Closed, broken, or cut: dropping the socket ends the connection with no closing handshake.
            Wake::Frame(Some(Err(_)) | None) | Wake::Send(None) | Wake::Cut => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stream_request_prefix_is_the_get_of_the_stream_path() {
        assert_eq!(STREAM_REQUEST, format!("GET {WS_PATH}").as_bytes());
    }

    #[test]
    fn only_an_upgrade_header_naming_websocket_makes_a_stream_request() {
        let head = |h: &str| format!("GET /NorenWSAPI/ HTTP/1.1\r\nHost: x\r\n{h}");
        for yes in [
            "Upgrade: websocket",
            "upgrade:WebSocket",
            "UPGRADE: h2c, websocket",
        ] {
            assert!(upgrades_to_websocket(head(yes).as_bytes()), "{yes}");
        }
        for no in [
            "Connection: upgrade",
            "Upgrade: h2c",
            "X-Upgrade: websocket",
            "",
        ] {
            assert!(!upgrades_to_websocket(head(no).as_bytes()), "{no}");
        }
    }
}
