//! The private tokio runtime of the blocking client and streams: a multi-thread runtime with one worker,
//! thread name `tradesmart-rt`. A blocking call hands its future to that runtime and waits on a one-shot reply (a
//! channel hop, never a `block_on` on the caller's thread), so it works from any thread, also from inside an async task
//! (where it blocks that task's worker) and from a blocking stream handler.
//!
//! **Owners.** A runtime counts its open owners: the client (all its clones together) and each stream built on it.
//! [`release`](BlockingRuntime::release) by the last one drains the calls still running (bounded), shuts the runtime
//! down and joins its threads; [`release_background`](BlockingRuntime::release_background) (a `Drop`) only signals the
//! shutdown, which is legal in any context and never waits.
//!
//! **After the shutdown** a call still runs to completion, on a short-lived thread with its own current-thread runtime,
//! so it answers exactly as the closed async client does (`Error::Configuration`, nothing sent, an order logs
//! `not_sent`).

use std::borrow::Cow;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::Duration;

use futures_util::FutureExt;
use tokio::runtime::{Builder, Handle, Runtime};
use tokio::task::AbortHandle;

use crate::client::outcome::{CancelWatch, watched};
use crate::client::{GEN_ACS_TOK, RequestOptions, session_error};
use crate::core::request_names::canonical_request_name;
use crate::core::success_words::{check_hint, success_rule};
use crate::error::{Error, OrderStatusUnknownError};
use crate::log::{SafeText, ts_error};
use crate::net::failure::CLOSED_MESSAGE;

/// The name of the runtime's threads (its worker and its blocking pool).
pub(crate) const RUNTIME_THREAD: &str = "tradesmart-rt";
/// How long the last owner's `release` waits for the calls still running before the shutdown cancels them.
const DRAIN: Duration = Duration::from_secs(2);
/// How long the shutdown waits for the runtime's threads (a file read on the blocking pool cannot be cancelled).
const SHUTDOWN: Duration = Duration::from_secs(5);

/// The runtime of one blocking client (shared with the streams built from it).
pub(crate) struct BlockingRuntime {
    state: Mutex<State>,
    drained: Condvar,
}

struct State {
    runtime: Option<Runtime>,
    /// `None` once the shutdown began: later calls run on a thread of their own.
    handle: Option<Handle>,
    /// Calls handed to the runtime and not yet finished.
    in_flight: usize,
    /// Open owners.
    users: usize,
}

