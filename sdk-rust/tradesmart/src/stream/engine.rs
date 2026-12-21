//! The stream engine behind the streams, one per stream (contract §9.1–9.6): connect and the connect
//! acknowledgement, the auth timeout, heartbeat and liveness, reconnect with back-off and replay, snapshots, the
//! subscription limit and the state machine.
//!
//! Everything the engine reports goes to one [`Sink`], in one order: messages in arrival order, each state change
//! once, and the end last. The sink is called with the engine's lock held, from the reader task for messages and
//! from whichever task changes the state, so a message and a state change never overtake each other. It must only
//! hand the value on and return: it never blocks or awaits (contract §9.7, the reader is never blocked by user
//! code), and it never calls the engine (other than [`StreamEngine::state`] and the other lock-free readers).
//!
//! **Lock order (no ABBA deadlock).** The engine lock (a std mutex) is held while `push`/`event` run, so:
//! - `push`/`event` must never call [`StreamEngine::subscribe`], [`StreamEngine::unsubscribe`],
//!   [`StreamEngine::connect`] or [`StreamEngine::close`]: they take the same lock, which is not re-entrant (the
//!   calling task deadlocks on itself);
//! - the delivery layer must never call those methods while it holds any lock of its own that `push`/`event` also
//!   take (engine lock → sink lock in the reader, sink lock → engine lock in the caller: a deadlock between two
//!   threads). Take the sink's lock, copy what is needed, release it, then call the engine.
//!
//! [`StreamEngine::snapshot`] takes only the snapshot lock, never held while the sink runs, and is safe anywhere.
//!
//! Tasks: per connection one reader (it only reads, parses, updates snapshots and calls the sink) and one writer
//! (it writes the frames queued for it, each bounded by twice the heartbeat interval); one supervisor for the stream's
//! life (the connect, heartbeats, liveness, reconnects and the close). No lock is held across an `.await`:
//! subscriptions queue their frames under the lock and the writer writes them. `close()` ends every task and waits
//! for them. Never logs a frame or the token (contract §13).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures_util::future::{Either, select};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use http::HeaderMap;
use http::header::USER_AGENT;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use super::chain_holders::{ChainFeed, HolderId, HolderTable};
use super::dial::{Dial, WsConn};
use super::message_gen::{ConnectAck, StreamMessage, decode_frame};
use super::proto::{self, CLOSE_TIMEOUT, MAX_MESSAGE_SIZE, MAX_SUBSCRIPTIONS};
use super::scrip_key::{ScripKey, normalise_keys, wire_key};
use super::snapshots::Snapshots;
use super::state::StateCell;
use crate::auth::AccessToken;
use crate::config::ClientConfig;
use crate::error::Error;
use crate::log::{SafeText, ts_debug, ts_error, ts_warn};
use crate::models::StreamState;
use crate::models::support::ParseContext;
use crate::secret::Secret;

/// The refusal of every call on a closed stream (a stream is single-use).
pub(crate) const CLOSED_MESSAGE: &str = "stream is closed; create a new stream";

/// What a subscription is for (contract §9.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubKind {
    /// Touchline (`t` / `u`); takes instrument keys.
    Touchline,
    /// Depth (`d` / `ud`); takes instrument keys.
    Depth,
    /// Order updates (`o` / `uo`); takes no keys.
    Orders,
    /// Position updates (`p` / `up`); takes no keys.
    Positions,
}

/// A change the engine reports besides messages.
#[derive(Debug)]
pub(crate) enum StreamEvent {
    /// The state changed (reported once per transition).
    State(StreamState),
    /// The stream ended, after `CLOSED`: the terminal error, or `None` after `close()` and after a failed initial
    /// connect (whose error `connect()` returns).
    Ended(Option<Error>),
}

/// Where the engine hands what it reports (the delivery layer). Both methods are called with the engine's lock held
/// (a std mutex): they must not block or await, must never call `subscribe`, `unsubscribe`, `connect` or `close` (a
/// self-deadlock), and the delivery layer must never call those methods while holding a lock these methods also take
/// (an ABBA deadlock with the reader). See the module comment's lock order.
pub(crate) trait Sink: Send + Sync {
    /// One message the server sent (never an `ak` or `hk`, which the engine consumes). Never blocks or awaits.
    fn push(&self, msg: StreamMessage);
    /// One state change or the end. Never blocks or awaits.
    fn event(&self, ev: StreamEvent);
}

/// The token a stream connects with.
pub(crate) enum StreamToken {
    /// A token without an issue time: never checked for expiry.
    Plain(Secret),
    /// A token with its expiry, checked (under `check_token_expiry`) before connecting and before each reconnect.
    Access(AccessToken),
}

/// Who connects: the client id (`uid` and `actid` of the connect frame) and the token.
pub(crate) struct Credentials {
    pub(crate) client_id: String,
    pub(crate) token: StreamToken,
}

/// The settings of a validated configuration the engine uses.
pub(super) struct Settings {
    pub(super) ws_url: String,
    pub(super) headers: HeaderMap,
    pub(super) heartbeat: Duration,
    pub(super) auth_timeout: Duration,
    pub(super) max_attempts: Option<u32>,
    pub(super) backoff_base: Duration,
    pub(super) backoff_cap: Duration,
    pub(super) check_token_expiry: bool,
    /// The note an authentication reject ends with (contract §4.2).
    pub(super) auth_note: String,
    /// The environment the stream was built in (its login hints name that environment's login command).
    pub(super) environment: crate::environments::Environment,
}

impl Settings {
    /// Twice the heartbeat interval (saturating): the silence that marks a connection dead, the stay that refills
    /// the reconnect budget and the bound of one write.
    pub(super) fn silence(&self) -> Duration {
        self.heartbeat.saturating_mul(2)
    }
}

/// How a wait of the engine ended badly: the stream started closing, or an error.
pub(super) enum End {
    Closed,
    Failed(Error),
}

