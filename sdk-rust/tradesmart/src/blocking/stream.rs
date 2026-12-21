//! The blocking stream [`TradeSmartStream`] (contract §9.8): an [`AsyncTradeSmartStream`] driven by the
//! blocking runtime's thread, its handlers plain closures run on a dedicated dispatcher thread (`tradesmart-dispatch`).
//!
//! **Handlers.** For every handler set, the async stream gets a forwarder: on the async dispatcher task it hands the
//! call to the dispatcher thread and awaits its end, so the async layer keeps every delivery rule (one at a time, in
//! arrival order, `on_message` first, no message after a stop, the 2 s bound of an outside stop, a panic reported to
//! `on_error`: the forwarder re-raises the handler's panic inside the async dispatcher's own catch). A slow handler
//! holds only the dispatcher thread; the runtime thread keeps reading, answering heartbeats and serving REST.
//!
//! **Calls inside a handler.** A method of this stream called on its dispatcher thread runs inside the async
//! dispatcher task, which is waiting for that very handler: `stop()` and `close()` then only begin the stop and return
//! at once, `run_forever()` and `messages()` are refused, and subscriptions work. Blocking client calls hop to their
//! client's runtime as anywhere else.

use std::any::Any;
use std::fmt;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use tokio::sync::mpsc::{UnboundedSender, error::SendError, unbounded_channel};
use tokio::task::AbortHandle;

use super::TradeSmart;
use super::runtime::{BlockingRuntime, wait_on_this_thread};
use crate::auth::AccessToken;
use crate::config::ClientConfig;
use crate::environments::Environment;
use crate::error::Error;
use crate::log::{SafeText, ts_warn};
use crate::models::StreamState;
use crate::stream::proto::{CLOSE_TIMEOUT, seconds_text};
use crate::stream::{AsyncTradeSmartStream, MessageStream, ScripKey, StreamMessage};

/// The name of a stream's dispatcher thread.
pub(crate) const DISPATCH_THREAD: &str = "tradesmart-dispatch";
/// How long a blocking subscribe or unsubscribe waits (contract §9.8).
const SUBSCRIBE_WAIT: Duration = Duration::from_secs(10);
/// The `Error::RequestTimeout` text of a subscription hop (`{timeout}` filled in).
const SUBSCRIBE_TIMEOUT: &str = "stream did not confirm the request within {timeout}s; it may still take effect and will be restored on reconnect";
/// A blocking subscription's bound.
const SUBSCRIBE: Bound = Bound {
    wait: SUBSCRIBE_WAIT,
    message: SUBSCRIBE_TIMEOUT,
    // True for both paths: a subscription never waits for the network either way.
    inline_message: SUBSCRIBE_TIMEOUT,
};
/// A blocking live-chain call's margin over its own bounds (contract §9.8, as Python's).
const CHAIN_MARGIN: Duration = Duration::from_secs(30);

/// How long a hop waits, and its `Error::RequestTimeout` texts (`{timeout}` is filled in): `message` when the call ran
/// on the runtime thread (it is cancelled), `inline_message` when it ran inline on the async dispatcher inside one of
/// the stream's handlers (it cannot be cancelled there and keeps running).
#[derive(Clone, Copy)]
pub(crate) struct Bound {
    pub(crate) wait: Duration,
    pub(crate) message: &'static str,
    pub(crate) inline_message: &'static str,
}

/// What to do with a result that arrives after its caller stopped waiting.
pub(crate) type Orphan<T> = Box<dyn FnOnce(T) -> BoxFuture<'static, ()> + Send>;

