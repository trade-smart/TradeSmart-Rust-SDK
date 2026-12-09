//! The connection pool: an own HTTP/1.1 pool over `hyper::client::conn::http1`, built so that a
//! state-changing request reaches the server **at most once**.
//!
//! "Sent" is the contract's boundary: the request handed to hyper. [`Pool::send`] hands it over with
//! `SendRequest::try_send_request`, which queues the request on the connection's task at once; once queued, hyper's
//! task may write it, and dropping the caller's future does not stop that write, so everything after the hand-off is
//! treated as possibly sent ([`Phase::AfterHandOff`]). The one exception is a request hyper hands back
//! (`TrySendError` with the message): it never left hyper's queue, so nothing was sent ([`Phase::NotHandedOff`]).
//! No code path in this module sends a request a second time: a failed request is returned to the caller, never
//! re-sent on another connection; redirects are never followed; a connection whose request failed, or whose `send`
//! future was dropped, is never returned to the pool (its task is aborted).
//!
//! Proof, measured on 2026-12-07 over loopback (`resend_tests.rs`: a scripted HTTP/1.1 server on a raw
//! `127.0.0.1:0` listener; POST 1 answered on a kept-alive connection, then POST 2 on that pooled connection; the
//! server fails POST 2 only on a reused connection and answers it on a new one, so a re-send would be counted), on
//! Rust 1.100.1 and on the MSRV 1.85.0, each scenario on a `current_thread` and a multi-thread runtime, 20 runs each
//! (80 runs per scenario, all passing; the same outcome every time except where a split is given). Counts are how
//! often the server read POST 2:
//!
//! | scenario | POST 2 received | result |
//! |---|---|---|
//! | reset after POST 2's whole body (`resend_reset_after_body`) | 1, on the pooled connection | `AfterHandOff` (hyper `Io`, connection reset) |
//! | closed right after POST 2's request line (`resend_idle_close_race`) | 1, on the pooled connection | `AfterHandOff` (hyper `IncompleteMessage`) |
//! | idle connection reset before POST 2 (`resend_nothing_written`) | 1, on a new connection (the pool saw `is_closed()`) | 200 |
//! | the same, hyper kept blind to the reset (`resend_nothing_written_forced_race`) | 0 | `AfterHandOff` (hyper `BodyWrite`, broken pipe) |
//! | idle close after 1 s, POST 2 three seconds later (`resend_idle_expiry`) | 1, on a new connection | 200 |
//! | 307 answer to POST 1 (`redirect_not_followed`, write and read) | POST 1 once per send, the target 0 times | status 307 |
//! | `send` future dropped after the hand-off (`dropped_response_discards_connection`) | `current_thread`: 1 (40 of 40); multi-thread: 0 (35 of 40) or 1 (5 of 40), the task being aborted before or after hyper wrote it; the next request always on a new connection | — |
//!
//! No scenario sent POST 2 twice. The loopback scenarios never reach [`Phase::NotHandedOff`]; its two branches are
//! pinned by deterministic tests below: a request refused at once (`a_request_refused_at_once_...`) and a queued
//! request handed back by a connection that closed before writing it (`a_queued_request_handed_back_...`).

use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::io;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::Poll;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures_util::future::{Either, select};
use http::header::{HOST, HeaderValue};
use http::uri::Authority;
use http_body_util::{BodyExt, Full};
use hyper::body::Body;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, TryAcquireError};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::connect::Connect;
use crate::log::{SafeText, ts_debug};

/// The pool settings of one client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PoolSettings {
    /// The most connections open (or opening) at once (`max_connections`).
    pub(crate) max_connections: usize,
    /// The most idle connections kept for reuse (`max_keepalive_connections`).
    pub(crate) max_idle: usize,
    /// How long an idle connection is kept (`keepalive_expiry`).
    pub(crate) idle_timeout: Duration,
    /// Bounds DNS, TCP connect, the TLS handshake and the HTTP/1.1 handshake (`connect_timeout`). For a
    /// state-changing send it bounds everything before the hand-off in total (contract §3.3): the wait for a slot or
    /// a returned connection, for an idle connection to become ready, and the connect.
    pub(crate) connect_timeout: Duration,
    /// The limits of the wait for a read's slot and of the response after the hand-off.
    pub(crate) limits: ResponseLimits,
}

/// How long the pool waits after the hand-off, and how much of a response it reads (contract §3.3; Python 2.3.0's
/// response limits).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResponseLimits {
    /// The read timeout: the longest wait for a read's connection slot (contract §3.3: the pool-wait timeout of a
    /// read), and the longest single wait after the hand-off (for the response head, which covers writing the
    /// request, and for each part of the body).
    pub(crate) read_timeout: Duration,
    /// The whole response, head and body, must have arrived this long after the hand-off.
    pub(crate) deadline: Duration,
    /// The longest response body read, in bytes; a longer one is abandoned unread.
    pub(crate) max_body: usize,
}

/// How one request is sent.
pub(crate) struct SendOptions {
    /// A state-changing call (an order or other write): its wait for a connection slot is bounded by the connect
    /// timeout; a read's by the read timeout ([`ResponseLimits::read_timeout`]).
    pub(crate) state_changing: bool,
    /// Runs once the request has been handed to hyper (queued on a connection), before the response is awaited:
    /// from then on, dropping the `send` future leaves the outcome unknown. When `send` itself returns, its result
    /// decides: hyper may still hand a queued request back unsent, which is [`Phase::NotHandedOff`] even though this
    /// hook ran.
    pub(crate) on_handed_off: Option<Box<dyn FnOnce() + Send>>,
}

/// How far a failed request got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    /// Waiting for a connection slot (or the pool was closed): nothing sent.
    PoolWait,
    /// Opening a connection (address, DNS, TCP, TLS, HTTP/1.1 handshake): nothing sent.
    Connect,
    /// hyper handed the request back unsent: nothing sent.
    NotHandedOff,
    /// After the hand-off to hyper: the request may have reached the server.
    AfterHandOff,
}

