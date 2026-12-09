//! Delivery (contract §9.7, §9.8): the engine's [`Sink`], which only enqueues, and the dispatcher
//! task, which awaits the handlers one at a time in arrival order and then hands each message on to `messages()`.
//!
//! **Queues.** The dispatch queue holds the messages for the handlers (only when a message handler is set) and the
//! control entries (state changes, connect, reconnect, disconnect, the terminal error). The `messages()` queue holds
//! the messages for the taker once one was taken: fed by the dispatcher after the handlers when a message handler is
//! set, else straight by the sink (no dispatcher hop on the tick-to-order path). Both are [`Backlog`]s: bounded by the
//! merge rule, never blocking the reader.
//!
//! **Locks.** The sink runs under the engine's lock and takes only a queue's own lock (or the small sink state), each
//! released before the next is taken; nothing here calls the engine while holding one of them, and the dispatcher holds
//! none while a handler runs, so handlers may subscribe, stop or place orders freely (no ABBA with the reader).
//!
//! **Panics.** Every handler future is polled inside `catch_unwind`: a panic is logged at ERROR (the handler's name
//! only, never the panic's text) and passed to `on_error` (a panic in `on_error` or `on_state_change` is only logged).
//!
//! **Stop.** Once a stop is requested no message handler starts (the skipped messages are counted and logged once at
//! the end: DEBUG after `stop()`, one WARNING after `close()`); the control handlers still run. A dispatcher still
//! inside a handler when the stopper gives up on it is aborted: the running handler's future is dropped, and the
//! message in flight and those waiting still reach `messages()` ([`Delivery::abandon`]).

use std::convert::Infallible;
use std::future::{Future, poll_fn};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

use futures_util::FutureExt;
use tokio::sync::watch;
use tokio::task::{AbortHandle, Id};

use super::backlog::{Backlog, Item};
use super::engine::{Sink, StreamEvent};
use super::live_chain::{ChainCore, ChainHub, Updating};
use super::message_gen::StreamMessage;
use super::options::Handlers;
use crate::error::Error;
use crate::log::{SafeText, ts_debug, ts_error, ts_warn};
use crate::models::StreamState;

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One event for the handlers besides a message.
pub(crate) enum Control {
    /// Runs `on_state_change`.
    State(StreamState),
    /// Runs `on_connect`.
    Connect,
    /// Runs `on_reconnect`.
    Reconnect,
    /// Runs `on_disconnect`.
    Disconnect,
    /// Passes the terminal error to `on_error`.
    Error(Error),
    /// Runs a live option chain's `on_update` for its waiting rows (one entry per chain while any wait).
    Chain(Arc<ChainCore>),
}

/// How the stop was asked for: it decides how the skipped messages are logged.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum StopKind {
    /// `stop()`: one DEBUG line.
    Stop,
    /// `close()`: one WARNING.
    Close,
}

/// A backlog with its end and the waker of its one consumer.
struct QueueState<C> {
    backlog: Backlog<C>,
    ended: bool,
    waker: Option<Waker>,
}

/// A [`Backlog`] behind its own lock, for one producer side and one consumer.
pub(crate) struct Queue<C> {
    state: Mutex<QueueState<C>>,
}

impl<C> Queue<C> {
    fn new(limit: usize) -> Self {
        Self {
            state: Mutex::new(QueueState {
                backlog: Backlog::new(limit),
                ended: false,
                waker: None,
            }),
        }
    }