/// How long a blocking live-chain call waits for the runtime thread: a script-master check and download (two requests,
/// each bounded by the connect and read timeouts), a chain close, and a margin.
fn chain_wait(config: &ClientConfig) -> Duration {
    config
        .connect_timeout
        .saturating_add(config.read_timeout)
        .saturating_mul(2)
        .saturating_add(CLOSE_TIMEOUT)
        .saturating_add(CHAIN_MARGIN)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---- handlers ----

type MessageFn = Arc<dyn Fn(StreamMessage) + Send + Sync>;
type EventFn = Arc<dyn Fn() + Send + Sync>;
type ErrorFn = Arc<dyn Fn(Error) + Send + Sync>;
type StateFn = Arc<dyn Fn(StreamState) + Send + Sync>;

/// The handlers of one blocking stream (each optional).
#[derive(Clone, Default)]
struct Handlers {
    on_message: Option<MessageFn>,
    on_touchline: Option<MessageFn>,
    on_depth: Option<MessageFn>,
    on_order_update: Option<MessageFn>,
    on_position: Option<MessageFn>,
    on_connect: Option<EventFn>,
    on_disconnect: Option<EventFn>,
    on_reconnect: Option<EventFn>,
    on_error: Option<ErrorFn>,
    on_state_change: Option<StateFn>,
}

/// The optional settings of a [`TradeSmartStream`]: the access token (as text or as an [`AccessToken`], not both;
/// [`TradeSmartStream::new`] needs one), the configuration and the handlers.
///
/// Handlers are plain closures. They run on the stream's own dispatcher thread (`tradesmart-dispatch`), one at a time,
/// in arrival order: for each message `on_message` first, then the typed handler (`on_touchline` for `tk`/`tf`,
/// `on_depth` for `dk`/`df`, `on_order_update` for `om`, `on_position` for `pk`/`pm`). A slow handler never delays the
/// reading of the connection, the heartbeats or the reconnects, which run on the runtime thread. Inside a handler you
/// may subscribe, unsubscribe, stop or close the stream and make blocking client calls (an order straight from a tick).
/// A handler that panics is reported to `on_error` (a panic in `on_error` or `on_state_change` is only logged); the
/// stream continues. Setting a handler again replaces it.
///
/// ```
/// use tradesmart::StreamMessage;
/// use tradesmart::blocking::StreamOptions;
///
/// let options = StreamOptions::default()
///     .access_token("the-token")
///     .on_touchline(|msg: StreamMessage| {
///         let _ = msg; // e.g. place an order with a blocking client clone
///     });
/// # let _ = options;
/// ```
///
/// `Debug` never shows the token.
#[non_exhaustive]
#[derive(Clone, Default)]
pub struct StreamOptions {
    /// The token and configuration (its handlers stay unset).
    base: crate::stream::StreamOptions,
    handlers: Handlers,
}

impl StreamOptions {
    /// The access token as text, sent as it is (stripped of surrounding whitespace) and never checked for expiry.
    #[must_use]
    pub fn access_token(mut self, token: impl Into<String>) -> Self {
        self.base = self.base.access_token(token);
        self
    }

    /// The access token with its issue time, checked for expiry before connecting and before every reconnect while
    /// [`ClientConfig::check_token_expiry`] is on.
    #[must_use]
    pub fn token(mut self, token: AccessToken) -> Self {
        self.base = self.base.token(token);
        self
    }

    /// The configuration (default: [`ClientConfig::default`]; `from_client` takes the client's).
    #[must_use]
    pub fn config(mut self, config: ClientConfig) -> Self {
        self.base = self.base.config(config);
        self
    }

    /// Called for every message, before its typed handler.
    #[must_use]
    pub fn on_message(mut self, f: impl Fn(StreamMessage) + Send + Sync + 'static) -> Self {
        self.handlers.on_message = Some(Arc::new(f));
        self
    }

    /// Called for every touchline message (`tk`, `tf`).
    #[must_use]
    pub fn on_touchline(mut self, f: impl Fn(StreamMessage) + Send + Sync + 'static) -> Self {
        self.handlers.on_touchline = Some(Arc::new(f));
        self
    }

    /// Called for every depth message (`dk`, `df`).
    #[must_use]
    pub fn on_depth(mut self, f: impl Fn(StreamMessage) + Send + Sync + 'static) -> Self {
        self.handlers.on_depth = Some(Arc::new(f));
        self
    }

    /// Called for every order update (`om`).
    #[must_use]
    pub fn on_order_update(mut self, f: impl Fn(StreamMessage) + Send + Sync + 'static) -> Self {
        self.handlers.on_order_update = Some(Arc::new(f));
        self
    }

    /// Called for every position message (`pk`, `pm`).
    #[must_use]
    pub fn on_position(mut self, f: impl Fn(StreamMessage) + Send + Sync + 'static) -> Self {
        self.handlers.on_position = Some(Arc::new(f));
        self
    }

    /// Called every time the stream becomes `CONNECTED`.
    #[must_use]
    pub fn on_connect(mut self, f: impl Fn() + Send + Sync + 'static) -> Self {
        self.handlers.on_connect = Some(Arc::new(f));
        self
    }

    /// Called once each time `CONNECTED` is left (after an earlier `on_connect`; never after a failed initial
    /// connect).
    #[must_use]
    pub fn on_disconnect(mut self, f: impl Fn() + Send + Sync + 'static) -> Self {
        self.handlers.on_disconnect = Some(Arc::new(f));
        self
    }

    /// Called after each successful reconnect, after `on_connect`.
    #[must_use]
    pub fn on_reconnect(mut self, f: impl Fn() + Send + Sync + 'static) -> Self {
        self.handlers.on_reconnect = Some(Arc::new(f));
        self
    }

    /// Called with the terminal error that ended the stream (after the messages received before it) and with every
    /// handler panic.
    #[must_use]
    pub fn on_error(mut self, f: impl Fn(Error) + Send + Sync + 'static) -> Self {
        self.handlers.on_error = Some(Arc::new(f));
        self
    }

    /// Called once for every state change (contract §9.6).
    #[must_use]
    pub fn on_state_change(mut self, f: impl Fn(StreamState) + Send + Sync + 'static) -> Self {
        self.handlers.on_state_change = Some(Arc::new(f));
        self
    }

    /// The async stream's options: the token and configuration, and a forwarder to `link` for every handler set.
    fn into_async(self, link: &Arc<Link>) -> crate::stream::StreamOptions {
        /// Sets the async handler `$slot` to forward `$args` to the blocking one.
        macro_rules! forward_slot {
            ($options:ident, $handlers:ident, $slot:ident, ($($arg:ident: $ty:ty),*)) => {
                if let Some(f) = $handlers.$slot {
                    let link = Arc::clone(link);
                    $options = $options.$slot(move |$($arg: $ty),*| {
                        let f = Arc::clone(&f);
                        forward(Arc::clone(&link), Box::new(move || f($($arg),*)))
                    });
                }
            };
        }
        let mut options = self.base;
        let handlers = self.handlers;
        forward_slot!(options, handlers, on_message, (m: StreamMessage));
        forward_slot!(options, handlers, on_touchline, (m: StreamMessage));
        forward_slot!(options, handlers, on_depth, (m: StreamMessage));
        forward_slot!(options, handlers, on_order_update, (m: StreamMessage));
        forward_slot!(options, handlers, on_position, (m: StreamMessage));
        forward_slot!(options, handlers, on_connect, ());
        forward_slot!(options, handlers, on_disconnect, ());
        forward_slot!(options, handlers, on_reconnect, ());
        forward_slot!(options, handlers, on_error, (e: Error));
        forward_slot!(options, handlers, on_state_change, (s: StreamState));
        options
    }
}

impl fmt::Debug for StreamOptions {
    /// Whether the token is set and which handlers are, never the token.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let h = &self.handlers;
        let set: Vec<&str> = [
            ("on_message", h.on_message.is_some()),
            ("on_touchline", h.on_touchline.is_some()),
            ("on_depth", h.on_depth.is_some()),
            ("on_order_update", h.on_order_update.is_some()),
            ("on_position", h.on_position.is_some()),
            ("on_connect", h.on_connect.is_some()),
            ("on_disconnect", h.on_disconnect.is_some()),
            ("on_reconnect", h.on_reconnect.is_some()),
            ("on_error", h.on_error.is_some()),
            ("on_state_change", h.on_state_change.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, on)| on.then_some(name))
        .collect();
        let token = if self.base.access_token.is_some() || self.base.token.is_some() {
            "<set>"
        } else {
            "<unset>"
        };
        f.debug_struct("StreamOptions")
            .field("access_token", &token)
            .field("config", &self.base.config)
            .field("handlers", &set)
            .finish()
    }
}