/// Why a request failed.
#[derive(Debug)]
pub(crate) enum SendErrorSource {
    /// No connection slot became free within the connect timeout (state-changing sends only).
    PoolTimeout,
    /// The pool was closed.
    Closed,
    /// The request URI has no `http` or `https` scheme, no host, or carries user information.
    InvalidUri,
    /// Opening the connection did not finish within the connect timeout.
    ConnectTimeout,
    /// No tokio runtime to run the connection task on.
    NoRuntime,
    /// An I/O error while opening the connection (DNS, TCP, TLS).
    Io(io::Error),
    /// An error reported by hyper (handshake, send, response head or body).
    Hyper(hyper::Error),
    /// After the hand-off, one wait (for the response head or a part of the body) passed the read timeout.
    ReadTimeout,
    /// After the hand-off, the response did not finish within the deadline.
    Deadline,
    /// The response body is longer than this many bytes (declared or read): abandoned unread.
    TooLarge(usize),
}

/// A failed [`Pool::send`]: how far the request got and why it failed.
#[derive(Debug)]
pub(crate) struct SendFailure {
    /// How far the request got.
    pub(crate) phase: Phase,
    /// Why it failed.
    pub(crate) error: SendErrorSource,
}

fn fail(phase: Phase, error: SendErrorSource) -> SendFailure {
    SendFailure { phase, error }
}

/// `now + d`, or about thirty years from now when that does not fit an [`Instant`]: a setting that bypassed
/// validation never panics here.
fn after(d: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(d)
        .unwrap_or_else(|| now + Duration::from_secs(30 * 365 * 24 * 3600))
}

/// The longest a connection is reused, from when it was opened, however busy it is: so a client in steady use
/// follows a change of the host's address (DNS) within this time. Checked only at checkout and checkin, so a request
/// in flight is never cut.
pub(crate) const MAX_LIFETIME: Duration = Duration::from_secs(10 * 60);

impl Conn {
    /// Whether it has reached [`MAX_LIFETIME`] at `now` (the caller's one clock read, shared with the idle check).
    fn too_old(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.created) >= MAX_LIFETIME
    }
}

/// Logs at DEBUG that connection `id` is discarded, and why (never the host).
fn discarded(id: u64, reason: &'static str) {
    ts_debug!(
        T_TRANSPORT,
        SafeText::owned(format!("connection discarded: {reason}")),
        connection = id
    );
}

/// A connection pool: the connections of one client, keyed by scheme and authority.
pub(crate) struct Pool {
    settings: PoolSettings,
    connector: Arc<dyn Connect>,
    shared: Arc<Shared>,
}

struct Shared {
    state: Mutex<State>,
    /// One permit per open or opening connection, idle ones included.
    permits: Arc<Semaphore>,
    /// Signalled when a connection is put back into the idle list.
    idle_returned: Notify,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Default)]
struct State {
    closed: bool,
    next_id: u64,
    /// Idle connections, oldest first.
    idle: Vec<Idle>,
    /// The task of every connection not yet dropped, aborted by `close()`.
    tasks: HashMap<u64, JoinHandle<()>>,
}

/// Which connections a request may use.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Key {
    tls: bool,
    authority: Authority,
}

struct Idle {
    conn: Conn,
    since: Instant,
}

/// One connection: its hyper sender, its slot and the id of its task. Dropping it ends the connection: the task is
/// aborted (so a request still queued or being written stops there) and the slot is freed. Never drop one while
/// holding the state lock.
struct Conn {
    id: u64,
    /// When it was opened: it is not reused after [`MAX_LIFETIME`].
    created: Instant,
    key: Key,
    sender: http1::SendRequest<Full<Bytes>>,
    shared: Weak<Shared>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for Conn {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.upgrade() {
            let task = shared.lock().tasks.remove(&self.id);
            if let Some(task) = task {
                task.abort();
            }
        }
    }
}

impl Pool {
    /// An empty pool; connections are opened on demand through `connector`.
    pub(crate) fn new(settings: PoolSettings, connector: Arc<dyn Connect>) -> Pool {
        Pool {
            settings,
            connector,
            shared: Arc::new(Shared {
                state: Mutex::new(State::default()),
                permits: Arc::new(Semaphore::new(
                    settings.max_connections.clamp(1, Semaphore::MAX_PERMITS),
                )),
                idle_returned: Notify::new(),
            }),
        }
    }

    /// Sends `req` (an absolute `http` or `https` URI) and reads the whole response body within the
    /// [`ResponseLimits`]: each wait after the hand-off at most the read timeout, the whole response within the
    /// deadline, the body at most `max_body` bytes (never read past it). Never re-sends, never follows a redirect.
    /// See the module documentation for the phases.
    pub(crate) async fn send(
        &self,
        req: http::Request<Full<Bytes>>,
        mut opts: SendOptions,
    ) -> Result<http::Response<Bytes>, SendFailure> {
        let (key, req) = prepare(req)?;
        let mut conn = self.checkout(&key, opts.state_changing).await?;
        // On any error the connection is dropped here (never pooled again), its task aborted: a response left
        // unread (over the cap, past a timeout) never reaches another request.
        let waits = Waits::start(&self.settings.limits);
        let id = conn.id;
        let response = hand_off(&mut conn.sender, req, opts.on_handed_off.take(), &waits)
            .await
            .inspect_err(|_| discarded(id, "its request failed"))?;
        let (parts, body) = response.into_parts();
        let body = read_body(body, self.settings.limits.max_body, &waits)
            .await
            .map_err(|e| {
                discarded(id, "its response failed");
                fail(Phase::AfterHandOff, e)
            })?;
        self.checkin(conn);
        Ok(http::Response::from_parts(parts, body))
    }

    /// Closes the pool: idle connections are dropped, every connection task is aborted, waiting and later sends fail
    /// with [`SendErrorSource::Closed`]. Idempotent.
    pub(crate) fn close(&self) {
        let (idle, tasks) = {
            let mut state = self.shared.lock();
            state.closed = true;
            (
                std::mem::take(&mut state.idle),
                std::mem::take(&mut state.tasks),
            )
        };
        self.shared.permits.close();
        self.shared.idle_returned.notify_waiters();
        drop(idle);
        for task in tasks.into_values() {
            task.abort();
        }
    }