/// The subscriptions to restore after every (re)connect (contract §9.4).
#[derive(Debug, Default)]
struct Registry {
    touchline: BTreeSet<String>,
    depth: BTreeSet<String>,
    orders: bool,
    positions: bool,
}

impl Registry {
    /// The frames that restore every subscription: touchline (keys sorted), depth (sorted), orders, positions.
    fn replay(&self, client_id: &str) -> Vec<String> {
        let mut frames = Vec::new();
        if !self.touchline.is_empty() {
            frames.push(proto::keyed_frame("t", &self.touchline));
        }
        if !self.depth.is_empty() {
            frames.push(proto::keyed_frame("d", &self.depth));
        }
        if self.orders {
            frames.push(proto::orders_frame(client_id));
        }
        if self.positions {
            frames.push(proto::positions_frame(client_id));
        }
        frames
    }

    /// The subscriptions (distinct touchline keys plus distinct depth keys) once the distinct keys `added` (also as
    /// the set `added_set`) join the touchline (`touchline`) or the depth keys. It walks the registry, which the limit
    /// keeps at 1000 keys, never the list given: the time under the lock does not grow with the caller's list.
    fn count_with(&self, touchline: bool, added: usize, added_set: &HashSet<&str>) -> usize {
        let (same, other) = if touchline {
            (&self.touchline, &self.depth)
        } else {
            (&self.depth, &self.touchline)
        };
        let held = same
            .iter()
            .filter(|k| added_set.contains(k.as_str()))
            .count();
        same.len() + other.len() + added - held
    }
}

/// The connection whose frames are delivered and to which subscriptions are written.
struct Current {
    id: u64,
    outbox: mpsc::UnboundedSender<Message>,
}

/// The engine's state behind its lock.
#[derive(Default)]
struct Shared {
    started: bool,
    closing: bool,
    ended: bool,
    current: Option<Current>,
    /// The subscriptions; its touchline keys are the union of every holder's (contract §9.4).
    registry: Registry,
    /// Who holds each touchline key: the client and the live option chains.
    holders: HolderTable,
    /// The live option chains' feeds, by holder.
    feeds: HashMap<HolderId, Arc<dyn ChainFeed>>,
    supervisor: Option<JoinHandle<()>>,
}

impl Shared {
    /// Queues `frame` for the current connection when `CONNECTED`; otherwise the (re)connect replay sends the
    /// registry. A writer that already ended drops the frame: the loss is being handled and the replay restores it.
    fn queue(&self, state: StreamState, frame: String) {
        if state == StreamState::Connected {
            if let Some(current) = &self.current {
                let _ = current.outbox.send(Message::text(frame));
            }
        }
    }
}

/// The log line of a normal close (1000) by the server: what it does to an older stream of a login (contract §9.5).
const CLOSED_BY_SERVER: &str = "WebSocket connection closed by the server (code 1000); reconnecting. \
                                If this repeats, another stream is probably using this login: \
                                TradeSmart keeps only the newest stream connection of a login";

/// When the last frame of a connection arrived and how the server closed it (the reader marks it, the supervisor
/// reads it).
pub(super) struct Liveness {
    opened: Instant,
    last: AtomicU64,
    /// The server sent a close frame with the code 1000, a normal close.
    closed_normally: AtomicBool,
}

impl Liveness {
    fn new() -> Self {
        Self {
            opened: Instant::now(),
            last: AtomicU64::new(0),
            closed_normally: AtomicBool::new(false),
        }
    }

    /// Records that a frame arrived now.
    pub(super) fn mark(&self) {
        let since = u64::try_from(self.opened.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.last.store(since, Ordering::Release);
    }

    /// When the last frame arrived (the activation counts as one).
    pub(super) fn last(&self) -> Instant {
        self.opened + Duration::from_nanos(self.last.load(Ordering::Acquire))
    }
}

/// One connection, owned by the supervisor: its two tasks, the queue its writer writes, the first `ak` and a flag
/// set when either task ends (the connection is lost).
pub(super) struct Conn {
    pub(super) id: u64,
    pub(super) outbox: Option<mpsc::UnboundedSender<Message>>,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
    ack: Option<oneshot::Receiver<ConnectAck>>,
    pub(super) lost: watch::Receiver<bool>,
    pub(super) clock: Arc<Liveness>,
    pub(super) connected_at: Instant,
}

/// Sets the connection's lost flag when the task holding it ends (normally, by a failure or aborted).
struct LostOnDrop(Arc<watch::Sender<bool>>);

impl Drop for LostOnDrop {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}

/// The engine's shared part (the supervisor and the connection tasks hold it too).
pub(super) struct Inner {
    creds: Credentials,
    pub(super) settings: Settings,
    dial: Arc<dyn Dial>,
    sink: Arc<dyn Sink>,
    state: StateCell,
    heartbeats: AtomicU64,
    reconnects: AtomicU64,
    shared: Mutex<Shared>,
    pc: Mutex<ParseContext>,
    snapshots: Arc<Snapshots>,
    stop: watch::Sender<bool>,
    ended: watch::Sender<bool>,
    next_id: AtomicU64,
    /// A uniform integer in `[0, n)`: the `U` of the reconnect delay (a test seam).
    pub(super) jitter: fn(u64) -> u64,
    /// The wall clock of the token expiry check (a test seam).
    now: Box<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    /// Called by `subscribe`/`unsubscribe` right after their keys are checked (tests only: it holds the check open
    /// to show the reader is not blocked meanwhile).
    #[cfg(test)]
    validated_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

/// The engine of one stream; see the module comment. Dropping it without `close()` stops its tasks (they end on
/// their own, without waiting).
pub(crate) struct StreamEngine {
    inner: Arc<Inner>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `fut` until it completes, or until the stream starts closing (`None`).
pub(super) async fn or_stop<F: Future>(
    stop: &mut watch::Receiver<bool>,
    fut: F,
) -> Option<F::Output> {
    let fut = pin!(fut);
    let stopped = pin!(stop.wait_for(|s| *s));
    match select(fut, stopped).await {
        Either::Left((out, _)) => Some(out),
        Either::Right(_) => None,
    }
}

impl StreamEngine {
    /// The stream address and the token text the engine connects with (tests only).
    #[cfg(test)]
    pub(crate) fn address_and_token(&self) -> (String, String) {
        (
            self.inner.settings.ws_url.clone(),
            self.inner.token().to_owned(),
        )
    }