// ---- the dispatcher thread ----

/// One handler call for the dispatcher thread.
pub(super) type Job = Box<dyn FnOnce() + Send>;

/// What the async dispatcher task hears from the dispatcher thread while one handler runs.
enum Back {
    /// The handler returned (`None`) or panicked (its payload).
    Done(Option<Box<dyn Any + Send>>),
    /// A call of this stream made inside the handler, to run on the async dispatcher task.
    Op(BoxFuture<'static, ()>),
}

/// A handler call and where its answers go.
struct Work {
    job: Job,
    back: UnboundedSender<Back>,
}

/// A thread's end, for a bounded join.
#[derive(Default)]
struct Finished {
    done: Mutex<bool>,
    cv: Condvar,
}

impl Finished {
    fn set(&self) {
        *lock(&self.done) = true;
        self.cv.notify_all();
    }

    /// Whether the thread ended within `bound`.
    fn wait(&self, bound: Duration) -> bool {
        let (done, _) = self
            .cv
            .wait_timeout_while(lock(&self.done), bound, |done| !*done)
            .unwrap_or_else(PoisonError::into_inner);
        *done
    }
}

/// Sets [`Finished`] when the dispatcher thread's loop ends.
struct FinishOnDrop(Arc<Finished>);

impl Drop for FinishOnDrop {
    fn drop(&mut self) {
        self.0.set();
    }
}

/// The dispatcher thread of one stream and the way to it.
pub(crate) struct Link {
    sender: Mutex<Option<mpsc::Sender<Work>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
    thread_id: ThreadId,
    /// Where the calls made inside the running handler go (set while one runs).
    current: Arc<Mutex<Option<UnboundedSender<Back>>>>,
    finished: Arc<Finished>,
}

impl Link {
    /// Starts the dispatcher thread.
    fn start() -> Result<Arc<Self>, Error> {
        let (sender, work) = mpsc::channel::<Work>();
        let current = Arc::new(Mutex::new(None));
        let finished = Arc::new(Finished::default());
        let thread = thread::Builder::new()
            .name(DISPATCH_THREAD.to_owned())
            .spawn({
                let (current, finished) = (Arc::clone(&current), Arc::clone(&finished));
                move || run_dispatcher(&work, &current, finished)
            })
            .map_err(|_| {
                Error::configuration("the stream's dispatcher thread could not be started")
            })?;
        Ok(Arc::new(Self {
            sender: Mutex::new(Some(sender)),
            thread_id: thread.thread().id(),
            thread: Mutex::new(Some(thread)),
            current,
            finished,
        }))
    }

    /// Whether the caller runs on this stream's dispatcher thread (inside one of its handlers).
    pub(crate) fn on_dispatch_thread(&self) -> bool {
        thread::current().id() == self.thread_id
    }

    /// Where a call made inside the running handler goes; `None` elsewhere.
    fn context(&self) -> Option<UnboundedSender<Back>> {
        if !self.on_dispatch_thread() {
            return None;
        }
        lock(&self.current).clone()
    }

    /// Hands `work` to the thread; `false` once it is shut.
    fn send(&self, work: Work) -> bool {
        lock(&self.sender)
            .as_ref()
            .is_some_and(|sender| sender.send(work).is_ok())
    }