    /// A ready connection for `key`: a usable idle one, else a new one once a slot is free.
    async fn checkout(&self, key: &Key, state_changing: bool) -> Result<Conn, SendFailure> {
        let deadline = state_changing.then(|| after(self.settings.connect_timeout));
        // The pool-wait timeout (contract §3.3): the connect timeout for a state-changing send (which also bounds
        // everything else before the hand-off), the read timeout for a read (its connect has its own bound).
        let wait_until = deadline.unwrap_or_else(|| after(self.settings.limits.read_timeout));
        loop {
            // Registered before looking, so a connection returned in between is not missed.
            let mut returned = pin!(self.shared.idle_returned.notified());
            returned.as_mut().enable();
            if self.shared.lock().closed {
                return Err(fail(Phase::PoolWait, SendErrorSource::Closed));
            }
            while let Some(idle) = self.take_idle(key) {
                if let Some(conn) = self.usable(idle, deadline).await {
                    return Ok(conn);
                }
            }
            if Instant::now() >= wait_until {
                return Err(fail(Phase::PoolWait, SendErrorSource::PoolTimeout));
            }
            match self.shared.permits.clone().try_acquire_owned() {
                Ok(permit) => return self.connect(key, permit, deadline).await,
                Err(TryAcquireError::Closed) => {
                    return Err(fail(Phase::PoolWait, SendErrorSource::Closed));
                }
                Err(TryAcquireError::NoPermits) => {}
            }
            // An idle connection to another host holds a slot: free it and look again.
            if self.evict_oldest_idle() {
                continue;
            }
            let acquire = pin!(self.shared.permits.clone().acquire_owned());
            let wait = select(acquire, returned);
            let woken = tokio::time::timeout_at(wait_until, wait)
                .await
                .map_err(|_| fail(Phase::PoolWait, SendErrorSource::PoolTimeout))?;
            match woken {
                Either::Left((Ok(permit), _)) => return self.connect(key, permit, deadline).await,
                Either::Left((Err(_), _)) => {
                    return Err(fail(Phase::PoolWait, SendErrorSource::Closed));
                }
                Either::Right(((), _)) => {}
            }
        }
    }

    /// Takes the most recently used idle connection for `key`.
    fn take_idle(&self, key: &Key) -> Option<Idle> {
        let mut state = self.shared.lock();
        let at = state.idle.iter().rposition(|i| i.conn.key == *key)?;
        Some(state.idle.remove(at))
    }

    /// Drops the oldest idle connection, if any; true when one was dropped.
    fn evict_oldest_idle(&self) -> bool {
        let evicted = {
            let mut state = self.shared.lock();
            if state.idle.is_empty() {
                None
            } else {
                Some(state.idle.remove(0))
            }
        };
        evicted.is_some()
    }

    /// The idle connection if it may carry the next request: not closed, idle for less than the idle timeout, opened
    /// less than [`MAX_LIFETIME`] ago, and ready
    /// (hyper has taken up the next request). A connection whose previous response just ended may not be ready yet;
    /// it is waited for until `deadline` (a state-changing send's checkout deadline) or, for a read, up to the
    /// connect timeout. Nothing is handed over here, so dropping one sends nothing.
    async fn usable(&self, idle: Idle, deadline: Option<Instant>) -> Option<Conn> {
        let Idle { mut conn, since } = idle;
        // One clock read for both ages: the idle time and the lifetime.
        let now = Instant::now();
        let stale = if now.saturating_duration_since(since) >= self.settings.idle_timeout {
            Some("idle timeout")
        } else if conn.sender.is_closed() {
            Some("closed")
        } else if conn.too_old(now) {
            Some("lifetime reached")
        } else {
            None
        };
        if let Some(reason) = stale {
            discarded(conn.id, reason);
            return None;
        }
        if conn.sender.is_ready() {
            return Some(conn);
        }
        let limit = deadline.unwrap_or_else(|| after(self.settings.connect_timeout));
        match tokio::time::timeout_at(limit, conn.sender.ready()).await {
            Ok(Ok(())) if !conn.sender.is_closed() => Some(conn),
            _ => {
                discarded(conn.id, "not ready");
                None
            }
        }
    }