    /// Changes the queue unless it has ended, then wakes the consumer (outside the lock).
    fn change(&self, f: impl FnOnce(&mut Backlog<C>)) {
        let waker = {
            let mut state = lock(&self.state);
            if state.ended {
                return;
            }
            f(&mut state.backlog);
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn put(&self, msg: StreamMessage) {
        self.change(|b| b.put(msg));
    }

    fn put_control(&self, control: C) {
        self.change(|b| b.put_control(control));
    }

    /// No more entries will come: once the rest is taken, the consumer sees the end.
    fn end(&self) {
        let waker = {
            let mut state = lock(&self.state);
            state.ended = true;
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// The next entry (`Some`), the end (`None`), or `Pending` with the waker kept.
    fn poll_pop(&self, cx: &mut Context<'_>) -> Poll<Option<Item<C>>> {
        let mut state = lock(&self.state);
        if let Some(item) = state.backlog.pop() {
            return Poll::Ready(Some(item));
        }
        if state.ended {
            return Poll::Ready(None);
        }
        state.waker = Some(cx.waker().clone());
        Poll::Pending
    }

    /// Ends the queue and takes everything still waiting, in order.
    fn end_and_drain(&self) -> Vec<Item<C>> {
        let mut state = lock(&self.state);
        state.ended = true;
        state.waker = None;
        std::iter::from_fn(|| state.backlog.pop()).collect()
    }

    /// The number of waiting entries and the merge count.
    #[cfg(test)]
    pub(crate) fn stats(&self) -> (usize, u64) {
        let state = lock(&self.state);
        (state.backlog.len(), state.backlog.merged())
    }
}

/// The state only the sink touches (always under the engine's lock).
#[derive(Default)]
struct SinkState {
    was_connected: bool,
    connected_before: bool,
}

/// The messages that never reached the message handlers because the stream was stopped.
#[derive(Default)]
struct Skipped {
    messages: u64,
    updates: u64,
    logged: bool,
}

/// What the stream, its sink, its dispatcher and its `messages()` taker share.
pub(crate) struct Delivery {
    /// A message handler is set: messages go to the dispatch queue.
    keep_messages: bool,
    queue: Queue<Control>,
    loop_queue: Queue<Infallible>,
    /// A `messages()` taker was taken once: messages are kept for it from then on.
    loop_active: AtomicBool,
    /// A taker is alive (one at a time).
    pub(crate) taken: AtomicBool,
    stop_requested: AtomicBool,
    stop_kind: Mutex<Option<StopKind>>,
    sink_state: Mutex<SinkState>,
    terminal: Mutex<Option<Error>>,
    in_flight: Mutex<Option<StreamMessage>>,
    skipped: Mutex<Skipped>,
    done: watch::Sender<bool>,
    dispatcher: Mutex<Option<(Id, AbortHandle)>>,
    aborted: AtomicBool,
    /// The stream's live option chains.
    pub(crate) chains: Arc<ChainHub>,
}

impl Delivery {
    pub(crate) fn new(limit: usize, keep_messages: bool) -> Self {
        Self {
            keep_messages,
            queue: Queue::new(limit),
            loop_queue: Queue::new(limit),
            loop_active: AtomicBool::new(false),
            taken: AtomicBool::new(false),
            stop_requested: AtomicBool::new(false),
            stop_kind: Mutex::new(None),
            sink_state: Mutex::new(SinkState::default()),
            terminal: Mutex::new(None),
            in_flight: Mutex::new(None),
            skipped: Mutex::new(Skipped::default()),
            done: watch::Sender::new(false),
            dispatcher: Mutex::new(None),
            aborted: AtomicBool::new(false),
            chains: Arc::default(),
        }
    }

    /// Whether messages go to the dispatcher (a message handler is set): a live chain is then notified after the
    /// client's handlers of a touchline message they also get.
    pub(crate) fn keeps_messages(&self) -> bool {
        self.keep_messages
    }

    /// Puts a live chain's entry in the dispatch queue (its rows wait for `on_update`); nothing once a stop was
    /// requested. Takes only the queue's lock.
    pub(crate) fn signal_chain(&self, core: Arc<ChainCore>) {
        if !self.stop_requested() {
            self.queue.put_control(Control::Chain(core));
        }
    }

    /// From now on no message handler starts; the first call's kind decides how the skips are logged.
    pub(crate) fn request_stop(&self, kind: StopKind) {
        lock(&self.stop_kind).get_or_insert(kind);
        self.stop_requested.store(true, Ordering::SeqCst);
    }

    pub(crate) fn stop_requested(&self) -> bool {
        self.stop_requested.load(Ordering::SeqCst)
    }

    /// Records the dispatcher task (for [`Delivery::on_dispatcher`] and the abort).
    pub(crate) fn set_dispatcher(&self, id: Id, abort: AbortHandle) {
        *lock(&self.dispatcher) = Some((id, abort));
    }

    /// Whether the caller runs on the dispatcher task (inside a handler).
    pub(crate) fn on_dispatcher(&self) -> bool {
        let current = tokio::task::try_id();
        current.is_some() && lock(&self.dispatcher).as_ref().map(|(id, _)| *id) == current
    }

    /// Aborts the dispatcher (dropping the handler it runs); `true` for the first call.
    pub(crate) fn abort_dispatcher(&self) -> bool {
        if self.aborted.swap(true, Ordering::SeqCst) {
            return false;
        }
        if let Some((_, abort)) = lock(&self.dispatcher).as_ref() {
            abort.abort();
        }
        true
    }

    /// A receiver of the end of delivery (every handler ran or was given up on; `messages()` has its end).
    pub(crate) fn done(&self) -> watch::Receiver<bool> {
        self.done.subscribe()
    }

    /// The terminal error that ended the stream, if one did.
    pub(crate) fn terminal(&self) -> Option<Error> {
        lock(&self.terminal).clone()
    }

    /// Starts keeping messages for a `messages()` taker.
    pub(crate) fn activate_loop(&self) {
        self.loop_active.store(true, Ordering::SeqCst);
    }

    fn loop_active(&self) -> bool {
        self.loop_active.load(Ordering::SeqCst)
    }

    /// The `messages()` queue's next entry for the taker.
    pub(crate) fn poll_loop(&self, cx: &mut Context<'_>) -> Poll<Option<StreamMessage>> {
        self.loop_queue.poll_pop(cx).map(|item| match item {
            Some(Item::Message(msg)) => Some(msg),
            Some(Item::Control(never)) => match never {},
            None => None,
        })
    }

    /// The waiting entries and merge count of the `messages()` queue (tests).
    #[cfg(test)]
    pub(crate) fn loop_stats(&self) -> (usize, u64) {
        self.loop_queue.stats()
    }

    /// Counts a message that never reaches the message handlers.
    fn count_skipped(&self, msg: &StreamMessage) {
        let mut skipped = lock(&self.skipped);
        skipped.messages += 1;
        if matches!(
            msg,
            StreamMessage::OrderUpdate(_) | StreamMessage::PositionUpdate(_)
        ) {
            skipped.updates += 1;
        }
    }

    /// Logs the skipped messages once: DEBUG after `stop()` (contract §9.8), one WARNING after `close()` (§9.7).
    fn log_skipped(&self) {
        let (messages, updates) = {
            let mut skipped = lock(&self.skipped);
            if skipped.logged || skipped.messages == 0 {
                return;
            }
            skipped.logged = true;
            (skipped.messages, skipped.updates)
        };
        if *lock(&self.stop_kind) == Some(StopKind::Close) {
            ts_warn!(
                T_STREAM,
                SafeText::owned(format!(
                    "Stream closed with {messages} undelivered messages for the handlers ({updates} order/position \
                     updates); they were discarded"
                ))
            );
        } else {
            ts_debug!(
                T_STREAM,
                SafeText::owned(format!(
                    "stream stopped: {messages} received messages were not delivered to the callbacks ({updates} \
                     order/position updates)"
                ))
            );
        }
    }

    /// Delivery has ended normally: every entry was handled.
    fn finish(&self) {
        self.loop_queue.end();
        self.log_skipped();
        self.done.send_replace(true);
    }

    /// Gives up on a dispatcher that was dropped inside a handler (aborted by a stopper, or its runtime shut down): no
    /// handler runs any more; the message in flight and those waiting still reach `messages()`, which then ends.
    fn abandon(&self) {
        // The message in flight had its handlers begun: it is passed on, not counted as skipped.
        let in_flight = lock(&self.in_flight).take();
        let waiting = self.queue.end_and_drain();
        let keep = self.loop_active();
        if let Some(msg) = in_flight.filter(|_| keep) {
            self.loop_queue.put(msg);
        }
        for item in waiting {
            if let Item::Message(msg) = item {
                self.count_skipped(&msg);
                if keep {
                    self.loop_queue.put(msg);
                }
            }
        }
        self.finish();
    }
}

impl Sink for Delivery {
    fn push(&self, msg: StreamMessage) {
        if self.keep_messages {
            self.queue.put(msg);
        } else if self.loop_active() {
            self.loop_queue.put(msg);
        }
    }

    fn event(&self, ev: StreamEvent) {
        match ev {
            StreamEvent::State(state) => {
                let (connect, reconnect, disconnect) = {
                    let mut sink = lock(&self.sink_state);
                    match state {
                        StreamState::Connected => {
                            sink.was_connected = true;
                            let again = sink.connected_before;
                            sink.connected_before = true;
                            (true, again, false)
                        }
                        StreamState::Reconnecting | StreamState::Closed if sink.was_connected => {
                            sink.was_connected = false; // one on_disconnect per disconnection
                            (false, false, true)
                        }
                        _ => (false, false, false),
                    }
                };
                self.queue.put_control(Control::State(state));
                if connect {
                    self.queue.put_control(Control::Connect);
                }
                if reconnect {
                    self.queue.put_control(Control::Reconnect);
                }
                if disconnect {
                    self.queue.put_control(Control::Disconnect);
                }
            }
            StreamEvent::Ended(error) => {
                // The stream's chains close with it, without sending anything (contract §9.9 "Close").
                self.chains.abandon_all();
                lock(&self.terminal).clone_from(&error);
                if let Some(error) = error {
                    self.queue.put_control(Control::Error(error));
                }
                self.queue.end();
                if !self.keep_messages {
                    self.loop_queue.end();
                }
            }
        }
    }
}

/// Runs [`Delivery::abandon`] when the dispatcher's future is dropped before it finished.
struct AbandonOnDrop(Option<Arc<Delivery>>);

impl Drop for AbandonOnDrop {
    fn drop(&mut self) {
        if let Some(delivery) = self.0.take() {
            delivery.abandon();
        }
    }
}

/// The dispatcher task: handles the dispatch queue's entries one at a time until it has ended and every entry was
/// handled. It owns the handlers, so they are dropped when it ends.
pub(crate) async fn dispatch(delivery: Arc<Delivery>, handlers: Handlers) {
    let mut guard = AbandonOnDrop(Some(Arc::clone(&delivery)));
    loop {
        let item = poll_fn(|cx| delivery.queue.poll_pop(cx)).await;
        match item {
            None => break,
            Some(Item::Control(Control::Chain(core))) => {
                run_chain(&delivery, &handlers, &core).await;
            }
            Some(Item::Control(control)) => run_control(&handlers, control).await,
            Some(Item::Message(msg)) => deliver(&delivery, &handlers, msg).await,
        }
    }
    guard.0 = None;
    drop(handlers);
    delivery.finish();
}

/// Runs the message handlers of one message (none once a stop was requested), then hands it to `messages()`.
async fn deliver(delivery: &Delivery, handlers: &Handlers, msg: StreamMessage) {
    let chain_key = if delivery.chains.is_empty() {
        None
    } else {
        touchline_key(&msg)
    };
    let typed = match &msg {
        StreamMessage::TouchlineAck(_) | StreamMessage::TouchlineFeed(_) => {
            handlers.on_touchline.as_ref().map(|h| ("on_touchline", h))
        }
        StreamMessage::DepthAck(_) | StreamMessage::DepthFeed(_) => {
            handlers.on_depth.as_ref().map(|h| ("on_depth", h))
        }
        StreamMessage::OrderUpdate(_) => handlers
            .on_order_update
            .as_ref()
            .map(|h| ("on_order_update", h)),
        StreamMessage::PositionAck(_) | StreamMessage::PositionUpdate(_) => {
            handlers.on_position.as_ref().map(|h| ("on_position", h))
        }
        _ => None,
    };
    // Whether some handler would receive it: only such a message counts as skipped after a stop.
    let matched = handlers.on_message.is_some() || typed.is_some();
    let calls = handlers
        .on_message
        .as_ref()
        .map(|h| ("on_message", h))
        .into_iter()
        .chain(typed);
    // The message waits here while its handlers run: should the dispatcher be dropped meanwhile, `abandon` passes it on.
    *lock(&delivery.in_flight) = Some(msg);
    let mut ran = false;
    for (name, handler) in calls {
        if delivery.stop_requested() {
            break;
        }
        let Some(copy) = lock(&delivery.in_flight).clone() else {
            return;
        };
        ran = true;
        let handler = Arc::clone(handler);
        if let Some(error) = call(name, async move { handler(copy).await }).await {
            report(handlers, error).await;
        }
    }
    // The live chains holding a touchline message's key, after the client's handlers (contract §9.9 "Updates").
    if let Some(key) = chain_key {
        notify_chains(delivery, handlers, &key).await;
    }
    let Some(msg) = lock(&delivery.in_flight).take() else {
        return;
    };
    if matched && !ran && delivery.stop_requested() {
        delivery.count_skipped(&msg);
    }
    if delivery.loop_active() {
        delivery.loop_queue.put(msg);
    }
}

/// The `e|tk` key of a touchline message (`tk`, `tf`), else `None`.
fn touchline_key(msg: &StreamMessage) -> Option<String> {
    let (exchange, token) = match msg {
        StreamMessage::TouchlineAck(m) => (m.exchange.as_deref(), m.token.as_deref()),
        StreamMessage::TouchlineFeed(m) => (m.exchange.as_deref(), m.token.as_deref()),
        _ => return None,
    };
    Some(format!("{}|{}", exchange?, token?))
}

/// Runs `on_update` of the chains holding `key` after the client's handlers got its message; none once a stop was
/// requested.
async fn notify_chains(delivery: &Delivery, handlers: &Handlers, key: &str) {
    for core in delivery.chains.chains() {
        if delivery.stop_requested() {
            return;
        }
        if let Some(row) = core.notify_delivered(key) {
            run_update(handlers, &core, row).await;
        }
    }
}

/// Runs `on_update` of `core` for each of its waiting rows; none once a stop was requested.
async fn run_chain(delivery: &Delivery, handlers: &Handlers, core: &Arc<ChainCore>) {
    for row in core.take_pending() {
        if delivery.stop_requested() {
            return;
        }
        run_update(handlers, core, row).await;
    }
}

/// Awaits `core`'s `on_update` with `row`, unless the chain was closed meanwhile; a panic is logged and passed to
/// `on_error`.
async fn run_update(handlers: &Handlers, core: &Arc<ChainCore>, row: super::ChainRow) {
    // Counted as running before the closed check: a `close()` either stops the chain before the check (no call) or
    // sees this call counted and waits for it (contract §9.9 "Close" step 1: no `on_update` after `close()` returned).
    let _running = Updating::new(core);
    let Some((handler, chain)) = core.update_call() else {
        return;
    };
    if let Some(error) = call("on_update", async move { handler(chain, row).await }).await {
        report(handlers, error).await;
    }
}

/// One message's way from the reader to its handlers with nothing in between (the benchmark seam `__bench` and the
/// allocation budgets): the sink's push into the dispatch queue, the dispatcher's pop and [`deliver`] to the handlers,
/// all on the calling thread, polled once on a no-op waker. The task switch between the reader and the dispatcher
/// (tokio's scheduling) is not part of it.
#[cfg(any(test, tradesmart_bench))]
pub(crate) struct HandOff {
    delivery: Delivery,
    handlers: Handlers,
}

#[cfg(any(test, tradesmart_bench))]
impl HandOff {
    /// A delivery with `handlers` (at least one message handler, each finishing without waiting) and the default
    /// backlog limit; no `messages()` taker.
    pub(crate) fn new(handlers: Handlers) -> Self {
        let limit = crate::config::ClientConfig::default().stream_backlog_limit;
        Self {
            delivery: Delivery::new(limit, handlers.has_message_handlers()),
            handlers,
        }
    }

    /// Hands `msg` from the sink to its handlers; `false` when a handler did not finish in one poll or the message did
    /// not come back out of the queue.
    pub(crate) fn hand_off_one(&self, msg: StreamMessage) -> bool {
        self.delivery.push(msg);
        let mut cx = Context::from_waker(Waker::noop());
        let Poll::Ready(Some(Item::Message(msg))) = self.delivery.queue.poll_pop(&mut cx) else {
            return false;
        };
        let delivered = std::pin::pin!(deliver(&self.delivery, &self.handlers, msg));
        delivered.poll(&mut cx).is_ready()
    }
}

/// Runs the handler of one control entry; these run after a stop too.
async fn run_control(handlers: &Handlers, control: Control) {
    match control {
        Control::State(state) => {
            if let Some(h) = &handlers.on_state_change {
                let h = Arc::clone(h);
                // A panic here is only logged (contract §9.6).
                let _ = call("on_state_change", async move { h(state).await }).await;
            }
        }
        Control::Connect => run_event(handlers, "on_connect", handlers.on_connect.as_ref()).await,
        Control::Reconnect => {
            run_event(handlers, "on_reconnect", handlers.on_reconnect.as_ref()).await;
        }
        Control::Disconnect => {
            run_event(handlers, "on_disconnect", handlers.on_disconnect.as_ref()).await;
        }
        Control::Error(error) => report(handlers, error).await,
        // Handled by the dispatcher loop, which has the delivery.
        Control::Chain(_) => {}
    }
}

async fn run_event(
    handlers: &Handlers,
    name: &'static str,
    handler: Option<&super::options::EventHandler>,
) {
    if let Some(h) = handler {
        let h = Arc::clone(h);
        if let Some(error) = call(name, async move { h().await }).await {
            report(handlers, error).await;
        }
    }
}

/// Passes `error` to `on_error`; a panic there is only logged.
async fn report(handlers: &Handlers, error: Error) {
    if let Some(h) = &handlers.on_error {
        let h = Arc::clone(h);
        let _ = call("on_error", async move { h(error).await }).await;
    }
}

/// Awaits one handler's future with its panic caught: `Some` error (for `on_error`) after a panic, logged at ERROR
/// with the handler's name only. The handler itself is called inside the future, so a panic before its first await
/// is caught too.
async fn call(name: &str, fut: impl Future<Output = ()>) -> Option<Error> {
    let payload = AssertUnwindSafe(fut).catch_unwind().await.err()?;
    ts_error!(
        T_STREAM,
        SafeText::owned(format!("{name} handler panicked"))
    );
    let text = payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned());
    let message = match text {
        Some(text) => format!("{name} handler panicked: {text}"),
        None => format!("{name} handler panicked"),
    };
    Some(Error::tradesmart(&message))
}