    /// Ends the thread once it is idle: with `join`, waits for it (at most [`CLOSE_TIMEOUT`], also for a
    /// handler the async stop gave up on); else (a drop) leaves it to end on its own. Never joins from the thread itself.
    fn shut(&self, join: bool) {
        drop(lock(&self.sender).take());
        let Some(thread) = lock(&self.thread).take() else {
            return;
        };
        if !join || self.on_dispatch_thread() {
            return;
        }
        // Also for a handler the async stop gave up on: one that ends within the bound is joined all the same.
        if self.finished.wait(CLOSE_TIMEOUT) {
            let _ = thread.join();
        } else {
            ts_warn!(
                T_STREAM,
                SafeText::new(
                    "a blocking stream handler was still running after the stream closed; it was left to finish"
                )
            );
        }
    }
}

/// The dispatcher thread: runs each handler call with its panic caught, then reports its end.
fn run_dispatcher(
    work: &mpsc::Receiver<Work>,
    current: &Mutex<Option<UnboundedSender<Back>>>,
    finished: Arc<Finished>,
) {
    let _finish = FinishOnDrop(finished);
    while let Ok(Work { job, back }) = work.recv() {
        *lock(current) = Some(back.clone());
        let panicked = std::panic::catch_unwind(AssertUnwindSafe(job)).err();
        *lock(current) = None;
        // The forwarder may be gone (an outside stop gave up on this handler).
        let _ = back.send(Back::Done(panicked));
    }
}

/// The async handler of one blocking handler call: hands `job` to the dispatcher thread, runs the stream calls made
/// inside it, and ends when it does (re-raising its panic for the async dispatcher, which reports it).
pub(super) async fn forward(link: Arc<Link>, job: Job) {
    let (back, mut answers) = unbounded_channel();
    if !link.send(Work { job, back }) {
        return;
    }
    while let Some(answer) = answers.recv().await {
        match answer {
            Back::Op(op) => op.await,
            Back::Done(panicked) => {
                if let Some(payload) = panicked {
                    std::panic::resume_unwind(payload);
                }
                return;
            }
        }
    }
}

// ---- one hop's answer ----

/// Where a hop's answer goes: the caller waits on it, the call fills it.
struct Reply<T> {
    state: Mutex<ReplyState<T>>,
    ready: Condvar,
}

impl<T> Default for Reply<T> {
    fn default() -> Self {
        Self {
            state: Mutex::new(ReplyState::Waiting),
            ready: Condvar::new(),
        }
    }
}

enum ReplyState<T> {
    /// The call runs; the caller waits.
    Waiting,
    /// The call's result, not yet taken.
    Ready(Result<T, Error>),
    /// The call ended without a result (cancelled).
    Dropped,
    /// The caller stopped waiting (it took the result, or its bound passed).
    GaveUp,
}

/// Marks the reply `Dropped` when the call ends without having answered.
struct DropMark<T>(Arc<Reply<T>>);

impl<T> Drop for DropMark<T> {
    fn drop(&mut self) {
        let mut state = lock(&self.0.state);
        if matches!(*state, ReplyState::Waiting) {
            *state = ReplyState::Dropped;
            self.0.ready.notify_all();
        }
    }
}

/// The call of one hop: `fut`'s result goes to `reply`, or, when the caller stopped waiting, a success to `orphan`.
fn call_op<T: Send + 'static>(
    fut: BoxFuture<'static, Result<T, Error>>,
    reply: Arc<Reply<T>>,
    orphan: Option<Orphan<T>>,
) -> BoxFuture<'static, ()> {
    // Made before the future, so a call dropped before its first poll (a shutdown, a refused spawn, a stop that ends
    // the dispatcher) still answers its caller.
    let mark = DropMark(Arc::clone(&reply));
    Box::pin(async move {
        let result = fut.await;
        let late = {
            let mut state = lock(&reply.state);
            if matches!(*state, ReplyState::Waiting) {
                *state = ReplyState::Ready(result);
                reply.ready.notify_all();
                None
            } else {
                Some(result)
            }
        };
        drop(mark);
        if let (Some(Ok(value)), Some(orphan)) = (late, orphan) {
            // A task of its own: the hop's abort of this call cannot cut the clean-up short. Without a runtime (never
            // the case: calls run on the runtime or the dispatcher task) it runs here.
            let cleanup = orphan(value);
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => drop(handle.spawn(cleanup)),
                Err(_) => cleanup.await,
            }
        }
    })
}

/// Waits for `reply`, at most `bound`: the result; on the bound, `abort` is aborted and the timeout text of the path the
/// call ran on (`inline` or the runtime) returned; a call that ended without answering is "stream stopped".
fn wait_reply<T>(
    reply: &Reply<T>,
    bound: Option<Bound>,
    abort: Option<AbortHandle>,
    inline: bool,
) -> Result<T, Error> {
    let waiting = |s: &mut ReplyState<T>| matches!(s, ReplyState::Waiting);
    let state = lock(&reply.state);
    let mut state = match bound {
        Some(bound) => {
            reply
                .ready
                .wait_timeout_while(state, bound.wait, waiting)
                .unwrap_or_else(PoisonError::into_inner)
                .0
        }
        None => reply
            .ready
            .wait_while(state, waiting)
            .unwrap_or_else(PoisonError::into_inner),
    };
    match std::mem::replace(&mut *state, ReplyState::GaveUp) {
        ReplyState::Ready(result) => result,
        ReplyState::Waiting => {
            drop(state);
            if let Some(abort) = abort {
                abort.abort();
            }
            let (wait, message) = bound.map_or((Duration::ZERO, SUBSCRIBE_TIMEOUT), |b| {
                (b.wait, if inline { b.inline_message } else { b.message })
            });
            Err(Error::request_timeout(
                &message.replace("{timeout}", &seconds_text(wait)),
            ))
        }
        ReplyState::Dropped | ReplyState::GaveUp => Err(Error::tradesmart(STOPPED_BEFORE)),
    }
}