    /// Opens a new connection in the slot `permit`, bounded by the connect timeout and, for a state-changing send,
    /// by its checkout `deadline` too (whichever comes first).
    async fn connect(
        &self,
        key: &Key,
        permit: OwnedSemaphorePermit,
        deadline: Option<Instant>,
    ) -> Result<Conn, SendFailure> {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return Err(fail(Phase::Connect, SendErrorSource::NoRuntime));
        };
        let own = after(self.settings.connect_timeout);
        let limit = deadline.map_or(own, |d| d.min(own));
        tokio::time::timeout_at(limit, self.open(key, permit, &runtime))
            .await
            .unwrap_or(Err(fail(Phase::Connect, SendErrorSource::ConnectTimeout)))
    }

    async fn open(
        &self,
        key: &Key,
        permit: OwnedSemaphorePermit,
        runtime: &tokio::runtime::Handle,
    ) -> Result<Conn, SendFailure> {
        let io = self
            .connector
            .connect(&key.authority, key.tls)
            .await
            .map_err(|e| fail(Phase::Connect, SendErrorSource::Io(e)))?;
        let (sender, connection) = http1::handshake(TokioIo::new(io))
            .await
            .map_err(|e| fail(Phase::Connect, SendErrorSource::Hyper(e)))?;
        let task = runtime.spawn(async move {
            // The connection's outcome reaches the caller through the response future.
            let _ = connection.await;
        });
        let id = {
            let mut state = self.shared.lock();
            if state.closed {
                drop(state);
                task.abort();
                return Err(fail(Phase::Connect, SendErrorSource::Closed));
            }
            let id = state.next_id;
            state.next_id = state.next_id.wrapping_add(1);
            state.tasks.insert(id, task);
            id
        };
        let mut conn = Conn {
            id,
            created: Instant::now(),
            key: key.clone(),
            sender,
            shared: Arc::downgrade(&self.shared),
            _permit: permit,
        };
        conn.sender
            .ready()
            .await
            .map_err(|e| fail(Phase::Connect, SendErrorSource::Hyper(e)))?;
        ts_debug!(
            T_TRANSPORT,
            SafeText::new("connection opened"),
            connection = id,
            tls = key.tls
        );
        Ok(conn)
    }

    /// Puts a connection whose request completed (response body read to the end) back into the idle list, unless it
    /// is closed, has reached [`MAX_LIFETIME`], the pool keeps no idle connections or is closed. Expired and surplus
    /// idle connections are dropped. Each connection dropped here is logged at DEBUG with the reason.
    fn checkin(&self, conn: Conn) {
        // One clock read: the lifetime check, the idle list's expiry and the returned connection's idle start.
        let now = Instant::now();
        let refused = if conn.sender.is_closed() {
            Some("closed")
        } else if conn.too_old(now) {
            Some("lifetime reached")
        } else if self.settings.max_idle == 0 {
            Some("no idle connection is kept")
        } else {
            None
        };
        if let Some(reason) = refused {
            discarded(conn.id, reason);
            return;
        }
        let dropped = {
            let mut state = self.shared.lock();
            if state.closed {
                vec![(conn, "client closed")]
            } else {
                let mut dropped = Vec::new();
                for idle in std::mem::take(&mut state.idle) {
                    if now.saturating_duration_since(idle.since) >= self.settings.idle_timeout {
                        dropped.push((idle.conn, "idle timeout"));
                    } else if idle.conn.sender.is_closed() {
                        dropped.push((idle.conn, "closed"));
                    } else {
                        state.idle.push(idle);
                    }
                }
                state.idle.push(Idle { conn, since: now });
                while state.idle.len() > self.settings.max_idle {
                    dropped.push((state.idle.remove(0).conn, "over max_keepalive_connections"));
                }
                dropped
            }
        };
        // Dropped outside the state lock (a connection's drop takes it).
        for (conn, reason) in dropped {
            discarded(conn.id, reason);
            drop(conn);
        }
        self.shared.idle_returned.notify_waiters();
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.close();
    }
}

/// Hands `req` to hyper on `sender` and awaits the response head. `try_send_request` queues the request on the
/// connection's task when called; one poll tells whether hyper refused it at once (handed back: nothing sent, the
/// hook does not run). Otherwise `on_handed_off` runs, and every later error is [`Phase::AfterHandOff`] unless hyper
/// hands the request back with it (it never started writing it: [`Phase::NotHandedOff`]).
async fn hand_off(
    sender: &mut http1::SendRequest<Full<Bytes>>,
    req: http::Request<Full<Bytes>>,
    on_handed_off: Option<Box<dyn FnOnce() + Send>>,
    waits: &Waits,
) -> Result<http::Response<hyper::body::Incoming>, SendFailure> {
    let mut response = pin!(sender.try_send_request(req));
    let first = poll_fn(|cx| Poll::Ready(response.as_mut().poll(cx))).await;
    let first = match first {
        Poll::Ready(Err(refused)) if refused.message().is_some() => {
            return Err(fail(
                Phase::NotHandedOff,
                SendErrorSource::Hyper(refused.into_error()),
            ));
        }
        other => other,
    };
    if let Some(hook) = on_handed_off {
        hook();
    }
    let result = match first {
        Poll::Ready(result) => result,
        // The wait for the head covers writing the request (hyper's connection task writes it meanwhile).
        Poll::Pending => {
            let (until, overall) = waits.next();
            match tokio::time::timeout_at(until, response).await {
                Ok(result) => result,
                Err(_) => return Err(fail(Phase::AfterHandOff, waits.elapsed(overall))),
            }
        }
    };
    result.map_err(|mut failed| {
        // hyper hands the request back only if it never started writing it.
        let phase = if failed.take_message().is_some() {
            Phase::NotHandedOff
        } else {
            Phase::AfterHandOff
        };
        fail(phase, SendErrorSource::Hyper(failed.into_error()))
    })
}

/// The waits after the hand-off: each at most the read timeout, all of them ending by the deadline.
struct Waits {
    read_timeout: Duration,
    deadline: Instant,
}

impl Waits {
    /// Starts the deadline now (at the hand-off).
    fn start(limits: &ResponseLimits) -> Self {
        Self {
            read_timeout: limits.read_timeout,
            deadline: after(limits.deadline),
        }
    }

    /// When the next wait ends, and whether that is the deadline (rather than the read timeout).
    fn next(&self) -> (Instant, bool) {
        let idle = after(self.read_timeout);
        if self.deadline <= idle {
            (self.deadline, true)
        } else {
            (idle, false)
        }
    }

    /// The failure of a wait that ended (`overall`: at the deadline).
    fn elapsed(&self, overall: bool) -> SendErrorSource {
        if overall {
            SendErrorSource::Deadline
        } else {
            SendErrorSource::ReadTimeout
        }
    }
}