    /// The note an authentication reject ends with (tests only).
    #[cfg(test)]
    pub(crate) fn auth_note(&self) -> String {
        self.inner.settings.auth_note.clone()
    }

    /// An engine in `DISCONNECTED`: nothing is opened and no task started until [`StreamEngine::connect`]. The
    /// configuration is validated; an empty client id is `Error::Configuration`.
    pub(crate) fn new(
        creds: Credentials,
        config: &ClientConfig,
        dial: Arc<dyn Dial>,
        sink: Arc<dyn Sink>,
    ) -> Result<Self, Error> {
        Self::build(
            creds,
            config,
            dial,
            sink,
            crate::core::retry::random_below,
            Box::new(|| DateTime::<Utc>::from(std::time::SystemTime::now())),
        )
    }

    /// [`StreamEngine::new`] with the test seams: the reconnect jitter and the expiry clock.
    pub(super) fn build(
        creds: Credentials,
        config: &ClientConfig,
        dial: Arc<dyn Dial>,
        sink: Arc<dyn Sink>,
        jitter: fn(u64) -> u64,
        now: Box<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    ) -> Result<Self, Error> {
        config.validate()?;
        if creds.client_id.trim().is_empty() {
            return Err(Error::configuration("client_id must not be empty"));
        }
        config.warn_plaintext_ws();
        // The one User-Agent builder of the SDK (REST, the WebSocket handshake and the script-master downloads).
        let mut headers = HeaderMap::new();
        headers.insert(
            USER_AGENT,
            crate::net::transport::user_agent_header(&config.user_agent),
        );
        let settings = Settings {
            ws_url: config.ws_url.clone(),
            auth_note: crate::environments::auth_note(config, crate::environments::Side::Stream),
            headers,
            heartbeat: config.heartbeat_interval,
            auth_timeout: config.ws_auth_timeout,
            max_attempts: config.reconnect_max_attempts,
            backoff_base: config.reconnect_backoff_base,
            backoff_cap: config.reconnect_backoff_cap,
            check_token_expiry: config.check_token_expiry,
            environment: config
                .environment
                .unwrap_or(crate::environments::Environment::Production),
        };
        Ok(Self {
            inner: Arc::new(Inner {
                creds,
                settings,
                dial,
                sink,
                state: StateCell::new(),
                heartbeats: AtomicU64::new(0),
                reconnects: AtomicU64::new(0),
                shared: Mutex::new(Shared::default()),
                pc: Mutex::new(ParseContext::new()),
                snapshots: Arc::default(),
                stop: watch::Sender::new(false),
                ended: watch::Sender::new(false),
                next_id: AtomicU64::new(0),
                jitter,
                now,
                #[cfg(test)]
                validated_hook: Mutex::new(None),
            }),
        })
    }

    /// Sets the hook `subscribe`/`unsubscribe` call right after checking their keys (tests only).
    #[cfg(test)]
    pub(super) fn set_validated_hook(&self, hook: impl Fn() + Send + Sync + 'static) {
        *lock(&self.inner.validated_hook) = Some(Arc::new(hook));
    }

    /// The current state (contract §9.6). Lock-free.
    pub(crate) fn state(&self) -> StreamState {
        self.inner.state.get()
    }

    /// The number of successful reconnects. Lock-free.
    pub(crate) fn reconnect_count(&self) -> u64 {
        self.inner.reconnects.load(Ordering::Acquire)
    }

    /// The number of `hk` messages received over all connections of the stream. Lock-free.
    pub(crate) fn heartbeat_acks(&self) -> u64 {
        self.inner.heartbeats.load(Ordering::Acquire)
    }

    /// A copy of the latest merged fields of one instrument (contract §9.3), in the order first seen; `None` for an
    /// instrument never seen or an invalid key.
    pub(crate) fn snapshot(&self, key: &ScripKey) -> Option<Vec<(String, String)>> {
        self.inner.snapshots.get(&wire_key(key)?)
    }

    /// Opens the socket, authenticates and replays the subscriptions (contract §9.1); then the supervisor keeps the
    /// stream up. It may be called once; the initial connect never retries. On failure the stream is `CLOSED` and
    /// the error is returned: `Error::Authentication` (an expired token, or the server rejected the connect),
    /// `Error::RequestTimeout` (no acknowledgement within `ws_auth_timeout`) or `Error::Network`. Dropping the
    /// returned future before it completes closes the stream. Outside a tokio runtime it is
    /// `Error::Configuration` and nothing changes.
    pub(crate) async fn connect(&self) -> Result<(), Error> {
        let inner = &self.inner;
        let result = {
            let mut shared = lock(&inner.shared);
            if shared.closing {
                return Err(Error::tradesmart(CLOSED_MESSAGE));
            }
            if shared.started {
                return Err(Error::tradesmart(
                    "connect() can only be called once per stream",
                ));
            }
            let Ok(runtime) = tokio::runtime::Handle::try_current() else {
                return Err(Error::configuration(
                    "a stream must be connected inside a tokio runtime",
                ));
            };
            shared.started = true;
            if let Err(error) = inner.check_expiry() {
                drop(shared);
                inner.finish(None);
                return Err(error);
            }
            let (tx, rx) = oneshot::channel();
            shared.supervisor = Some(runtime.spawn(Arc::clone(inner).supervise(tx)));
            rx
        };
        let guard = StopOnDrop(Some(&inner.stop));
        let outcome = result
            .await
            .unwrap_or_else(|_| Err(Error::network("stream ended while connecting")));
        guard.disarm();
        outcome
    }

