//! The local redirect server of the login command (contract §6.6 step 1): `GET /callback?code=...` on the listener the
//! command opened, served with hyper on the command's runtime. Each connection is served by its own task, so an idle
//! connection a browser opens first cannot delay the real redirect. At most 8 connections are served at once (a ninth
//! waits until one closes); each must send its request headers within 10 s and ends after one reply or 10 s, so a
//! connection from another local program, idle, stalled or oversized (16 KiB of headers at most), holds a slot for at
//! most 10 s.
//!
//! The first code wins (200); a later one is answered 409 and never used; no code is 400; any other path is 404. A
//! request whose `Host` names neither this computer's loopback nor the listening address, or that the browser did not
//! make as a page load (`Sec-Fetch-Mode` other than `navigate`, `Sec-Fetch-Dest` other than `document`), is answered
//! 400 "Bad request." without using up the code, and one line per kind of refusal is reported (never the header or a
//! code). Nothing is logged: the request line holds the code.

use std::convert::Infallible;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures_util::future::{Either, select};
use http::header::{CONTENT_TYPE, HOST, HeaderValue};
use http::{HeaderMap, Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use zeroize::Zeroizing;

use crate::core::fields::py_strip;

use super::lock;
use super::prompt::query_value;

/// The path of the redirect URL.
pub(crate) const CALLBACK_PATH: &str = "/callback";

/// How long a connection may take to send its request headers, and how long it may stay open in all.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a close lets the connection that won the code finish writing its "Login complete" reply.
const WINNER_GRACE: Duration = Duration::from_millis(500);

/// The connections served at once.
const MAX_CONNECTIONS: usize = 8;

/// The most bytes of a request's line and headers.
const MAX_HEADER_BYTES: usize = 16 * 1024;

/// The line reported (once per server) for a request with an unexpected `Host`.
const REFUSED_HOST: &str = "Refused a callback request with an unexpected Host header; the redirect URL must use \
                            127.0.0.1 or localhost.";

/// The line reported (once per server) for a request that is not a page load.
const REFUSED_NOT_A_PAGE_LOAD: &str = "Refused a callback request that the browser did not make as a page load (an \
                                       image, script or fetch of a web page); the code must arrive through the \
                                       browser's address bar.";

/// The redirect server: serving until [`CallbackServer::close`].
pub(crate) struct CallbackServer {
    state: Arc<State>,
    stop: Arc<Notify>,
    task: Mutex<Option<JoinHandle<()>>>,
}

/// What the connections share.
struct State {
    /// The `--listen-host` address, also accepted as the `Host`.
    listen_host: String,
    /// Set by the first request carrying a code.
    claimed: AtomicBool,
    /// The first code, published as soon as its 200 reply is queued.
    code: Mutex<Option<Zeroizing<String>>>,
    /// Set once the connection that won the code has ended (its reply written, or the browser gone).
    winner_done: AtomicBool,
    /// Notified when `winner_done` is set.
    winner_finished: Notify,
    /// How long each reply waits before it is written (zero in the command; tests slow the reply down).
    reply_delay: Duration,
    /// Refusal lines not yet reported.
    notes: Mutex<Vec<&'static str>>,
    /// Refusal lines already reported (each once).
    told: Mutex<Vec<&'static str>>,
    /// Notified when a code or a note arrives.
    changed: Notify,
}

impl State {
    /// Reports `line` the first time only.
    fn tell(&self, line: &'static str) {
        {
            let mut told = lock(&self.told);
            if told.contains(&line) {
                return;
            }
            told.push(line);
        }
        lock(&self.notes).push(line);
        self.changed.notify_one();
    }
}

impl CallbackServer {
    /// Serves the redirect on `listener` (taken over: [`CallbackServer::close`] closes it). Must be called on the
    /// command's runtime; `listen_host` is the address the listener is bound to.
    pub(crate) fn start(listener: TcpListener, listen_host: &str) -> Self {
        Self::start_with(listener, listen_host, Duration::ZERO)
    }

    /// [`CallbackServer::start`] with each reply written only after `reply_delay` (tests of a close that lands while
    /// a reply is being written).
    pub(crate) fn start_with(
        listener: TcpListener,
        listen_host: &str,
        reply_delay: Duration,
    ) -> Self {
        let state = Arc::new(State {
            listen_host: listen_host.to_owned(),
            claimed: AtomicBool::new(false),
            code: Mutex::new(None),
            winner_done: AtomicBool::new(false),
            winner_finished: Notify::new(),
            reply_delay,
            notes: Mutex::new(Vec::new()),
            told: Mutex::new(Vec::new()),
            changed: Notify::new(),
        });
        let stop = Arc::new(Notify::new());
        let task = tokio::spawn(serve(listener, Arc::clone(&state), Arc::clone(&stop)));
        Self {
            state,
            stop,
            task: Mutex::new(Some(task)),
        }
    }

    /// The code received (as soon as its 200 reply was queued), taken; `None` before.
    pub(crate) fn take_code(&self) -> Option<Zeroizing<String>> {
        lock(&self.state.code).take()
    }

    /// Whether a request carrying a code has won it.
    #[cfg(test)]
    pub(crate) fn has_claimed(&self) -> bool {
        self.state.claimed.load(Ordering::SeqCst)
    }

    /// The refusal lines not yet reported, taken.
    pub(crate) fn take_notes(&self) -> Vec<&'static str> {
        std::mem::take(&mut *lock(&self.state.notes))
    }

    /// Completes when a code or a refusal line arrived since the last call (at once when one did already).
    pub(crate) async fn changed(&self) {
        self.state.changed.notified().await;
    }

    /// Stops the server: the listener is closed, the connection that won the code may finish writing its reply (at
    /// most [`WINNER_GRACE`]), every other connection is ended at once, and the serving task has ended. The code stays
    /// available to [`CallbackServer::take_code`]. Safe to call more than once.
    pub(crate) async fn close(&self) {
        self.stop.notify_one();
        let task = lock(&self.task).take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }
}