/// The error of a hop whose call ended without answering.
const STOPPED_BEFORE: &str = "stream stopped before the request was processed";

// ---- the stream ----

/// The blocking WebSocket stream of one account (contract §9, §9.8), for programs without an async runtime: the same
/// as [`AsyncTradeSmartStream`] with every method blocking, its handlers plain closures (see [`StreamOptions`]) on a
/// dispatcher thread of its own, and [`messages`](Self::messages) a blocking iterator.
///
/// The connection (reading, heartbeats, reconnects) runs on the runtime thread of the blocking client it was built
/// from ([`from_client`](Self::from_client)), or on a runtime thread of its own. A stream is single-use:
/// [`start`](Self::start) connects it once; [`stop`](Self::stop) or [`close`](Self::close) ends it. `close()` also
/// ends the dispatcher thread and, when the stream is its last user, the runtime thread, and waits for both (a
/// handler still running 2 s after the stream stopped gets 2 s more on its thread, then is left to finish on its
/// own, with one WARNING). Dropping the
/// last clone stops the stream without waiting; a handler that holds a clone of its own stream keeps it alive until
/// `stop()` or `close()`. Subscriptions wait at most 10 s for the runtime thread (`Error::RequestTimeout`).
///
/// ```no_run
/// use tradesmart::blocking::{StreamOptions, TradeSmartStream};
/// use tradesmart::{ClientConfig, StreamMessage, TradeSmart};
///
/// # fn run() -> Result<(), tradesmart::Error> {
/// let client = TradeSmart::from_env(ClientConfig::default())?;
/// let orders = client.clone();
/// let options = StreamOptions::default().on_touchline(move |msg: StreamMessage| {
///     if let StreamMessage::TouchlineFeed(tick) = msg {
///         let _ = (tick.last_price, &orders); // decide, then `orders.place_order(..)`
///     }
/// });
/// let stream = TradeSmartStream::from_client(&client, options)?;
/// stream.start()?;
/// stream.subscribe_touchline(&["NSE|22".parse()?])?;
/// stream.run_forever()
/// # }
/// ```
///
/// `Debug` shows only the client id, the environment and the state, never the token.
#[derive(Clone)]
pub struct TradeSmartStream {
    inner: Arc<Inner>,
}

struct Inner {
    stream: AsyncTradeSmartStream,
    runtime: Arc<BlockingRuntime>,
    link: Arc<Link>,
    /// The stream's hold on the runtime was given back.
    released: AtomicBool,
    /// How long a live-chain call waits ([`chain_wait`]).
    chain_wait: Duration,
}

/// A stream that does not keep it alive (held by the forwarders of its live chains' `on_update`).
pub(super) struct WeakStream(Weak<Inner>);

impl WeakStream {
    /// The stream, while a clone of it is alive.
    pub(super) fn upgrade(&self) -> Option<TradeSmartStream> {
        self.0.upgrade().map(|inner| TradeSmartStream { inner })
    }
}

impl Drop for Inner {
    /// The last clone is gone: the dispatcher thread ends once idle and the runtime is let go, without waiting.
    fn drop(&mut self) {
        self.link.shut(false);
        if !self.released.swap(true, Ordering::SeqCst) {
            self.runtime.release_background();
        }
    }
}

impl TradeSmartStream {
    /// The stream of `client_id` with the token of `options`, on a runtime thread of its own; see
    /// [`AsyncTradeSmartStream::new`]. Nothing is connected until [`start`](Self::start).
    ///
    /// # Errors
    ///
    /// As [`AsyncTradeSmartStream::new`]; `Error::Configuration` when its threads cannot be started.
    pub fn new(client_id: impl Into<String>, options: StreamOptions) -> Result<Self, Error> {
        let client_id = client_id.into();
        let config = options.base.config.clone().unwrap_or_default();
        Self::build(options, &config, BlockingRuntime::new()?, |o| {
            AsyncTradeSmartStream::new(client_id, o)
        })
    }

    /// The stream the environment and the saved login describe, on a runtime thread of its own; see
    /// [`AsyncTradeSmartStream::from_env`].
    ///
    /// # Errors
    ///
    /// As [`AsyncTradeSmartStream::from_env`]; `Error::Configuration` when its threads cannot be started.
    pub fn from_env(options: StreamOptions) -> Result<Self, Error> {
        let config = options.base.config.clone().unwrap_or_default();
        Self::build(
            options,
            &config,
            BlockingRuntime::new()?,
            AsyncTradeSmartStream::from_env,
        )
    }

    /// A stream for `client` (its client id, current token, configuration unless `options` gives one, and connector),
    /// driven by the client's runtime thread, which then stays until both are closed; see
    /// [`AsyncTradeSmartStream::from_client`].
    ///
    /// # Errors
    ///
    /// As [`AsyncTradeSmartStream::from_client`]; `Error::Configuration` when its threads cannot be started.
    pub fn from_client(client: &TradeSmart, options: StreamOptions) -> Result<Self, Error> {
        let inner = client.inner();
        let runtime = if inner.runtime.acquire() {
            Arc::clone(&inner.runtime)
        } else {
            BlockingRuntime::new()?
        };
        let config = options
            .base
            .config
            .clone()
            .unwrap_or_else(|| inner.client.config().clone());
        Self::build(options, &config, runtime, |o| {
            AsyncTradeSmartStream::from_client(&inner.client, o)
        })
    }