    /// Registers a subscription and, when `CONNECTED`, queues its request, in one step under the lock the
    /// (re)connect replay also holds, so it is sent exactly once (contract §9.4). While not `CONNECTED` only the
    /// registry changes: the replay sends it. Keys are checked and de-duplicated (an empty list does nothing; `keys`
    /// is ignored for orders and positions). Over the 1000-subscription limit it is `Error::SubscriptionLimit` and
    /// nothing is registered or sent; after `close()` (or the end) `Error::TradeSmart`.
    pub(crate) async fn subscribe(&self, kind: SubKind, keys: &[ScripKey]) -> Result<(), Error> {
        self.inner.change(kind, keys, true)
    }

    /// Removes a subscription, as [`StreamEngine::subscribe`] adds one (`u`, `ud`, `uo`, `up`).
    pub(crate) async fn unsubscribe(&self, kind: SubKind, keys: &[ScripKey]) -> Result<(), Error> {
        self.inner.change(kind, keys, false)
    }

    // ---- live option chains (contract §9.4 holders, §9.9) ----

    /// Makes `holder` (a live option chain) a holder of `keys` (valid `EXCH|TOKEN` wire keys) and, when `CONNECTED`,
    /// queues a `t` for those that had no holder, in one step under the lock the replay also holds. Over the
    /// 1000-subscription limit (the union of every holder's keys) it is `Error::SubscriptionLimit` and nothing is
    /// registered or sent; after `close()` (or the end) `Error::TradeSmart`. Returns the keys that got their first
    /// holder (decided under the same lock, so a caller never needs a separate, racy "is it held" check).
    pub(crate) fn chain_acquire(
        &self,
        holder: HolderId,
        keys: &[String],
    ) -> Result<Vec<String>, Error> {
        let inner = &self.inner;
        let mut guard = lock(&inner.shared);
        if guard.closing {
            return Err(Error::tradesmart(CLOSED_MESSAGE));
        }
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let shared = &mut *guard;
        let distinct: HashSet<&str> = keys.iter().map(String::as_str).collect();
        check_limit(shared.registry.count_with(true, distinct.len(), &distinct))?;
        drop(distinct);
        let first = shared.holders.acquire(holder, keys);
        if !first.is_empty() {
            shared.registry.touchline.extend(first.iter().cloned());
            shared.queue(inner.state.get(), proto::keyed_frame("t", &first));
        }
        Ok(first)
    }

    /// Removes `holder` as a holder of `keys` and, when `CONNECTED`, queues a `u` for the keys left without a holder.
    /// Once the stream is closing it does nothing (nothing more is sent).
    pub(crate) fn chain_release(&self, holder: HolderId, keys: &[String]) {
        let inner = &self.inner;
        let mut guard = lock(&inner.shared);
        if guard.closing {
            return;
        }
        let shared = &mut *guard;
        let last = shared.holders.release(holder, keys);
        if !last.is_empty() {
            for key in &last {
                shared.registry.touchline.remove(key);
            }
            shared.queue(inner.state.get(), proto::keyed_frame("u", &last));
        }
    }

    /// Makes `feed` receive the touchline messages of the keys `holder` holds; nothing once the stream is closing.
    pub(crate) fn chain_register(&self, holder: HolderId, feed: Arc<dyn ChainFeed>) {
        let mut shared = lock(&self.inner.shared);
        if !shared.closing {
            shared.feeds.insert(holder, feed);
        }
    }

    /// Stops `holder`'s feed; the keys it holds stay held.
    pub(crate) fn chain_unregister(&self, holder: HolderId) {
        let feed = lock(&self.inner.shared).feeds.remove(&holder);
        drop(feed); // outside the lock
    }

    /// The touchline keys `holder` holds, sorted.
    pub(crate) fn held_by(&self, holder: HolderId) -> Vec<String> {
        lock(&self.inner.shared).holders.held_by(holder)
    }

    /// The stream's snapshots (a chain reads its rows from them, also after the stream is gone).
    pub(crate) fn snapshots(&self) -> Arc<Snapshots> {
        Arc::clone(&self.inner.snapshots)
    }

    /// Stops the stream: ends every wait, closes the socket with a closing handshake of at most `CLOSE_TIMEOUT`
    /// (2 s), waits for the engine's tasks, then reports `CLOSED` and the end. Idempotent: a later call, or a call
    /// while a terminal error is ending the stream, waits for the same end.
    pub(crate) async fn close(&self) {
        let inner = &self.inner;
        let supervisor = {
            let mut shared = lock(&inner.shared);
            shared.closing = true;
            if !shared.started {
                drop(shared);
                inner.finish(None);
                return;
            }
            shared.supervisor.take()
        };
        inner.stop.send_replace(true);
        if let Some(handle) = supervisor {
            let _ = handle.await;
        }
        let mut ended = inner.ended.subscribe();
        let _ = ended.wait_for(|e| *e).await;
    }
}

impl Drop for StreamEngine {
    fn drop(&mut self) {
        self.inner.stop.send_replace(true);
    }
}

/// Ends the stream with an internal error when the supervisor task stops without having ended it (a panic, or the
/// task dropped with its runtime); after a normal end it does nothing ([`Inner::finish`] runs once).
struct FinishOnDrop(Arc<Inner>);

impl Drop for FinishOnDrop {
    fn drop(&mut self) {
        self.0.finish(Some(Error::tradesmart(
            "the stream stopped unexpectedly (internal SDK error or its runtime shut down); create a new stream",
        )));
    }
}

/// Signals the stop when dropped armed (a `connect()` future dropped before its result).
struct StopOnDrop<'a>(Option<&'a watch::Sender<bool>>);

impl StopOnDrop<'_> {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(stop) = self.0 {
            stop.send_replace(true);
        }
    }
}