/// Reads `body` to its end within `waits`, at most `max` bytes. A body that declares more (`Content-Length`) fails
/// before any of it is read; one that grows past `max` fails at that part, the rest unread. The parts are joined
/// once: a single part is returned as is, several are copied into one buffer sized from the declared length.
async fn read_body(
    mut body: hyper::body::Incoming,
    max: usize,
    waits: &Waits,
) -> Result<Bytes, SendErrorSource> {
    let declared = usize::try_from(body.size_hint().lower()).unwrap_or(usize::MAX);
    if declared > max {
        return Err(SendErrorSource::TooLarge(max));
    }
    let mut first: Option<Bytes> = None;
    let mut joined: Option<BytesMut> = None;
    let mut total = 0usize;
    loop {
        let (until, overall) = waits.next();
        let frame = match tokio::time::timeout_at(until, body.frame()).await {
            Err(_) => return Err(waits.elapsed(overall)),
            Ok(None) => break,
            Ok(Some(Err(e))) => return Err(SendErrorSource::Hyper(e)),
            Ok(Some(Ok(frame))) => frame,
        };
        let Ok(data) = frame.into_data() else {
            continue; // trailers carry nothing the SDK reads
        };
        if data.is_empty() {
            continue;
        }
        total = total.saturating_add(data.len());
        if total > max {
            return Err(SendErrorSource::TooLarge(max));
        }
        if let Some(buf) = joined.as_mut() {
            buf.extend_from_slice(&data);
        } else if let Some(head) = first.take() {
            let capacity = declared.max(total).min(max);
            let mut buf = BytesMut::with_capacity(capacity);
            buf.extend_from_slice(&head);
            buf.extend_from_slice(&data);
            joined = Some(buf);
        } else {
            first = Some(data);
        }
    }
    Ok(joined.map(BytesMut::freeze).or(first).unwrap_or_default())
}