impl BlockingRuntime {
    /// A new runtime with one owner.
    ///
    /// # Errors
    ///
    /// `Error::Configuration` when the runtime's thread cannot be started.
    pub(crate) fn new() -> Result<Arc<Self>, Error> {
        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name(RUNTIME_THREAD)
            .enable_all()
            .build()
            .map_err(|_| {
                Error::configuration("the blocking client's runtime could not be started")
            })?;
        let handle = runtime.handle().clone();
        Ok(Arc::new(Self {
            state: Mutex::new(State {
                runtime: Some(runtime),
                handle: Some(handle),
                in_flight: 0,
                users: 1,
            }),
            drained: Condvar::new(),
        }))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The calls handed to the runtime and not yet finished (tests).
    #[cfg(test)]
    pub(crate) fn in_flight(&self) -> usize {
        self.lock().in_flight
    }

    /// Adds an owner; `false` once the runtime is shutting down (the caller then needs a runtime of its own).
    pub(crate) fn acquire(&self) -> bool {
        let mut state = self.lock();
        if state.handle.is_none() {
            return false;
        }
        state.users = state.users.saturating_add(1);
        true
    }

    /// Runs `fut` on the runtime and waits for its result (the channel hop). A reply that never comes
    /// (the task panicked, or the shutdown cancelled it) is answered by `lost`, except a cancellation before the call
    /// handed its request off (watched through [`CancelWatch`]): nothing was sent, so that is the closed client's
    /// `Error::Configuration`.
    ///
    /// # Errors
    ///
    /// `fut`'s error, or `lost`'s.
    pub(crate) fn run<F, T>(self: &Arc<Self>, fut: F, lost: Lost) -> Result<T, Error>
    where
        F: Future<Output = Result<T, Error>> + Send + 'static,
        T: Send + 'static,
    {
        let (tx, rx) = mpsc::sync_channel(1);
        // The call reports its hand-off here, so a cancellation before it is told apart from one after it.
        let watch = Arc::new(CancelWatch::default());
        let fut = watched(Arc::clone(&watch), fut);
        self.submit(async move {
            // A panic is told apart from a cancellation (which sends nothing).
            let reply = AssertUnwindSafe(fut).catch_unwind().await.map_err(|_| ());
            // The caller waits for this answer; it is gone only if the caller's thread is.
            let _ = tx.send(reply);
        });
        match rx.recv() {
            Ok(Ok(result)) => result,
            Ok(Err(())) => Err(lost.error(true)),
            // Cancelled before its request was handed off: nothing was sent (the call logged `not_sent`).
            Err(_) if !watch.handed_off() => Err(Error::configuration(CLOSED_MESSAGE)),
            Err(_) => Err(lost.error(false)),
        }
    }

    /// Hands `fut` to the runtime (counted as in flight until it ends or is dropped) and returns its abort handle; once
    /// the runtime is shutting down, runs it to completion on a thread of its own and returns `None`.
    pub(crate) fn submit<F>(self: &Arc<Self>, fut: F) -> Option<AbortHandle>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let handle = {
            let mut state = self.lock();
            match &state.handle {
                Some(handle) => {
                    let handle = handle.clone();
                    state.in_flight = state.in_flight.saturating_add(1);
                    handle
                }
                None => {
                    drop(state);
                    run_on_own_thread(fut);
                    return None;
                }
            }
        };
        let flight = Flight(Arc::clone(self));
        let task = handle.spawn(async move {
            let _flight = flight;
            fut.await;
        });
        Some(task.abort_handle())
    }

    /// An owner closes: the last one drains the calls still running (at most [`DRAIN`]), shuts the runtime down and
    /// joins its threads (at most [`SHUTDOWN`]). Safe from any thread, also inside an async task (the shutdown runs on a
    /// helper thread, where blocking is allowed).
    pub(crate) fn release(&self) {
        let runtime = {
            let mut state = self.lock();
            state.users = state.users.saturating_sub(1);
            if state.users > 0 {
                return;
            }
            state.handle = None;
            let (mut state, _) = self
                .drained
                .wait_timeout_while(state, DRAIN, |s| s.in_flight > 0)
                .unwrap_or_else(PoisonError::into_inner);
            state.runtime.take()
        };
        if let Some(runtime) = runtime {
            shut_down_and_join(runtime);
        }
    }

    /// An owner is dropped without closing: the last one signals the shutdown and returns at once (legal in any
    /// context; the runtime's threads end on their own).
    pub(crate) fn release_background(&self) {
        let runtime = {
            let mut state = self.lock();
            state.users = state.users.saturating_sub(1);
            if state.users > 0 {
                return;
            }
            state.handle = None;
            state.runtime.take()
        };
        if let Some(runtime) = runtime {
            runtime.shutdown_background();
        }
    }
}