/// Accepts connections until `stop`, each served by its own task, at most [`MAX_CONNECTIONS`] at once; then closes the
/// listener and ends every connection.
async fn serve(listener: TcpListener, state: Arc<State>, stop: Arc<Notify>) {
    let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut connections = JoinSet::new();
    let mut stopped = pin!(stop.notified());
    loop {
        while connections.try_join_next().is_some() {}
        let permit =
            match select(pin!(Arc::clone(&permits).acquire_owned()), stopped.as_mut()).await {
                Either::Left((Ok(permit), _)) => permit,
                Either::Left((Err(_), _)) | Either::Right(_) => break,
            };
        let stream = match select(pin!(listener.accept()), stopped.as_mut()).await {
            Either::Left((Ok((stream, _)), _)) => stream,
            Either::Left((Err(_), _)) => {
                // Out of file descriptors, say: try again shortly.
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
            Either::Right(_) => break,
        };
        let state = Arc::clone(&state);
        connections.spawn(async move {
            serve_connection(stream, state).await;
            drop(permit);
        });
    }
    drop(listener);
    if state.claimed.load(Ordering::SeqCst) {
        // The browser is being told "Login complete": let that reply reach it.
        let winner_finished = async {
            loop {
                let mut notified = pin!(state.winner_finished.notified());
                notified.as_mut().enable();
                if state.winner_done.load(Ordering::SeqCst) {
                    return;
                }
                notified.await;
            }
        };
        let _ = tokio::time::timeout(WINNER_GRACE, winner_finished).await;
    }
    connections.shutdown().await;
}

/// Serves one connection: one request, one reply. A code it wins is published at once (see [`answer`]); when the
/// connection ends, the server learns that the winning reply is done.
async fn serve_connection(stream: TcpStream, state: Arc<State>) {
    let won = Arc::new(AtomicBool::new(false));
    let service = {
        let (state, won) = (Arc::clone(&state), Arc::clone(&won));
        service_fn(move |request: Request<Incoming>| {
            let reply = answer(&request, &state, &won);
            let delay = state.reply_delay;
            async move {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                Ok::<_, Infallible>(reply)
            }
        })
    };
    let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(CONNECTION_TIMEOUT)
        .keep_alive(false)
        .max_buf_size(MAX_HEADER_BYTES)
        .serve_connection(TokioIo::new(stream), service);
    let _ = tokio::time::timeout(CONNECTION_TIMEOUT, connection).await;
    if won.load(Ordering::SeqCst) {
        state.winner_done.store(true, Ordering::SeqCst);
        state.winner_finished.notify_waiters();
    }
}

/// The reply to one request. A code it wins is published at once, with the 200 reply queued: a deadline or a close
/// that lands while the reply is being written can no longer lose a code the browser is told was received (the
/// close lets that reply finish). `won` marks the winning connection.
fn answer(request: &Request<Incoming>, state: &State, won: &AtomicBool) -> Response<Full<Bytes>> {
    let headers = request.headers();
    // Both checks come before anything can claim the single code; neither header is echoed.
    let host = headers.get(HOST).map(|v| v.to_str().unwrap_or_default());
    if !host_allowed(host, &state.listen_host) {
        state.tell(REFUSED_HOST);
        return reply(StatusCode::BAD_REQUEST, "Bad request.");
    }
    if not_a_navigation(
        header_text(headers, "sec-fetch-mode"),
        header_text(headers, "sec-fetch-dest"),
    ) {
        state.tell(REFUSED_NOT_A_PAGE_LOAD);
        return reply(StatusCode::BAD_REQUEST, "Bad request.");
    }
    if request.uri().path().trim_end_matches('/') != CALLBACK_PATH {
        return reply(StatusCode::NOT_FOUND, "Not found.");
    }
    let Some(code) = request.uri().query().and_then(|q| query_value(q, "code")) else {
        return reply(
            StatusCode::BAD_REQUEST,
            "No authorisation code in the redirect.",
        );
    };
    if state.claimed.swap(true, Ordering::SeqCst) {
        return reply(
            StatusCode::CONFLICT,
            "Login already received. You can close this window.",
        );
    }
    won.store(true, Ordering::SeqCst);
    *lock(&state.code) = Some(Zeroizing::new(code));
    state.changed.notify_one();
    reply(
        StatusCode::OK,
        "Login complete. You can close this window and return to the terminal.",
    )
}

/// A header's text; a value that is not visible ASCII reads as empty (so it is never `navigate` or `document`).
fn header_text<'h>(headers: &'h HeaderMap, name: &str) -> Option<&'h str> {
    headers
        .get(name)
        .map(|value| value.to_str().unwrap_or_default())
}

