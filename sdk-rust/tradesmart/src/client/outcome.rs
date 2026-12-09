//! The order outcome log (contract §5.6), target `tradesmart.orders`: one INFO line per call to an order endpoint,
//! `<Endpoint> <word> order_id=<id> in <ms> ms` (`al_id=<id>` for the GTT and OCO writes), and one WARNING for an
//! unknown outcome. Only the endpoint, the word, the id and the time are logged: never a payload, price, symbol or
//! token.
//!
//! | Word | When |
//! |---|---|
//! | `accepted` | the call returned |
//! | `unknown` | an `Error::OrderStatusUnknown` (WARNING `<Endpoint>: order status unknown; check <read> before acting`), or the call dropped after its request was handed off ([`OutcomeGuard`]; WARNING `<Endpoint>: outcome unknown - check <read>`) |
//! | `rejected` | any other error after the request was sent |
//! | `not_sent` | any other error before (closed client, no or expired token, client rate limit, connect-phase failure, a request that could not be built) |
//!
//! A call dropped before its request was handed off logs nothing, except a blocking call cut by `close()`, which logs
//! `not_sent` ([`CancelWatch`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::time::Instant;

use crate::core::success_words::{ALERT_ID_FIELD, check_hint, success_rule};
use crate::error::Error;
use crate::log::{SafeText, ts_info, ts_warn};
use crate::payload::{Payload, Value};

/// The order endpoints, by canonical name: the order writes and the GTT, OCO and iceberg writes (not `GenAcsTok`).
const ORDER_ENDPOINTS: [&str; 14] = [
    "PlaceOrder",
    "PlaceMultiOrder",
    "ModifyOrder",
    "CancelOrder",
    "ExitSNOOrder",
    "PlaceGTTOrder",
    "ModifyGTTOrder",
    "CancelGTTOrder",
    "PlaceOCOOrder",
    "ModifyOCOOrder",
    "CancelOCOOrder",
    "PlaceIceBergOrder",
    "ModifyIceBergOrder",
    "CancelIceBergOrder",
];

/// Whether `endpoint` (a canonical name) gets an outcome line.
pub(crate) fn is_order_endpoint(endpoint: &str) -> bool {
    ORDER_ENDPOINTS.contains(&endpoint)
}

/// The id key of the line: `al_id` for the GTT and OCO writes, else `order_id`.
fn id_key(endpoint: &str) -> &'static str {
    if is_alert_write(endpoint) {
        ALERT_ID_FIELD
    } else {
        "order_id"
    }
}

fn is_alert_write(endpoint: &str) -> bool {
    success_rule(endpoint).ack_field == Some(ALERT_ID_FIELD)
}

/// The payload's id of an order call: its `norenordno` (`al_id` for the GTT and OCO writes) when that is non-empty
/// text.
pub(crate) fn payload_id(endpoint: &str, payload: &Payload) -> Option<String> {
    let key = if is_alert_write(endpoint) {
        ALERT_ID_FIELD
    } else {
        "norenordno"
    };
    match payload.get(key) {
        Some(Value::Text(id)) if !id.is_empty() => Some(id.clone()),
        _ => None,
    }
}

/// `d` in whole milliseconds, rounded half up.
fn millis(d: Duration) -> u128 {
    (d.as_micros() + 500) / 1000
}

/// One INFO line.
fn line(endpoint: &str, word: &str, id: Option<&str>, elapsed: Duration) {
    ts_info!(
        T_ORDERS,
        SafeText::owned(format!(
            "{endpoint} {word} {}={} in {} ms",
            id_key(endpoint),
            id.unwrap_or("-"),
            millis(elapsed)
        ))
    );
}

/// Logs the outcome of an order call to `endpoint` that ended with `result` (contract §5.6). `ack` is the
/// acknowledged id of a success (trimmed; a blank one falls back to `payload_id`), `sent` whether the request may
/// have reached the server, `started` the start of the call.
pub(crate) fn log_outcome<T>(
    endpoint: &str,
    result: &Result<T, Error>,
    ack: Option<String>,
    payload_id: Option<&str>,
    sent: bool,
    started: Instant,
) {
    let elapsed = started.elapsed();
    match result {
        Ok(_) => {
            let ack = ack
                .map(|id| id.trim().to_owned())
                .filter(|id| !id.is_empty());
            line(endpoint, "accepted", ack.as_deref().or(payload_id), elapsed);
        }
        Err(Error::OrderStatusUnknown(_)) => {
            line(endpoint, "unknown", payload_id, elapsed);
            ts_warn!(
                T_ORDERS,
                SafeText::owned(format!(
                    "{endpoint}: order status unknown; check {} before acting",
                    check_hint(endpoint)
                ))
            );
        }
        Err(_) if sent => line(endpoint, "rejected", payload_id, elapsed),
        Err(_) => line(endpoint, "not_sent", payload_id, elapsed),
    }
}