/// What a blocking call answers when its reply never comes: its task panicked (an SDK bug) or the shutdown cancelled it.
/// "Client is closed" promises that nothing was sent (contract §2.2), so a write answers it only when it knows that.
pub(crate) enum Lost {
    /// A read, named by its method: a panic is `Error::TradeSmart` (an internal SDK error), a cancellation the closed
    /// client's `Error::Configuration`.
    Read(&'static str),
    /// A state-changing call to the endpoint: a panic, or a cancellation after the request was handed off, is
    /// `Error::OrderStatusUnknown` (the request may have been sent; check `orders()`, or `pending_gtts()` for GTT and
    /// OCO writes); a cancellation before the hand-off is the closed client's `Error::Configuration`.
    Write(Cow<'static, str>),
    /// `generate_session`: as `Write`, then the login's own rule (`Error::Authentication`: the code is single-use).
    Session,
}

impl Lost {
    /// The `Lost` of a `request()` call: a write when its canonical name, `options` or its own success words make it
    /// state-changing (as the engine decides), else a read.
    pub(crate) fn of_request(endpoint: &str, options: &RequestOptions) -> Self {
        match canonical_request_name(endpoint) {
            Ok(name)
                if name.state_changing
                    || options.state_changing
                    || success_rule(name.endpoint).own_words() =>
            {
                Self::Write(Cow::Owned(name.endpoint.to_owned()))
            }
            _ => Self::Read("request"),
        }
    }

    /// The error of a lost reply (`panicked`: the task panicked, else it was cancelled).
    fn error(&self, panicked: bool) -> Error {
        let name = match self {
            Self::Read(name) => name,
            Self::Write(endpoint) => endpoint.as_ref(),
            Self::Session => GEN_ACS_TOK,
        };
        if panicked {
            ts_error!(
                T_ROOT,
                SafeText::owned(format!("{name}: internal SDK error in a blocking call"))
            );
        }
        let unknown = |endpoint: &str| {
            let what = if panicked {
                "internal SDK error while the call was running"
            } else {
                "the client was closed while the call was running"
            };
            Error::order_status_unknown(OrderStatusUnknownError::new(
                endpoint,
                &format!(
                    "{endpoint}: {what}; the request may have been executed, check {} before retrying",
                    check_hint(endpoint)
                ),
                None,
                None,
            ))
        };
        match self {
            Self::Read(name) if panicked => Error::tradesmart(&format!(
                "{name}: internal SDK error while the call was running; please report it"
            )),
            Self::Read(_) => Error::configuration(CLOSED_MESSAGE),
            Self::Write(endpoint) => unknown(endpoint),
            Self::Session => session_error(unknown(GEN_ACS_TOK), ""),
        }
    }
}

impl Drop for BlockingRuntime {
    /// A safety net: a runtime no owner released (every path releases it) is signalled to stop, without waiting.
    fn drop(&mut self) {
        let runtime = self
            .state
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .runtime
            .take();
        if let Some(runtime) = runtime {
            runtime.shutdown_background();
        }
    }
}

/// Marks one call as finished when dropped (ended or cancelled).
struct Flight(Arc<BlockingRuntime>);

impl Drop for Flight {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.in_flight = state.in_flight.saturating_sub(1);
        if state.in_flight == 0 {
            self.0.drained.notify_all();
        }
    }
}

/// Shuts `runtime` down on a helper thread and joins it (dropping a runtime inside an async context would panic);
/// without a helper thread, signals the shutdown only.
fn shut_down_and_join(runtime: Runtime) {
    let (tx, rx) = mpsc::channel::<Runtime>();
    let helper = thread::Builder::new()
        .name("tradesmart-shutdown".to_owned())
        .spawn(move || {
            if let Ok(runtime) = rx.recv() {
                runtime.shutdown_timeout(SHUTDOWN);
            }
        });
    match helper {
        Ok(helper) => match tx.send(runtime) {
            Ok(()) => {
                let _ = helper.join();
            }
            Err(mpsc::SendError(runtime)) => runtime.shutdown_background(),
        },
        Err(_) => runtime.shutdown_background(),
    }
}

/// Runs `fut` to completion on a new thread with its own current-thread runtime and joins it (the calls made after the
/// shutdown). Should the thread or runtime not start, `fut` is dropped unpolled.
fn run_on_own_thread<F>(fut: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    let worker = thread::Builder::new()
        .name("tradesmart-closed".to_owned())
        .spawn(move || {
            if let Ok(runtime) = Builder::new_current_thread().enable_all().build() {
                runtime.block_on(fut);
            }
        });
    if let Ok(worker) = worker {
        let _ = worker.join();
    }
}

/// Wakes a parked thread.
struct ThreadWaker(Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Polls `fut` on the calling thread, parking it between wake-ups, for futures that need no tokio context (a stream's
/// `messages()` queue).
pub(crate) fn wait_on_this_thread<F: Future>(fut: F) -> F::Output {
    let mut fut = std::pin::pin!(fut);
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
            return out;
        }
        thread::park();
    }
}