    /// The stream `make` builds from the async options, with its dispatcher thread, on `runtime` (whose hold is given
    /// back when anything fails); `config` is the one the stream will have.
    fn build(
        options: StreamOptions,
        config: &ClientConfig,
        runtime: Arc<BlockingRuntime>,
        make: impl FnOnce(crate::stream::StreamOptions) -> Result<AsyncTradeSmartStream, Error>,
    ) -> Result<Self, Error> {
        let built = Link::start().and_then(|link| {
            let stream = make(options.into_async(&link))?;
            Ok((stream, link))
        });
        match built {
            Ok((stream, link)) => Ok(Self {
                inner: Arc::new(Inner {
                    stream,
                    runtime,
                    link,
                    released: AtomicBool::new(false),
                    chain_wait: chain_wait(config),
                }),
            }),
            Err(error) => {
                runtime.release_background();
                Err(error)
            }
        }
    }

    /// The runtime the stream runs on.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn runtime(&self) -> &Arc<BlockingRuntime> {
        &self.inner.runtime
    }

    /// Runs `fut` (a call of the async stream) and waits for it, at most `bound`: inside one of this stream's handlers
    /// inline on the async dispatcher task (which waits for that handler), anywhere else on the runtime thread.
    pub(crate) fn hop<T: Send + 'static>(
        &self,
        fut: BoxFuture<'static, Result<T, Error>>,
        bound: Option<Bound>,
    ) -> Result<T, Error> {
        self.hop_with(fut, bound, None)
    }

    /// [`hop`](Self::hop), with `orphan` run on a successful result that arrives after the caller stopped waiting (a
    /// call run inline cannot be cancelled; one on the runtime is, but may have finished just before).
    pub(crate) fn hop_with<T: Send + 'static>(
        &self,
        fut: BoxFuture<'static, Result<T, Error>>,
        bound: Option<Bound>,
        orphan: Option<Orphan<T>>,
    ) -> Result<T, Error> {
        let reply = Arc::new(Reply::default());
        let op = call_op(fut, Arc::clone(&reply), orphan);
        let (mut abort, mut inline) = (None, false);
        match self.inner.link.context() {
            Some(back) => match back.send(Back::Op(op)) {
                Ok(()) => inline = true,
                // The forwarder is gone (an outside stop gave up on this handler): the runtime runs it.
                Err(SendError(Back::Op(op))) => abort = self.inner.runtime.submit(op),
                Err(SendError(Back::Done(_))) => {}
            },
            None => abort = self.inner.runtime.submit(op),
        }
        wait_reply(&reply, bound, abort, inline)
    }

    /// A clone of the async stream (moved into a hop).
    pub(super) fn stream(&self) -> AsyncTradeSmartStream {
        self.inner.stream.clone()
    }

    /// The stream's dispatcher thread.
    pub(super) fn link(&self) -> &Arc<Link> {
        &self.inner.link
    }

    /// A handle that does not keep the stream alive.
    pub(super) fn downgrade(&self) -> WeakStream {
        WeakStream(Arc::downgrade(&self.inner))
    }

    /// How long a live-chain call waits.
    pub(super) fn chain_wait(&self) -> Duration {
        self.inner.chain_wait
    }

    /// The stream address and the token text of the connection (tests only).
    #[cfg(test)]
    pub(crate) fn address_and_token(&self) -> (String, String) {
        self.inner.stream.address_and_token()
    }

    /// The environment the stream talks to, `production` or `sandbox`; see [`AsyncTradeSmartStream::environment`].
    pub fn environment(&self) -> Environment {
        self.inner.stream.environment()
    }

    /// The client id.
    pub fn client_id(&self) -> &str {
        self.inner.stream.client_id()
    }

    // ---- lifecycle ----

    /// Connects the stream and returns once it is `CONNECTED`; see [`AsyncTradeSmartStream::start`]. The handlers
    /// start running on the dispatcher thread.
    ///
    /// # Errors
    ///
    /// As [`AsyncTradeSmartStream::start`].
    pub fn start(&self) -> Result<(), Error> {
        let stream = self.stream();
        self.hop(Box::pin(async move { stream.start().await }), None)
    }

    /// Stops the stream; see [`AsyncTradeSmartStream::stop`]: no message reaches a message handler from now on, the
    /// socket is closed, `messages()` yields the messages already received and ends. Called from outside a handler it
    /// waits for the stream's tasks and its dispatcher thread (a handler still running 2 s after the stream stopped gets
    /// 2 s more, then is left to finish on its own); called from a handler it only begins the stop and returns at once. Idempotent.
    pub fn stop(&self) {
        self.end(false);
    }

    /// [`stop`](Self::stop), except that the messages no handler received are counted in one WARNING; then, called
    /// from outside a handler, gives the runtime back (its thread ends and is joined when this stream was its last
    /// user). Every later call is refused. Idempotent.
    ///
    /// The wait is bounded: about 4 s (the closing handshake, a stuck handler and the dispatcher join take up to 2 s
    /// each, but the handshake normally answers at once; about 6 s when the server does not answer it), and at most
    /// about 13 s when this stream is the runtime's last owner (those 6 s, then up to 2 s for calls still running and
    /// up to 5 s for the runtime's threads).
    pub fn close(&self) {
        self.end(true);
    }

    fn end(&self, close: bool) {
        let stream = self.stream();
        let _ = self.hop(
            Box::pin(async move {
                if close {
                    stream.close().await;
                } else {
                    stream.stop().await;
                }
                Ok(())
            }),
            None,
        );
        if self.inner.link.on_dispatch_thread() {
            return; // begun inside a handler: the rest is done by an outside stop, close or the drop
        }
        self.inner.link.shut(true);
        if close && !self.inner.released.swap(true, Ordering::SeqCst) {
            self.inner.runtime.release();
        }
    }

    /// Starts the stream unless `start()` or `stop()` was called, then blocks until the stream has ended and every
    /// handler has run; see [`AsyncTradeSmartStream::run_forever`].
    ///
    /// # Errors
    ///
    /// As [`AsyncTradeSmartStream::run_forever`] (refused inside a handler).
    pub fn run_forever(&self) -> Result<(), Error> {
        let stream = self.stream();
        self.hop(Box::pin(async move { stream.run_forever().await }), None)
    }

    // ---- subscriptions (contract §9.4, §9.8) ----

    /// Subscribes to the touchline of `keys`; see [`AsyncTradeSmartStream::subscribe_touchline`]. Usable inside a
    /// handler.
    ///
    /// # Errors
    ///
    /// As [`AsyncTradeSmartStream::subscribe_touchline`]; `Error::RequestTimeout` when the runtime thread did not take
    /// the request within 10 s (it may still take effect and is restored on reconnect).
    pub fn subscribe_touchline(&self, keys: &[ScripKey]) -> Result<(), Error> {
        let (stream, keys) = (self.stream(), keys.to_vec());
        self.hop(
            Box::pin(async move { stream.subscribe_touchline(&keys).await }),
            Some(SUBSCRIBE),
        )
    }

    /// Unsubscribes from the touchline of `keys`.
    ///
    /// # Errors
    ///
    /// As [`subscribe_touchline`](Self::subscribe_touchline).
    pub fn unsubscribe_touchline(&self, keys: &[ScripKey]) -> Result<(), Error> {
        let (stream, keys) = (self.stream(), keys.to_vec());
        self.hop(
            Box::pin(async move { stream.unsubscribe_touchline(&keys).await }),
            Some(SUBSCRIBE),
        )
    }

    /// Subscribes to the market depth of `keys`.
    ///
    /// # Errors
    ///
    /// As [`subscribe_touchline`](Self::subscribe_touchline).
    pub fn subscribe_depth(&self, keys: &[ScripKey]) -> Result<(), Error> {
        let (stream, keys) = (self.stream(), keys.to_vec());
        self.hop(
            Box::pin(async move { stream.subscribe_depth(&keys).await }),
            Some(SUBSCRIBE),
        )
    }

    /// Unsubscribes from the market depth of `keys`.
    ///
    /// # Errors
    ///
    /// As [`subscribe_touchline`](Self::subscribe_touchline).
    pub fn unsubscribe_depth(&self, keys: &[ScripKey]) -> Result<(), Error> {
        let (stream, keys) = (self.stream(), keys.to_vec());
        self.hop(
            Box::pin(async move { stream.unsubscribe_depth(&keys).await }),
            Some(SUBSCRIBE),
        )
    }

    /// Subscribes to the account's order updates.
    ///
    /// # Errors
    ///
    /// As [`subscribe_touchline`](Self::subscribe_touchline).
    pub fn subscribe_orders(&self) -> Result<(), Error> {
        let stream = self.stream();
        self.hop(
            Box::pin(async move { stream.subscribe_orders().await }),
            Some(SUBSCRIBE),
        )
    }

    /// Unsubscribes from the order updates.
    ///
    /// # Errors
    ///
    /// As [`subscribe_touchline`](Self::subscribe_touchline).
    pub fn unsubscribe_orders(&self) -> Result<(), Error> {
        let stream = self.stream();
        self.hop(
            Box::pin(async move { stream.unsubscribe_orders().await }),
            Some(SUBSCRIBE),
        )
    }

    /// Subscribes to the account's position updates.
    ///
    /// # Errors
    ///
    /// As [`subscribe_touchline`](Self::subscribe_touchline).
    pub fn subscribe_positions(&self) -> Result<(), Error> {
        let stream = self.stream();
        self.hop(
            Box::pin(async move { stream.subscribe_positions().await }),
            Some(SUBSCRIBE),
        )
    }

    /// Unsubscribes from the position updates.
    ///
    /// # Errors
    ///
    /// As [`subscribe_touchline`](Self::subscribe_touchline).
    pub fn unsubscribe_positions(&self) -> Result<(), Error> {
        let stream = self.stream();
        self.hop(
            Box::pin(async move { stream.unsubscribe_positions().await }),
            Some(SUBSCRIBE),
        )
    }

    // ---- state ----

    /// The stream's state (contract §9.6).
    pub fn state(&self) -> StreamState {
        self.inner.stream.state()
    }

    /// The number of successful reconnects.
    pub fn reconnect_count(&self) -> u64 {
        self.inner.stream.reconnect_count()
    }

    /// The number of heartbeat acknowledgements received over all connections.
    pub fn heartbeat_acks(&self) -> u64 {
        self.inner.stream.heartbeat_acks()
    }

    /// A copy of the latest merged fields of one instrument; see [`AsyncTradeSmartStream::snapshot`].
    ///
    /// # Errors
    ///
    /// `Error::RequestValidation` for an invalid key.
    pub fn snapshot(&self, key: &ScripKey) -> Result<Option<Vec<(String, String)>>, Error> {
        self.inner.stream.snapshot(key)
    }

    /// The stream's messages as a blocking iterator, in arrival order, each after its handlers; see [`Messages`] and
    /// [`AsyncTradeSmartStream::messages`]. One taker at a time; inside a handler it yields one `Error::TradeSmart` and
    /// ends (it would wait for itself). With handlers and a taker both, about twice `stream_backlog_limit` messages
    /// can wait in all (one queue for the handlers, one for the taker).
    pub fn messages(&self) -> Messages {
        let link = Arc::clone(&self.inner.link);
        if link.on_dispatch_thread() {
            return Messages {
                stream: MessageStream::refused(Error::tradesmart(
                    "messages() cannot be taken inside a stream handler",
                )),
                link,
                guard: false,
            };
        }
        Messages {
            stream: self.inner.stream.messages(),
            link,
            guard: true,
        }
    }
}