/// A short plain-text reply.
fn reply(status: StatusCode, text: &'static str) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from_static(text.as_bytes())));
    *response.status_mut() = status;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

/// Whether a `Host` header names this computer's loopback (`127.0.0.1`, `localhost`, `[::1]`) or the listening
/// address, with an optional port. Anything else is a page reached under another name (DNS rebinding), never the
/// login redirect. In a container the published port may differ and the listening address is `0.0.0.0` while the
/// browser opens `127.0.0.1`.
pub(crate) fn host_allowed(header: Option<&str>, listen_host: &str) -> bool {
    let Some(header) = header else {
        return false;
    };
    let (name, port) = if let Some(rest) = header.strip_prefix('[') {
        let Some((inner, after)) = rest.split_once(']') else {
            return false;
        };
        let inner_ok = !inner.is_empty()
            && inner
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.');
        if !inner_ok {
            return false;
        }
        let port = match after {
            "" => None,
            _ => match after.strip_prefix(':') {
                Some(port) => Some(port),
                None => return false,
            },
        };
        (format!("[{inner}]"), port)
    } else {
        let (name, port) = match header.split_once(':') {
            Some((name, port)) => (name, Some(port)),
            None => (header, None),
        };
        let name_ok = !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
        if !name_ok {
            return false;
        }
        (name.to_owned(), port)
    };
    if let Some(port) = port {
        if port.is_empty() || port.len() > 5 || !port.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    let name = name.to_ascii_lowercase();
    matches!(name.as_str(), "127.0.0.1" | "localhost" | "[::1]")
        || name == listen_host.to_ascii_lowercase()
}

/// Whether the browser marked the request as other than a top-level page load (`Sec-Fetch-Mode` not `navigate`, or
/// `Sec-Fetch-Dest` not `document`): an image, script or fetch of some web page must not use up the single code.
/// Without these headers (an older browser, a URL opened by a tool) the request is accepted.
pub(crate) fn not_a_navigation(mode: Option<&str>, dest: Option<&str>) -> bool {
    let differs =
        |value: Option<&str>, want: &str| value.is_some_and(|v| py_strip(v).to_lowercase() != want);
    differs(mode, "navigate") || differs(dest, "document")
}