impl Inner {
    // ---- lifecycle ----

    /// The supervisor task: the initial connect (its result to `result`), then each connection served (writes,
    /// heartbeats, liveness) and the reconnects after a loss, until the stream closes or ends.
    async fn supervise(self: Arc<Self>, result: oneshot::Sender<Result<(), Error>>) {
        // Every return below finishes the stream itself; an early exit (a panic, or the task dropped with its
        // runtime) is finished by the guard, so `close()` and every wait for the end still return.
        let _finish = FinishOnDrop(Arc::clone(&self));
        let mut stop = self.stop.subscribe();
        let mut attempts: u32 = 0;
        let mut conn = match self.establish(true, &mut stop).await {
            Ok(conn) => conn,
            Err(end) => {
                self.finish(None);
                let error = match end {
                    End::Closed => Error::tradesmart("stream closed while connecting"),
                    End::Failed(error) => error,
                };
                let _ = result.send(Err(error));
                return;
            }
        };
        let _ = result.send(Ok(()));
        loop {
            let silent = match self.serve(&mut conn, &mut stop).await {
                super::heartbeat::Served::Stop => None,
                super::heartbeat::Served::Lost { silent } => Some(silent),
            };
            let lost = match silent {
                Some(silent) => self.lose(&conn, &mut attempts, silent),
                None => false,
            };
            if !lost {
                self.shutdown(conn, true).await;
                self.finish(None);
                return;
            }
            self.shutdown(conn, false).await;
            match self.reconnect(&mut attempts, &mut stop).await {
                Ok(next) => conn = next,
                Err(End::Closed) => {
                    self.finish(None);
                    return;
                }
                Err(End::Failed(error)) => {
                    ts_error!(
                        T_STREAM,
                        SafeText::owned(format!("Stream stopped: {error}"))
                    );
                    self.finish(Some(error));
                    return;
                }
            }
        }
    }

    /// Reports `CLOSED` and the end, once.
    fn finish(&self, error: Option<Error>) {
        let mut shared = lock(&self.shared);
        if shared.ended {
            return;
        }
        shared.ended = true;
        shared.closing = true;
        shared.current = None;
        // The chains' holdings and feeds end with the stream (nothing more is sent); the sink closes the chains.
        for key in shared.holders.drop_chains() {
            shared.registry.touchline.remove(&key);
        }
        let feeds = std::mem::take(&mut shared.feeds);
        self.transition(&mut shared, StreamState::Closed);
        self.sink.event(StreamEvent::Ended(error));
        drop(shared);
        drop(feeds); // outside the lock
        self.ended.send_replace(true);
    }

    /// Moves to `next` and reports it once, when §9.6 allows it. The lock is held (`_shared`), so the report stays
    /// in order with the messages.
    fn transition(&self, _shared: &mut Shared, next: StreamState) {
        if self.state.transition(next) {
            ts_debug!(
                T_STREAM,
                SafeText::owned(format!("stream state -> {}", next.as_str()))
            );
            self.sink.event(StreamEvent::State(next));
        }
    }

    /// The `Error::Authentication` of an expired `AccessToken` under `check_token_expiry` (contract §9.1, §9.5); a
    /// plain token is never checked.
    pub(super) fn check_expiry(&self) -> Result<(), Error> {
        let StreamToken::Access(token) = &self.creds.token else {
            return Ok(());
        };
        crate::auth::check_expiry(
            token,
            self.settings.check_token_expiry,
            (self.now)(),
            "",
            self.settings.environment,
        )
    }

    fn token(&self) -> &str {
        match &self.creds.token {
            StreamToken::Plain(secret) => secret.expose(),
            StreamToken::Access(token) => token.value().expose(),
        }
    }

    // ---- connection (contract §9.1) ----