/// Splits `req` into its pool key and the request as hyper writes it: origin-form target, a `Host` header.
fn prepare(
    req: http::Request<Full<Bytes>>,
) -> Result<(Key, http::Request<Full<Bytes>>), SendFailure> {
    let invalid = || fail(Phase::Connect, SendErrorSource::InvalidUri);
    let (mut parts, body) = req.into_parts();
    let tls = match parts.uri.scheme_str() {
        Some("https") => true,
        Some("http") => false,
        _ => return Err(invalid()),
    };
    let authority = parts.uri.authority().cloned().ok_or_else(invalid)?;
    if authority.as_str().contains('@') || authority.host().is_empty() {
        return Err(invalid());
    }
    let target = parts.uri.path_and_query().map_or("/", |p| p.as_str());
    parts.uri = http::Uri::try_from(target).map_err(|_| invalid())?;
    if !parts.headers.contains_key(HOST) {
        let host = HeaderValue::from_str(authority.as_str()).map_err(|_| invalid())?;
        parts.headers.insert(HOST, host);
    }
    parts.version = http::Version::HTTP_11;
    Ok((
        Key { tls, authority },
        http::Request::from_parts(parts, body),
    ))
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )]

    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use bytes::Bytes;
    use http_body_util::Full;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
    use tokio::sync::mpsc::UnboundedReceiver;
    use tokio::task::{JoinHandle, JoinSet};

    use http::uri::Authority;
    use hyper::client::conn::http1;
    use hyper_util::rt::TokioIo;
    use tokio::time::Instant;

    use super::{
        Conn, Idle, Key, Phase, Pool, PoolSettings, ResponseLimits, SendErrorSource, SendFailure,
        SendOptions,
    };
    use crate::net::connect::DuplexConnect;
    use crate::testsupport::assert_no_task_leak;

    fn settings() -> PoolSettings {
        PoolSettings {
            max_connections: 4,
            max_idle: 4,
            idle_timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(5),
            limits: ResponseLimits {
                read_timeout: Duration::from_secs(30),
                deadline: Duration::from_secs(180),
                max_body: 1024,
            },
        }
    }

    /// The request heads the in-memory server read, in order.
    type Heads = Arc<Mutex<Vec<String>>>;

    /// Serves every in-memory connection: each request is answered with 200 `ok` after `delay`, or never when
    /// `delay` is `None`. Runs until aborted.
    fn spawn_server(
        mut servers: UnboundedReceiver<DuplexStream>,
        delay: Option<Duration>,
    ) -> (JoinHandle<()>, Heads) {
        let heads: Heads = Arc::default();
        let task = tokio::spawn({
            let heads = heads.clone();
            async move {
                let mut conns = JoinSet::new();
                while let Some(stream) = servers.recv().await {
                    conns.spawn(answer(stream, delay, heads.clone()));
                }
                std::future::pending::<()>().await;
            }
        });
        (task, heads)
    }

    async fn answer(mut stream: DuplexStream, delay: Option<Duration>, heads: Heads) {
        let mut buf = Vec::new();
        loop {
            let head_end = loop {
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
                let mut chunk = [0u8; 1024];
                let n = stream.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                buf.extend_from_slice(&chunk[..n]);
            };
            let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
            let length: usize = head
                .to_ascii_lowercase()
                .lines()
                .find_map(|l| {
                    l.strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap())
                })
                .unwrap_or(0);
            heads.lock().unwrap().push(head);
            while buf.len() < head_end + length {
                let mut chunk = [0u8; 1024];
                let n = stream.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            buf.drain(..head_end + length);
            match delay {
                Some(d) => tokio::time::sleep(d).await,
                None => std::future::pending().await,
            }
            if stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .is_err()
            {
                return;
            }
        }
    }

    fn request(uri: &str) -> http::Request<Full<Bytes>> {
        http::Request::post(uri)
            .body(Full::new(Bytes::from_static(b"jData={}")))
            .unwrap()
    }

    fn read() -> SendOptions {
        SendOptions {
            state_changing: false,
            on_handed_off: None,
        }
    }

    /// State-changing options whose hand-off hook sets the returned flag.
    fn write() -> (SendOptions, Arc<AtomicBool>) {
        let flag = Arc::new(AtomicBool::new(false));
        let hook = flag.clone();
        let opts = SendOptions {
            state_changing: true,
            on_handed_off: Some(Box::new(move || hook.store(true, Ordering::SeqCst))),
        };
        (opts, flag)
    }

    fn pool_with(
        settings: PoolSettings,
        delay: Option<Duration>,
    ) -> (Arc<Pool>, Arc<DuplexConnect>, JoinHandle<()>, Heads) {
        let (connector, servers) = DuplexConnect::new();
        let connector = Arc::new(connector);
        let (server, heads) = spawn_server(servers, delay);
        (
            Arc::new(Pool::new(settings, connector.clone())),
            connector,
            server,
            heads,
        )
    }

    const URL: &str = "http://127.0.0.1:1/x";

    #[tokio::test(start_paused = true)]
    async fn an_idle_connection_is_reused() {
        let (pool, connector, server, _) = pool_with(settings(), Some(Duration::ZERO));
        for _ in 0..3 {
            let response = pool.send(request(URL), read()).await.unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(response.body().as_ref(), b"ok");
        }
        assert_eq!(connector.connects(), 1);
        pool.close();
        server.abort();
    }

    /// A configuration that bypassed validation (every duration `Duration::MAX`) never panics on an `Instant`
    /// overflow: reads, writes and the reuse of an idle connection all work.
    #[tokio::test(start_paused = true)]
    async fn huge_durations_never_overflow_an_instant() {
        let s = PoolSettings {
            idle_timeout: Duration::MAX,
            connect_timeout: Duration::MAX,
            limits: ResponseLimits {
                read_timeout: Duration::MAX,
                deadline: Duration::MAX,
                ..settings().limits
            },
            ..settings()
        };
        let (pool, connector, server, _) = pool_with(s, Some(Duration::ZERO));
        for _ in 0..2 {
            let response = pool.send(request(URL), read()).await.unwrap();
            assert_eq!(response.status(), 200);
            let (opts, _) = write();
            let response = pool.send(request(URL), opts).await.unwrap();
            assert_eq!(response.body().as_ref(), b"ok");
        }
        assert_eq!(connector.connects(), 1);
        pool.close();
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn max_idle_zero_keeps_no_connection() {
        let s = PoolSettings {
            max_idle: 0,
            ..settings()
        };
        let (pool, connector, server, _) = pool_with(s, Some(Duration::ZERO));
        for _ in 0..2 {
            pool.send(request(URL), read()).await.unwrap();
        }
        assert_eq!(connector.connects(), 2);
        pool.close();
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_connection_older_than_the_idle_timeout_is_not_reused() {
        let s = PoolSettings {
            idle_timeout: Duration::from_secs(1),
            ..settings()
        };
        let (pool, connector, server, _) = pool_with(s, Some(Duration::ZERO));
        pool.send(request(URL), read()).await.unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        pool.send(request(URL), read()).await.unwrap();
        assert_eq!(connector.connects(), 2);
        pool.close();
        server.abort();
    }

    /// A connection in steady use is never idle long enough to expire, but is replaced once it is 10 minutes old (so a
    /// moved DNS record is followed); a request in flight is never cut.
    #[tokio::test(start_paused = true)]
    async fn a_busy_connection_is_replaced_once_it_reaches_its_lifetime() {
        let (pool, connector, server, _) = pool_with(settings(), Some(Duration::ZERO));
        let opened = Instant::now();
        pool.send(request(URL), read()).await.unwrap();
        // Every 20 s (under the 30 s idle timeout) until just before the lifetime: always the same connection.
        while opened.elapsed() + Duration::from_secs(20) < Duration::from_secs(600) {
            tokio::time::sleep(Duration::from_secs(20)).await;
            pool.send(request(URL), read()).await.unwrap();
        }
        assert_eq!(connector.connects(), 1);
        tokio::time::sleep_until(opened + Duration::from_secs(600)).await;
        let (logs, _guard) = crate::testsupport::capture_logs();
        pool.send(request(URL), read()).await.unwrap();
        assert_eq!(connector.connects(), 2);
        pool.send(request(URL), read()).await.unwrap();
        assert_eq!(connector.connects(), 2);
        // Both connection events, at DEBUG on the transport target, without the host.
        let text = logs.text();
        assert_eq!(
            crate::testsupport::logged(&text, "DEBUG", "tradesmart.transport"),
            [
                "connection discarded: lifetime reached connection=0",
                "connection opened connection=1 tls=false"
            ],
            "{text}"
        );
        assert!(!text.contains("127.0.0.1"), "{text}");
        pool.close();
        server.abort();
    }

    /// A connection that reaches its lifetime while its request is in flight finishes that request, then is not
    /// pooled.
    #[tokio::test(start_paused = true)]
    async fn a_connection_reaching_its_lifetime_in_flight_finishes_and_is_not_pooled() {
        let (pool, connector, server, _) = pool_with(settings(), Some(Duration::from_secs(20)));
        let opened = Instant::now();
        // Thirty requests of 20 s each, back to back: the last one sent at 580 s and answered at 600 s.
        for _ in 0..30 {
            pool.send(request(URL), read()).await.unwrap();
        }
        assert_eq!(opened.elapsed(), Duration::from_secs(600));
        assert_eq!(connector.connects(), 1);
        pool.send(request(URL), read()).await.unwrap();
        assert_eq!(connector.connects(), 2);
        pool.close();
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn the_request_goes_out_in_origin_form_with_a_host_header() {
        let (pool, _, server, heads) = pool_with(settings(), Some(Duration::ZERO));
        pool.send(request("http://127.0.0.1:1/PlaceOrder?a=1"), read())
            .await
            .unwrap();
        let head = heads.lock().unwrap()[0].clone();
        assert!(
            head.starts_with("POST /PlaceOrder?a=1 HTTP/1.1\r\n"),
            "{head}"
        );
        assert!(
            head.to_ascii_lowercase()
                .contains("\r\nhost: 127.0.0.1:1\r\n"),
            "{head}"
        );
        pool.close();
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_state_changing_send_waits_for_a_slot_at_most_the_connect_timeout() {
        let s = PoolSettings {
            max_connections: 1,
            connect_timeout: Duration::from_secs(2),
            ..settings()
        };
        let (pool, connector, server, heads) = pool_with(s, None);
        let held = tokio::spawn({
            let pool = pool.clone();
            async move { pool.send(request(URL), read()).await }
        });
        while heads.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        let start = tokio::time::Instant::now();
        let (opts, handed_off) = write();
        let failure = pool.send(request(URL), opts).await.unwrap_err();
        assert_eq!(failure.phase, Phase::PoolWait);
        assert!(
            matches!(failure.error, SendErrorSource::PoolTimeout),
            "{:?}",
            failure.error
        );
        assert_eq!(start.elapsed(), Duration::from_secs(2));
        assert!(!handed_off.load(Ordering::SeqCst));
        assert_eq!(connector.connects(), 1);
        assert_eq!(
            heads.lock().unwrap().len(),
            1,
            "the waiting send reached the server"
        );
        held.abort();
        pool.close();
        server.abort();
    }

    /// Contract §3.3: a read waits for a slot at most the read timeout, then fails with the pool timeout, nothing
    /// sent. Every slot is held here directly, so nothing else can free one.
    #[tokio::test(start_paused = true)]
    async fn a_read_waits_for_a_slot_at_most_the_read_timeout() {
        let s = PoolSettings {
            max_connections: 2,
            connect_timeout: Duration::from_secs(1),
            limits: ResponseLimits {
                read_timeout: Duration::from_secs(7),
                ..settings().limits
            },
            ..settings()
        };
        let (pool, connector, server, heads) = pool_with(s, Some(Duration::ZERO));
        let _held = pool
            .shared
            .permits
            .clone()
            .try_acquire_many_owned(2)
            .unwrap();
        let start = Instant::now();
        let failure = pool.send(request(URL), read()).await.unwrap_err();
        assert_eq!(failure.phase, Phase::PoolWait);
        assert!(
            matches!(failure.error, SendErrorSource::PoolTimeout),
            "{:?}",
            failure.error
        );
        assert_eq!(start.elapsed(), Duration::from_secs(7));
        assert_eq!(connector.connects(), 0);
        assert!(heads.lock().unwrap().is_empty());
        pool.close();
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_waits_for_a_slot_beyond_the_connect_timeout() {
        let s = PoolSettings {
            max_connections: 1,
            connect_timeout: Duration::from_secs(1),
            ..settings()
        };
        let (pool, connector, server, _) = pool_with(s, Some(Duration::from_secs(10)));
        let (a, b) = tokio::join!(
            pool.send(request(URL), read()),
            pool.send(request(URL), read())
        );
        assert_eq!(a.unwrap().status(), 200);
        assert_eq!(b.unwrap().status(), 200);
        assert_eq!(
            connector.connects(),
            1,
            "the waiting send takes the connection the first one returned"
        );
        pool.close();
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_send_takes_the_connection_returned_to_the_pool() {
        let s = PoolSettings {
            max_connections: 1,
            ..settings()
        };
        let (pool, connector, server, _) = pool_with(s, Some(Duration::from_millis(100)));
        let (w1, _) = write();
        let (w2, _) = write();
        let (a, b) = tokio::join!(pool.send(request(URL), w1), pool.send(request(URL), w2));
        assert_eq!(a.unwrap().status(), 200);
        assert_eq!(b.unwrap().status(), 200);
        assert_eq!(connector.connects(), 1);
        pool.close();
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn close_refuses_new_sends_and_ends_every_connection_task() {
        let handle = tokio::runtime::Handle::current();
        let (pool, connector, server, _) = pool_with(settings(), Some(Duration::ZERO));
        let baseline = handle.metrics().num_alive_tasks();
        pool.send(request(URL), read()).await.unwrap();
        pool.close();
        pool.close();
        assert_no_task_leak(&handle, baseline).await;
        let (opts, handed_off) = write();
        let failure = pool.send(request(URL), opts).await.unwrap_err();
        assert_eq!(failure.phase, Phase::PoolWait);
        assert!(
            matches!(failure.error, SendErrorSource::Closed),
            "{:?}",
            failure.error
        );
        assert!(!handed_off.load(Ordering::SeqCst));
        assert_eq!(connector.connects(), 1);
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_the_pool_ends_every_connection_task() {
        let handle = tokio::runtime::Handle::current();
        let (pool, _, server, _) = pool_with(settings(), Some(Duration::ZERO));
        let baseline = handle.metrics().num_alive_tasks();
        pool.send(request(URL), read()).await.unwrap();
        drop(pool);
        assert_no_task_leak(&handle, baseline).await;
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_connect_error_fails_in_the_connect_phase() {
        let (connector, servers) = DuplexConnect::new();
        drop(servers);
        let pool = Pool::new(settings(), Arc::new(connector));
        let (opts, handed_off) = write();
        let failure: SendFailure = pool.send(request(URL), opts).await.unwrap_err();
        assert_eq!(failure.phase, Phase::Connect);
        assert!(
            matches!(failure.error, SendErrorSource::Io(_)),
            "{:?}",
            failure.error
        );
        assert!(!handed_off.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn a_uri_without_scheme_and_host_or_with_user_info_is_refused_before_connecting() {
        let (pool, connector, server, _) = pool_with(settings(), Some(Duration::ZERO));
        for uri in [
            "/relative",
            "ftp://127.0.0.1/x",
            "http://user:pw@127.0.0.1:1/x",
        ] {
            let (opts, handed_off) = write();
            let failure = pool.send(request(uri), opts).await.unwrap_err();
            assert_eq!(failure.phase, Phase::Connect, "{uri}");
            assert!(
                matches!(failure.error, SendErrorSource::InvalidUri),
                "{uri}: {:?}",
                failure.error
            );
            assert!(!handed_off.load(Ordering::SeqCst));
        }
        assert_eq!(connector.connects(), 0);
        pool.close();
        server.abort();
    }

    // ----- the "nothing sent" branches (Phase::NotHandedOff) -----

    /// Reads one request (head and `Content-Length` body) from `stream`; false at end of stream.
    async fn read_one_request(stream: &mut DuplexStream) -> bool {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let head_end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            let n = stream.read(&mut chunk).await.unwrap();
            if n == 0 {
                return false;
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        let length: usize = String::from_utf8_lossy(&buf[..head_end])
            .to_ascii_lowercase()
            .lines()
            .find_map(|l| {
                l.strip_prefix("content-length:")
                    .map(|v| v.trim().parse().unwrap())
            })
            .unwrap_or(0);
        while buf.len() < head_end + length {
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0, "end of stream inside a body");
            buf.extend_from_slice(&chunk[..n]);
        }
        true
    }

    type Unpolled = http1::Connection<TokioIo<super::super::connect::BoxedIo>, Full<Bytes>>;

    /// A sender that is neither ready nor closed: hyper seeds a new connection with one "want" (its first request
    /// may be queued before the connection task runs), so one dummy request is queued to use it up. The connection
    /// task is never run (the connection is returned unpolled), so it never asks for another request.
    async fn busy_sender() -> (http1::SendRequest<Full<Bytes>>, Unpolled, DuplexStream) {
        let (client, server) = tokio::io::duplex(1024);
        let io: super::super::connect::BoxedIo = Box::new(client);
        let (mut sender, connection) = http1::handshake(TokioIo::new(io)).await.unwrap();
        assert!(sender.is_ready(), "hyper seeds one want");
        drop(sender.try_send_request(request("/dummy")));
        assert!(!sender.is_ready() && !sender.is_closed());
        (sender, connection, server)
    }

    /// A request hyper has queued (the hook ran) on a pooled connection whose peer closed before hyper wrote it:
    /// hyper hands it back unsent. Deterministic on a `current_thread` runtime: the server half is shut down without
    /// yielding, so the connection task has not seen the end of stream when the pool checks `is_closed()` /
    /// `is_ready()` and queues the request; when the task next runs, it reads the end of stream on the idle
    /// connection, closes, and hands the queued request back (hyper's dispatcher drains its queue on close).
    #[tokio::test(start_paused = true)]
    async fn a_queued_request_handed_back_by_a_closing_connection_is_not_handed_off() {
        let (connector, mut servers) = DuplexConnect::new();
        let connector = Arc::new(connector);
        let pool = Pool::new(settings(), connector.clone());
        let (first, mut server) = tokio::join!(pool.send(request(URL), read()), async {
            let mut stream = servers.recv().await.unwrap();
            assert!(read_one_request(&mut stream).await);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
            stream
        });
        assert_eq!(first.unwrap().status(), 200);
        // Let the connection task take up the idle state (hyper asks for the next request).
        while !pool
            .shared
            .lock()
            .idle
            .first()
            .is_some_and(|i| i.conn.sender.is_ready() && !i.conn.sender.is_closed())
        {
            tokio::task::yield_now().await;
        }
        // Shutting down the server's write side completes at once (no yield): the client's next read sees the end
        // of stream, but its connection task does not run before the request below is queued.
        server.shutdown().await.unwrap();

        let (opts, handed_off) = write();
        let failure = pool.send(request(URL), opts).await.unwrap_err();
        assert_eq!(failure.phase, Phase::NotHandedOff, "{:?}", failure.error);
        assert!(
            handed_off.load(Ordering::SeqCst),
            "the request was queued on the connection (the hook ran) before hyper handed it back"
        );
        let mut rest = Vec::new();
        server.read_to_end(&mut rest).await.unwrap();
        assert!(rest.is_empty(), "the server read {} bytes", rest.len());
        assert_eq!(connector.connects(), 1, "no second connection was opened");
        assert!(servers.try_recv().is_err());
        assert!(
            pool.shared.lock().idle.is_empty(),
            "the connection is not pooled"
        );
    }

    /// A sender whose connection has not asked for a request refuses it at once in `try_send_request`: nothing is
    /// handed off and the hook does not run. `Pool::send` only reaches this branch in a race (it checks `is_ready()`
    /// just before), so the test drives the hand-off step itself with a sender that is not ready ([`busy_sender`]).
    #[tokio::test]
    async fn a_request_refused_at_once_is_not_handed_off_and_the_hook_does_not_run() {
        let (mut sender, connection, _server) = busy_sender().await;
        let (opts, handed_off) = write();
        let req = http::Request::post("/x")
            .body(Full::new(Bytes::from_static(b"jData={}")))
            .unwrap();
        let waits = super::Waits::start(&settings().limits);
        let failure = super::hand_off(&mut sender, req, opts.on_handed_off, &waits)
            .await
            .unwrap_err();
        assert_eq!(failure.phase, Phase::NotHandedOff, "{:?}", failure.error);
        assert!(!handed_off.load(Ordering::SeqCst));
        drop(connection);
    }

    // ----- the pre-send bound of a state-changing send -----

    /// Idle connections that never become ready (their connection tasks never run) must not stretch a
    /// state-changing send's wait before the hand-off beyond the connect timeout, however many there are.
    #[tokio::test(start_paused = true)]
    async fn a_state_changing_send_waits_at_most_the_connect_timeout_before_the_hand_off() {
        let s = PoolSettings {
            connect_timeout: Duration::from_secs(2),
            ..settings()
        };
        let (pool, connector, server, heads) = pool_with(s, Some(Duration::ZERO));
        let mut held = Vec::new();
        for id in 0..3u64 {
            let (sender, connection, server_half) = busy_sender().await;
            held.push((server_half, connection));
            let conn = Conn {
                id: u64::MAX - id,
                created: Instant::now(),
                key: Key {
                    tls: false,
                    authority: Authority::from_static("127.0.0.1:1"),
                },
                sender,
                shared: Arc::downgrade(&pool.shared),
                _permit: pool.shared.permits.clone().try_acquire_owned().unwrap(),
            };
            pool.shared.lock().idle.push(Idle {
                conn,
                since: Instant::now(),
            });
        }
        let start = Instant::now();
        let (opts, handed_off) = write();
        let result = pool.send(request(URL), opts).await;
        let elapsed = start.elapsed();
        assert!(elapsed <= Duration::from_secs(2), "waited {elapsed:?}");
        let failure = result.expect_err("the wait must end before the hand-off");
        assert_eq!(failure.phase, Phase::PoolWait, "{:?}", failure.error);
        assert!(
            matches!(failure.error, SendErrorSource::PoolTimeout),
            "{:?}",
            failure.error
        );
        assert!(!handed_off.load(Ordering::SeqCst));
        assert_eq!(connector.connects(), 0);
        assert!(heads.lock().unwrap().is_empty());
        pool.close();
        server.abort();
    }
}