impl fmt::Debug for TradeSmartStream {
    /// The client id, the environment and the state only, never the token.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TradeSmartStream")
            .field("client_id", &self.client_id())
            .field("environment", &format_args!("{}", self.environment()))
            .field("state", &format_args!("{}", self.state().as_str()))
            .finish()
    }
}

/// The messages of a [`TradeSmartStream`], from [`messages`](TradeSmartStream::messages), as a blocking iterator:
/// each `Ok` in arrival order, after its handlers; when the stream has ended, the messages already received, then the
/// terminal error (when one ended the stream) as the last item, then `None`.
///
/// `next()` blocks the calling thread until a message arrives or the stream ends. The backlog limit and merge rule of
/// [`AsyncTradeSmartStream::messages`] apply: a slow or idle taker never holds up the reading of the connection.
/// Dropping it leaves the messages waiting for the next one. Reading it inside one of the stream's handlers yields one
/// `Error::TradeSmart` and ends (it would wait for itself).
pub struct Messages {
    stream: MessageStream,
    link: Arc<Link>,
    /// Refuse reading on the stream's dispatcher thread.
    guard: bool,
}

impl Iterator for Messages {
    type Item = Result<StreamMessage, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.guard && self.link.on_dispatch_thread() {
            self.guard = false;
            self.stream = MessageStream::refused(Error::tradesmart(
                "messages() cannot be read inside a stream handler",
            ));
        }
        wait_on_this_thread(self.stream.next())
    }
}