    /// Opens a socket within `ws_auth_timeout`, authenticates within `ws_auth_timeout` and replays the
    /// subscriptions, then goes `CONNECTED` (`initial`: through `CONNECTING` and `AUTHENTICATING`; a reconnect stays
    /// `RECONNECTING` until then). Messages arriving before the `ak` are delivered. On failure the socket is closed
    /// (gracefully after a rejection or a timeout) before the error is returned.
    pub(super) async fn establish(
        self: &Arc<Self>,
        initial: bool,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<Conn, End> {
        if initial {
            let mut shared = lock(&self.shared);
            if shared.closing {
                return Err(End::Closed);
            }
            self.transition(&mut shared, StreamState::Connecting);
        }
        let dial = self
            .dial
            .dial(&self.settings.ws_url, self.settings.headers.clone());
        let ws = match or_stop(stop, tokio::time::timeout(self.settings.auth_timeout, dial)).await {
            None => return Err(End::Closed),
            Some(Err(_)) => {
                return Err(End::Failed(Error::network(
                    "WebSocket connection failed: timeout",
                )));
            }
            Some(Ok(Err(error))) => return Err(End::Failed(error)),
            Some(Ok(Ok(ws))) => ws,
        };
        let mut conn = self.spawn_conn(ws, initial)?;
        if let Err(failure) = self.authenticate(&mut conn, stop).await {
            let graceful = !matches!(failure, AuthFailure::Lost);
            self.shutdown(conn, graceful).await;
            return Err(match failure {
                AuthFailure::Closed => End::Closed,
                AuthFailure::Lost => {
                    End::Failed(Error::network("WebSocket closed during authentication"))
                }
                AuthFailure::Error(error) => End::Failed(error),
            });
        }
        if let Err(end) = self.activate(&mut conn, initial) {
            self.shutdown(conn, false).await;
            return Err(end);
        }
        Ok(conn)
    }

    /// Starts the reader and writer of a new socket and makes it the current connection (its frames are delivered
    /// from now on); `End::Closed`, with the socket dropped, when the stream is closing.
    fn spawn_conn(self: &Arc<Self>, ws: WsConn, initial: bool) -> Result<Conn, End> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sink, stream) = ws.split();
        let (outbox, queue) = mpsc::unbounded_channel();
        let (ack_tx, ack_rx) = oneshot::channel();
        let (lost_tx, lost_rx) = watch::channel(false);
        let lost_tx = Arc::new(lost_tx);
        let clock = Arc::new(Liveness::new());
        let mut shared = lock(&self.shared);
        if shared.closing {
            return Err(End::Closed);
        }
        let reader = tokio::spawn(Arc::clone(self).read_loop(
            id,
            stream,
            ack_tx,
            Arc::clone(&clock),
            LostOnDrop(Arc::clone(&lost_tx)),
        ));
        let writer = tokio::spawn(write_loop(
            sink,
            queue,
            self.settings.silence(),
            LostOnDrop(lost_tx),
        ));
        shared.current = Some(Current {
            id,
            outbox: outbox.clone(),
        });
        if initial {
            self.transition(&mut shared, StreamState::Authenticating);
        }
        Ok(Conn {
            id,
            outbox: Some(outbox),
            reader,
            writer,
            ack: Some(ack_rx),
            lost: lost_rx,
            clock,
            connected_at: Instant::now(),
        })
    }

    /// Sends the connect frame and waits up to `ws_auth_timeout` for the `ak`. An `ak` that is ready as well decides:
    /// a rejection followed by the socket closing stays a rejection, and an `ak` arriving with the timeout is not
    /// a timeout.
    async fn authenticate(
        &self,
        conn: &mut Conn,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<(), AuthFailure> {
        let frame = proto::connect_frame(&self.creds.client_id, self.token());
        let sent = conn
            .outbox
            .as_ref()
            .is_some_and(|outbox| outbox.send(Message::text(frame)).is_ok());
        if !sent {
            return Err(AuthFailure::Lost);
        }
        let Some(mut ack) = conn.ack.take() else {
            return Err(AuthFailure::Lost);
        };
        let mut expired = pin!(tokio::time::sleep(self.settings.auth_timeout));
        let mut stopped = pin!(stop.wait_for(|s| *s));
        let mut lost = pin!(conn.lost.wait_for(|l| *l));
        let wait = poll_fn(|cx| {
            if let Poll::Ready(result) = std::pin::Pin::new(&mut ack).poll(cx) {
                return Poll::Ready(AuthWait::Ack(result.ok().map(Box::new)));
            }
            if stopped.as_mut().poll(cx).is_ready() {
                return Poll::Ready(AuthWait::Stop);
            }
            if lost.as_mut().poll(cx).is_ready() {
                return Poll::Ready(AuthWait::Lost);
            }
            if expired.as_mut().poll(cx).is_ready() {
                return Poll::Ready(AuthWait::Expired);
            }
            Poll::Pending
        })
        .await;
        let ack = match wait {
            AuthWait::Ack(ack) => ack.map(|ack| *ack),
            AuthWait::Stop => return Err(AuthFailure::Closed),
            AuthWait::Lost => ack.try_recv().ok(),
            AuthWait::Expired => match ack.try_recv() {
                Ok(ack) => Some(ack),
                Err(_) => {
                    return Err(AuthFailure::Error(Error::request_timeout(&format!(
                        "No connect acknowledgement within {}s",
                        proto::seconds_text(self.settings.auth_timeout)
                    ))));
                }
            },
        };
        match ack {
            Some(ack) => {
                proto::ack_verdict(&ack, &self.settings.auth_note).map_err(AuthFailure::Error)
            }
            None => Err(AuthFailure::Lost),
        }
    }

    /// Replays the registry and goes `CONNECTED`, in one step under the lock the subscriptions also hold (contract
    /// §9.1 step 6, §9.4), so a subscription made meanwhile is sent exactly once.
    fn activate(&self, conn: &mut Conn, initial: bool) -> Result<(), End> {
        let mut shared = lock(&self.shared);
        if shared.closing {
            return Err(End::Closed);
        }
        let current = shared.current.as_ref().is_some_and(|c| c.id == conn.id);
        let lost = || {
            End::Failed(Error::network(
                "WebSocket closed while restoring subscriptions",
            ))
        };
        if !current || *conn.lost.borrow() {
            return Err(lost());
        }
        let Some(outbox) = conn.outbox.as_ref() else {
            return Err(lost());
        };
        for frame in shared.registry.replay(&self.creds.client_id) {
            if outbox.send(Message::text(frame)).is_err() {
                return Err(lost());
            }
        }
        conn.connected_at = Instant::now();
        conn.clock.mark();
        if !initial {
            self.reconnects.fetch_add(1, Ordering::AcqRel);
        }
        self.transition(&mut shared, StreamState::Connected);
        Ok(())
    }

    /// Stops delivering `conn`'s frames and closes it: gracefully (a close frame, then up to `CLOSE_TIMEOUT` for the
    /// server's answer) or at once; then its tasks are ended and awaited.
    pub(super) async fn shutdown(&self, mut conn: Conn, graceful: bool) {
        {
            let mut shared = lock(&self.shared);
            if shared.current.as_ref().is_some_and(|c| c.id == conn.id) {
                shared.current = None;
            }
        }
        let mut reader_done = false;
        if graceful {
            if let Some(outbox) = conn.outbox.take() {
                let _ = outbox.send(Message::Close(None));
            }
            reader_done = tokio::time::timeout(CLOSE_TIMEOUT, &mut conn.reader)
                .await
                .is_ok();
        }
        conn.outbox = None;
        conn.reader.abort();
        conn.writer.abort();
        if !reader_done {
            let _ = (&mut conn.reader).await;
        }
        let _ = (&mut conn.writer).await;
    }

    /// Handles the loss of the current connection: `RECONNECTING`, the budget refilled when the connection held for
    /// twice the heartbeat interval. `false` when the stream is closing instead.
    fn lose(&self, conn: &Conn, attempts: &mut u32, silent: bool) -> bool {
        let silence = self.settings.silence();
        let mut shared = lock(&self.shared);
        if shared.closing {
            return false;
        }
        if conn.connected_at.elapsed() >= silence {
            *attempts = 0; // only a connection that held refills the budget
        }
        if shared.current.as_ref().is_some_and(|c| c.id == conn.id) {
            shared.current = None;
        }
        self.transition(&mut shared, StreamState::Reconnecting);
        drop(shared);
        let text = if silent {
            format!(
                "No WebSocket message for {}s; reconnecting",
                proto::seconds_text(silence)
            )
        } else if conn.clock.closed_normally.load(Ordering::Acquire) {
            CLOSED_BY_SERVER.to_owned()
        } else {
            "WebSocket connection lost; reconnecting".to_owned()
        };
        ts_warn!(T_STREAM, SafeText::owned(text));
        true
    }

    // ---- reader ----

    /// The reader task of connection `id`: reads frames until the connection ends and hands each to
    /// [`Inner::on_frame`]. Pings are answered by tungstenite; pings, pongs and the close frame are not messages.
    async fn read_loop(
        self: Arc<Self>,
        id: u64,
        mut stream: SplitStream<WsConn>,
        ack: oneshot::Sender<ConnectAck>,
        clock: Arc<Liveness>,
        _lost: LostOnDrop,
    ) {
        let mut ack = Some(ack);
        while let Some(item) = stream.next().await {
            if item.is_ok() {
                // Any frame shows the connection is alive: ping, pong and close frames too.
                clock.mark();
            }
            let frame = match item {
                Ok(Message::Text(text)) => Bytes::from(text),
                Ok(Message::Binary(data)) => data,
                Ok(Message::Close(Some(close))) => {
                    if close.code == CloseCode::Normal {
                        clock.closed_normally.store(true, Ordering::Release);
                    }
                    continue;
                }
                Ok(_) => continue,
                Err(WsError::Capacity(_)) => {
                    ts_warn!(
                        T_STREAM,
                        SafeText::owned(format!(
                            "WebSocket message over {MAX_MESSAGE_SIZE} bytes; connection dropped"
                        ))
                    );
                    return;
                }
                Err(_) => return,
            };
            self.on_frame(id, frame, &mut ack);
        }
    }

    /// Parses one frame and reports it: the first `ak` goes to the waiting authentication (every `ak` is consumed),
    /// an `hk` is counted, and every other message updates the snapshots (`tk`, `tf`, `dk`, `df`) and goes to the
    /// sink. Frames of a connection that is no longer the current one are dropped.
    fn on_frame(&self, id: u64, frame: Bytes, ack: &mut Option<oneshot::Sender<ConnectAck>>) {
        let decoded = {
            let mut pc = lock(&self.pc);
            let decoded = decode_frame(frame.clone(), &mut pc);
            pc.log_reports();
            decoded
        };
        let message = match decoded {
            Ok(message) => message,
            Err(failure) => {
                ts_warn!(
                    T_STREAM,
                    SafeText::owned(format!(
                        "Unparseable '{}' stream message delivered as UnknownMessage: {}",
                        failure.message.message_type(),
                        failure.error
                    ))
                );
                failure.message
            }
        };
        if let StreamMessage::ConnectAck(connect_ack) = message {
            if let Some(waiting) = ack.take() {
                let _ = waiting.send(connect_ack);
            }
            return;
        }
        let shared = lock(&self.shared);
        if shared.ended || !shared.current.as_ref().is_some_and(|c| c.id == id) {
            return;
        }
        let (exchange, token, touchline) = match &message {
            StreamMessage::HeartbeatAck(_) => {
                self.heartbeats.fetch_add(1, Ordering::AcqRel);
                return;
            }
            StreamMessage::TouchlineAck(m) => (m.exchange.as_deref(), m.token.as_deref(), true),
            StreamMessage::TouchlineFeed(m) => (m.exchange.as_deref(), m.token.as_deref(), true),
            StreamMessage::DepthAck(m) => (m.exchange.as_deref(), m.token.as_deref(), false),
            StreamMessage::DepthFeed(m) => (m.exchange.as_deref(), m.token.as_deref(), false),
            _ => (None, None, false),
        };
        // A touchline message of a key a chain holds (contract §9.4): its receive instant is kept with its values, it
        // feeds the chains holding it, and it reaches the client's handlers only when the client holds it too.
        let chain_key = match (exchange, token) {
            (Some(e), Some(tk)) if touchline && shared.holders.has_chains() => {
                Some(format!("{e}|{tk}")).filter(|key| shared.holders.chain_holds(key))
            }
            _ => None,
        };
        let at = chain_key.as_ref().map(|_| (self.now)());
        if exchange.is_some() {
            self.snapshots.update_at(exchange, token, &frame, at);
        }
        let delivered = chain_key
            .as_deref()
            .is_none_or(|key| shared.holders.delivers(key));
        // The chains record the message before it can reach the dispatcher: a row read after its handler sees the
        // receive instant, and a key acquired but not committed yet is marked waiting before the dispatcher looks.
        if let Some(key) = chain_key {
            for (holder, feed) in &shared.feeds {
                if shared.holders.holds(*holder, &key) {
                    feed.touchline(&key, delivered);
                }
            }
        }
        if delivered {
            self.sink.push(message);
        }
        drop(shared);
    }

    // ---- subscriptions (contract §9.4) ----

    /// Runs the test hook set by [`StreamEngine::set_validated_hook`], outside the hook's own lock.
    #[cfg(test)]
    fn run_validated_hook(&self) {
        let hook = lock(&self.validated_hook).clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// The work of [`StreamEngine::subscribe`] and [`StreamEngine::unsubscribe`]. The engine lock is also taken by
    /// the reader for every frame, so everything that grows with the caller's list runs before it is taken: the keys
    /// are checked and de-duplicated in linear time and the request is built. Under the lock only the closed check,
    /// the limit (walking the registry, at most 1000 keys), the registry update and the queueing remain, so a
    /// subscription and the replay stay atomic (§9.4) while the reader is never held up by a large list.
    fn change(&self, kind: SubKind, keys: &[ScripKey], add: bool) -> Result<(), Error> {
        if lock(&self.shared).closing {
            return Err(Error::tradesmart(CLOSED_MESSAGE));
        }
        let keyed = matches!(kind, SubKind::Touchline | SubKind::Depth);
        let wire = if keyed {
            let wire = normalise_keys(keys)?;
            #[cfg(test)]
            self.run_validated_hook();
            if wire.is_empty() {
                return Ok(());
            }
            wire
        } else {
            Vec::new()
        };
        let wire_set: HashSet<&str> = wire.iter().map(String::as_str).collect();
        // A list over the limit on its own is refused below whatever the registry holds: no request is built for it.
        let over = add && wire.len() > MAX_SUBSCRIPTIONS;
        let client_id = &self.creds.client_id;
        let frame = match (kind, add) {
            // `check_limit` below always refuses this list: the total is at least `wire.len()` > the limit.
            _ if over => String::new(),
            (SubKind::Touchline, true) => proto::keyed_frame("t", &wire),
            (SubKind::Touchline, false) => proto::keyed_frame("u", &wire),
            (SubKind::Depth, true) => proto::keyed_frame("d", &wire),
            (SubKind::Depth, false) => proto::keyed_frame("ud", &wire),
            (SubKind::Orders, true) => proto::orders_frame(client_id),
            (SubKind::Orders, false) => proto::unsubscribe_orders_frame(),
            (SubKind::Positions, true) => proto::positions_frame(client_id),
            (SubKind::Positions, false) => proto::unsubscribe_positions_frame(),
        };

        let mut guard = lock(&self.shared);
        if guard.closing {
            return Err(Error::tradesmart(CLOSED_MESSAGE));
        }
        let shared = &mut *guard;
        let registry = &mut shared.registry;
        let mut frame = Some(frame);
        match (kind, add) {
            (SubKind::Touchline | SubKind::Depth, true) => {
                let touchline = kind == SubKind::Touchline;
                check_limit(registry.count_with(touchline, wire.len(), &wire_set))?;
                drop(wire_set);
                let target = if touchline {
                    // The client becomes a holder of every key; `t` is sent for all of them, held or not (§9.4).
                    shared.holders.client_add(&wire);
                    &mut registry.touchline
                } else {
                    &mut registry.depth
                };
                target.extend(wire);
            }
            (SubKind::Touchline, false) => {
                // `u` only for the keys no chain holds; those stay registered for the chains (§9.4).
                let gone = shared.holders.client_remove(&wire);
                for key in &gone {
                    registry.touchline.remove(key);
                }
                if gone.len() != wire.len() {
                    frame = (!gone.is_empty()).then(|| proto::keyed_frame("u", &gone));
                }
            }
            (SubKind::Depth, false) => registry.depth.retain(|k| !wire_set.contains(k.as_str())),
            (SubKind::Orders, on) => registry.orders = on,
            (SubKind::Positions, on) => registry.positions = on,
        }
        if let Some(frame) = frame {
            shared.queue(self.state.get(), frame);
        }
        Ok(())
    }
}

/// Refuses a subscription that would take the subscriptions over [`MAX_SUBSCRIPTIONS`].
fn check_limit(total: usize) -> Result<(), Error> {
    if total > MAX_SUBSCRIPTIONS {
        return Err(Error::subscription_limit(&format!(
            "Subscription limit exceeded: {total} > {MAX_SUBSCRIPTIONS} per connection"
        )));
    }
    Ok(())
}

/// The benchmark seam (`--cfg tradesmart_bench` only): the reader's per-frame work without a connection.
#[cfg(tradesmart_bench)]
impl StreamEngine {
    /// Makes connection `id` the current one, as a (re)connect does, without opening anything; the receiver is that
    /// connection's writer queue (kept by the caller, never read).
    pub(crate) fn bench_attach(&self, id: u64) -> mpsc::UnboundedReceiver<Message> {
        let (outbox, writer) = mpsc::unbounded_channel();
        lock(&self.inner.shared).current = Some(Current { id, outbox });
        writer
    }

    /// One frame of connection `id` through the reader's path ([`Inner::on_frame`]).
    pub(crate) fn bench_frame(&self, id: u64, frame: Bytes) {
        self.inner.on_frame(id, frame, &mut None);
    }
}

/// The writer task of a connection: writes the queued frames in order, each bounded by `limit`; a write that fails
/// or does not finish ends it (the connection is lost). It ends after writing a close frame, or when the queue
/// closes.
async fn write_loop(
    mut sink: SplitSink<WsConn, Message>,
    mut queue: mpsc::UnboundedReceiver<Message>,
    limit: Duration,
    _lost: LostOnDrop,
) {
    while let Some(message) = queue.recv().await {
        let closing = matches!(message, Message::Close(_));
        match tokio::time::timeout(limit, sink.send(message)).await {
            Ok(Ok(())) if !closing => {}
            _ => return,
        }
    }
}

/// How the wait for the `ak` ended.
enum AuthWait {
    Ack(Option<Box<ConnectAck>>),
    Stop,
    Lost,
    Expired,
}

/// Why an authentication failed.
enum AuthFailure {
    /// The stream started closing.
    Closed,
    /// The connection ended before an `ak` arrived.
    Lost,
    /// A rejection or the timeout.
    Error(Error),
}