/// What a cancelled call left behind, for the blocking client: whether its request was handed off. The blocking
/// client runs each state-changing call [`watched`]; when the call is cancelled (its client closed while it ran), the
/// watch tells "nothing was sent" (the closed client's error, and the call logged `not_sent`) from "may have been
/// sent" (`Error::OrderStatusUnknown`, and the call logged `unknown`).
#[derive(Debug, Default)]
pub(crate) struct CancelWatch {
    handed_off: AtomicBool,
}

impl CancelWatch {
    /// Whether the call's request was handed off (it may have reached the server).
    pub(crate) fn handed_off(&self) -> bool {
        self.handed_off.load(Ordering::SeqCst)
    }
}

tokio::task_local! {
    /// The watch of the call running in this task, if the blocking client set one.
    static WATCH: Arc<CancelWatch>;
}

/// Runs `fut` (one client call) under `watch`: the call's [`OutcomeGuard`] reports its hand-off there, and a call
/// cancelled before the hand-off logs `not_sent`.
#[cfg_attr(
    not(feature = "blocking"),
    allow(dead_code, reason = "only the blocking client watches its calls")
)]
pub(crate) fn watched<F: std::future::Future>(
    watch: Arc<CancelWatch>,
    fut: F,
) -> impl std::future::Future<Output = F::Output> {
    WATCH.scope(watch, fut)
}

/// Logs the line of an order call that ends without returning: `unknown` with the interruption WARNING when it is
/// dropped after its request was handed off and before the send returned; `not_sent` when a [`watched`] call (the
/// blocking client's, whose caller gets the closed client's error) is cancelled before that. Created at the start of
/// a call; the engine arms it at each send ([`OutcomeGuard::hand_off_hook`]), disarms it whenever the send returns
/// ([`OutcomeGuard::disarm`]) and marks it finished once the outcome line is logged ([`OutcomeGuard::finish`]). An
/// unwatched call dropped before the hand-off (validation, the rate-limit wait, the pool wait, the connect) logs
/// nothing: its caller dropped it and gets no answer.
pub(crate) struct OutcomeGuard {
    /// The endpoint (canonical name); `None` for a call that is not an order (never logs).
    endpoint: Option<String>,
    /// The payload's id.
    id: Option<String>,
    /// Set by the hand-off hook, from inside the transport.
    handed_off: Arc<AtomicBool>,
    /// The send returned (or none is under way): a drop logs no `unknown` line.
    done: bool,
    /// The call logged its outcome line: a drop logs nothing.
    finished: bool,
    /// When the call started (the `not_sent` drop line is timed from it).
    started: Instant,
    /// When the current send started (the `unknown` drop line is timed from it).
    send_started: Instant,
    /// The blocking client's watch of this call, if any.
    watch: Option<Arc<CancelWatch>>,
}

impl OutcomeGuard {
    /// A guard for a call to `endpoint`; it logs only when `logged` (an order endpoint).
    pub(crate) fn new(endpoint: &str, logged: bool, id: Option<String>) -> Self {
        let now = Instant::now();
        Self {
            endpoint: logged.then(|| endpoint.to_owned()),
            id,
            handed_off: Arc::new(AtomicBool::new(false)),
            done: true,
            finished: false,
            started: now,
            send_started: now,
            watch: WATCH.try_with(Arc::clone).ok(),
        }
    }

    /// Arms the guard for one send and returns the hand-off hook to give the transport.
    pub(crate) fn hand_off_hook(&mut self) -> Box<dyn FnOnce() + Send> {
        self.handed_off.store(false, Ordering::SeqCst);
        self.done = false;
        self.send_started = Instant::now();
        let flag = self.handed_off.clone();
        let watch = self.watch.clone();
        Box::new(move || {
            flag.store(true, Ordering::SeqCst);
            if let Some(watch) = watch {
                watch.handed_off.store(true, Ordering::SeqCst);
            }
        })
    }

    /// The send returned: its result decides from here on.
    pub(crate) fn disarm(&mut self) {
        self.done = true;
    }

    /// The call ended and logs its own outcome line.
    pub(crate) fn finish(&mut self) {
        self.done = true;
        self.finished = true;
    }
}

impl Drop for OutcomeGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let Some(endpoint) = self.endpoint.as_deref() else {
            return;
        };
        if !self.done && self.handed_off.load(Ordering::SeqCst) {
            line(
                endpoint,
                "unknown",
                self.id.as_deref(),
                self.send_started.elapsed(),
            );
            ts_warn!(
                T_ORDERS,
                SafeText::owned(format!(
                    "{endpoint}: outcome unknown - check {}",
                    check_hint(endpoint)
                ))
            );
        } else if self.watch.as_ref().is_some_and(|w| !w.handed_off()) {
            line(
                endpoint,
                "not_sent",
                self.id.as_deref(),
                self.started.elapsed(),
            );
        }
    }
}