impl fmt::Debug for Messages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Messages").field(&self.stream).finish()
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod hop_tests {
    //! A hop's reply slot: a call dropped before its first poll still answers its caller, and a late
    //! result's clean-up runs as a task of its own that the hop's abort cannot cut short.

    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use futures_util::future::BoxFuture;

    use super::{Orphan, Reply, ReplyState, STOPPED_BEFORE, call_op, lock, wait_reply};
    use crate::error::Error;

    /// `wait_reply` on its own thread, failing (never hanging) after 5 s.
    fn wait_bounded(reply: Arc<Reply<u32>>) -> Result<u32, Error> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(wait_reply(&reply, None, None, false));
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the caller of a call dropped before its first poll waits forever")
    }

    #[test]
    fn a_call_dropped_before_its_first_poll_answers_stream_stopped() {
        let reply = Arc::new(Reply::<u32>::default());
        let op = call_op(
            Box::pin(std::future::pending::<Result<u32, Error>>()),
            Arc::clone(&reply),
            None,
        );
        drop(op);
        assert!(matches!(*lock(&reply.state), ReplyState::Dropped));
        let err = wait_bounded(reply).unwrap_err();
        assert_eq!(err.to_string(), STOPPED_BEFORE);
        assert_eq!(err.contract_name(), "TradeSmartError");
    }

    #[test]
    fn a_late_result_is_cleaned_up_even_when_the_hop_aborts_its_call() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let reply = Arc::new(Reply::<u32>::default());
        // The caller already gave up: the result is late.
        *lock(&reply.state) = ReplyState::GaveUp;
        let started = Arc::new(tokio::sync::Notify::new());
        let finished = Arc::new(AtomicBool::new(false));
        let (s, f) = (Arc::clone(&started), Arc::clone(&finished));
        let orphan: Orphan<u32> = Box::new(move |_value| {
            Box::pin(async move {
                s.notify_one();
                tokio::time::sleep(Duration::from_millis(200)).await;
                f.store(true, Ordering::SeqCst);
            }) as BoxFuture<'static, ()>
        });
        let op = call_op(Box::pin(async { Ok(7u32) }), reply, Some(orphan));
        rt.block_on(async {
            let task = tokio::spawn(op);
            started.notified().await;
            // The hop's timeout aborts its call: the clean-up already begun must finish all the same.
            task.abort();
            tokio::time::sleep(Duration::from_millis(600)).await;
        });
        assert!(
            finished.load(Ordering::SeqCst),
            "the abort cut the clean-up short"
        );
    }
}
