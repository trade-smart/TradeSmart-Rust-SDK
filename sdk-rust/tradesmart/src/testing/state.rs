//! The broker's state: what the test sets and what the strategy sends, behind one lock. No I/O.
//!
//! Every change is computed and checked first and applied last, so a refused change leaves the state as it was.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::ops::{Deref, DerefMut};
use std::str::FromStr;
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, MutexGuard, PoisonError};

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;

use super::drills::Drill;
use super::replies::{
    Fill, average_text, field, history_row, number, position_row, price_text, string, text,
    trade_row, whole,
};
use super::stream_routes::{order_update, position_update, quote_feed};
use super::ws::StreamHub;
use crate::core::redact::redact_object;
use crate::models::Product;
use crate::raw::{RawObject, RawValue};
use crate::time_input::IST;

/// How the offline broker books a new order.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaceMode {
    /// `OPEN` at once (`TRIGGER_PENDING` for a stop order): the default.
    #[default]
    Open,
    /// `PENDING` until [`OfflineBroker::accept`](super::OfflineBroker::accept).
    Pending,
    /// `REJECTED` at once, with the default reject message as the reason (the place itself is acknowledged).
    Reject,
}

/// An order the strategy sent, as the offline broker's order book holds it (a copy: changing it changes nothing in
/// the broker).
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfflineOrder {
    /// The order id (`norenordno`).
    pub id: String,
    /// The exchange code (`NSE`, ...).
    pub exchange: String,
    /// The trading symbol.
    pub symbol: String,
    /// `B` or `S`.
    pub side: String,
    /// The order quantity.
    pub quantity: i64,
    /// The limit price; `None` for a market order.
    pub price: Option<Decimal>,
    /// The trigger price; `None` when there is none.
    pub trigger_price: Option<Decimal>,
    /// The order type's wire code (`LMT`, `MKT`, `SL-LMT`, `SL-MKT`).
    pub order_type: String,
    /// The product's wire code (`C`, `I`, `M`, `H`, `B`, ...).
    pub product: String,
    /// One of `PENDING`, `OPEN`, `TRIGGER_PENDING`, `COMPLETE`, `CANCELED`, `REJECTED`.
    pub status: String,
    /// The quantity filled so far.
    pub filled_quantity: i64,
    /// The average fill price; `None` before a fill.
    pub average_price: Option<Decimal>,
    /// The rejection reason; `None` unless rejected.
    pub reject_reason: Option<String>,
    /// The request as received, secrets masked (`***`).
    pub payload: RawObject,
    /// The `SingleOrdHist` rows, newest first.
    pub history: Vec<RawObject>,
}

/// One REST call the offline broker received: the endpoint and its decoded `jData` payload, secrets masked (`***`).
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfflineRequest {
    /// The endpoint (`PlaceOrder`, ...).
    pub endpoint: String,
    /// The decoded payload, every secret masked.
    pub payload: RawObject,
}

/// A GTT or an OCO the broker holds.
#[derive(Debug, Clone)]
pub(crate) struct Alert {
    pub(crate) id: String,
    /// An OCO, not a GTT.
    pub(crate) oco: bool,
    /// A cancelled OCO (listed as triggered, `CANCELLED`).
    pub(crate) cancelled: bool,
    /// When an OCO was placed, or when a GTT fired.
    pub(crate) at: DateTime<Utc>,
    /// A GTT's fields (the masked payload without `uid` and `al_id`), or an OCO's top-level fields.
    pub(crate) fields: RawObject,
    /// An OCO's legs.
    pub(crate) first_leg: RawObject,
    pub(crate) second_leg: RawObject,
    /// An OCO's x and y trigger values.
    pub(crate) x: Decimal,
    pub(crate) y: Decimal,
}

/// The answer to a strategy's change: done (with the id to acknowledge) or refused with the `Not_Ok` text.
pub(crate) enum Outcome {
    Done(String),
    Refused(Cow<'static, str>),
}

impl Outcome {
    /// A refusal with `message` as the `Not_Ok` text, exactly.
    fn refused(message: impl Into<Cow<'static, str>>) -> Self {
        Self::Refused(message.into())
    }
}

/// An instrument's exchange and token.
pub(crate) type Key = (String, String);

const OPEN_STATES: [&str; 3] = ["PENDING", "OPEN", "TRIGGER_PENDING"];
const FILLABLE: [&str; 2] = ["OPEN", "TRIGGER_PENDING"];
/// The products `ExitSNOOrder` applies to: cover and bracket orders (documented).
const EXITABLE: [&str; 2] = ["H", "B"];
/// The documented required fields of `PlaceGTTOrder` / `ModifyGTTOrder` besides `uid`.
const GTT_REQUIRED: [&str; 12] = [
    "exch", "tsym", "ai_t", "d", "validity", "remarks", "trantype", "prctyp", "prd", "ret", "qty",
    "prc",
];
/// The required fields of `PlaceOCOOrder` / `ModifyOCOOrder` and of each leg.
const OCO_REQUIRED: [&str; 4] = ["exch", "tsym", "ai_t", "validity"];
const OCO_LEG_REQUIRED: [&str; 6] = ["trantype", "prctyp", "prd", "ret", "qty", "prc"];
const OCO_ALERT_TYPES: [&str; 2] = ["LMT_BOS_O", "LMT_SOB_O"];
/// The order fields a triggered GTT places (its order also gets `add_ord_id`).
const GTT_ORDER_FIELDS: [&str; 11] = [
    "exch", "tsym", "trantype", "prctyp", "prd", "ret", "qty", "prc", "trgprc", "dscqty", "remarks",
];

/// The broker's state: the account id and everything behind one lock.
pub(crate) struct State {
    pub(crate) client_id: String,
    /// The broker was closed (or dropped): no new client, and the in-memory clients fail as closed.
    pub(crate) closed: AtomicBool,
    /// The stream connections, which get the state's messages.
    pub(crate) hub: StreamHub,
    book: Mutex<Book>,
}

impl State {
    pub(crate) fn new(client_id: &str, now: DateTime<Utc>) -> Self {
        Self {
            client_id: client_id.to_owned(),
            closed: AtomicBool::new(false),
            hub: StreamHub::default(),
            book: Mutex::new(Book {
                client_id: client_id.to_owned(),
                day: now.with_timezone(&IST).format("%y%m%d").to_string(),
                default_reject_message: "RMS:Rejected by OfflineBroker".to_owned(),
                ..Book::default()
            }),
        }
    }

    /// The state, locked (a panic elsewhere never makes it unusable). Never held across an `.await`. When the guard
    /// is released, the stream messages the changes made are queued for the stream connections, still under the lock,
    /// so every connection gets them in the order the changes were made.
    pub(crate) fn lock(&self) -> BookGuard<'_> {
        BookGuard {
            book: self.book.lock().unwrap_or_else(PoisonError::into_inner),
            hub: &self.hub,
        }
    }
}

/// The locked state; see [`State::lock`].
pub(crate) struct BookGuard<'a> {
    book: MutexGuard<'a, Book>,
    hub: &'a StreamHub,
}

impl Deref for BookGuard<'_> {
    type Target = Book;

    fn deref(&self) -> &Book {
        &self.book
    }
}

impl DerefMut for BookGuard<'_> {
    fn deref_mut(&mut self) -> &mut Book {
        &mut self.book
    }
}

impl Drop for BookGuard<'_> {
    /// Queues the stream messages of the changes made under this lock (the mutex is released after this).
    fn drop(&mut self) {
        if !self.book.events.is_empty() {
            let events = std::mem::take(&mut self.book.events);
            self.hub.push(&events);
        }
    }
}

/// Everything the broker knows; the test drives it, the REST routes read and change it.
#[derive(Default)]
pub(crate) struct Book {
    pub(crate) client_id: String,
    pub(crate) default_place: PlaceMode,
    pub(crate) default_reject_message: String,
    pub(crate) orders: Vec<OfflineOrder>,
    pub(crate) requests: Vec<OfflineRequest>,
    pub(crate) trades: Vec<RawObject>,
    pub(crate) positions: Vec<RawObject>,
    /// The instruments, in the order they were first added.
    pub(crate) instruments: Vec<(Key, RawObject)>,
    pub(crate) quotes: HashMap<Key, Vec<(String, String)>>,
    pub(crate) candles: HashMap<Key, Vec<Vec<(String, String)>>>,
    pub(crate) funds: RawObject,
    pub(crate) holdings: Vec<RawObject>,
    pub(crate) user: RawObject,
    /// A fixed reply body per endpoint.
    pub(crate) replies: HashMap<String, Vec<u8>>,
    pub(crate) drills: HashMap<String, VecDeque<Drill>>,
    day: String,
    order_seq: u64,
    fill_seq: u64,
    alert_seq: u64,
    filled_value: HashMap<String, Decimal>,
    /// GTTs and OCOs, in placement order.
    pub(crate) pending: Vec<Alert>,
    /// Fired GTTs and cancelled OCOs.
    pub(crate) triggered: Vec<Alert>,
    /// The stream messages (`om`, `pm`, `tf`, `df`) of the changes made under the current lock, in order; queued for
    /// the stream connections when the lock is released.
    events: Vec<RawObject>,
}

/// The `PlaceOrder` value of a market order has no price.
fn order_price(order_type: &str, v: Option<&RawValue>) -> Result<Option<Decimal>, String> {
    if order_type == "MKT" || order_type == "SL-MKT" {
        return Ok(None);
    }
    number(v, "prc")
}

/// The status of an accepted order: `TRIGGER_PENDING` for a stop order, else `OPEN`.
fn working_status(order_type: &str) -> &'static str {
    if order_type.starts_with("SL") {
        "TRIGGER_PENDING"
    } else {
        "OPEN"
    }
}

/// The keys of `required` that are absent or blank in `o`.
fn missing(o: &RawObject, required: &[&str]) -> Vec<String> {
    required
        .iter()
        .filter(|key| field(o, key).trim().is_empty())
        .map(|key| (*key).to_owned())
        .collect()
}

/// The product code of a product name the client accepts (`MIS`) or a code.
fn product_code(v: Option<&RawValue>) -> Result<String, String> {
    match Product::from_str(&text(v)) {
        Ok(Product::Unknown(_)) | Err(_) => {
            Err("unknown product; use CNC, MIS, NRML, CO, BO, MTF or the API's code".to_owned())
        }
        Ok(p) => Ok(p.as_str().to_owned()),
    }
}

impl Book {
    // ----- requests and drills -----

    /// Keeps a REST call, secrets masked.
    pub(crate) fn record(&mut self, endpoint: &str, payload: &RawObject) {
        self.requests.push(OfflineRequest {
            endpoint: endpoint.to_owned(),
            payload: redact_object(payload),
        });
    }

    /// Removes and returns the next drill armed for `endpoint`.
    pub(crate) fn take_drill(&mut self, endpoint: &str) -> Option<Drill> {
        self.drills.get_mut(endpoint)?.pop_front()
    }

    /// Removes the next drill armed for `endpoint` when it is a connect error, and says whether it did.
    pub(crate) fn take_connect_error(&mut self, endpoint: &str) -> bool {
        let Some(queue) = self.drills.get_mut(endpoint) else {
            return false;
        };
        if queue.front() == Some(&Drill::ConnectError) {
            queue.pop_front();
            return true;
        }
        false
    }

    // ----- lookups -----

    /// The instrument with this exchange and token.
    pub(crate) fn instrument(&self, key: &Key) -> Option<&RawObject> {
        self.instruments
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, row)| row)
    }

    /// The instrument with this exchange and trading symbol.
    pub(crate) fn find_instrument(&self, exchange: &str, symbol: &str) -> Option<&RawObject> {
        self.instruments
            .iter()
            .find(|((e, _), row)| e == exchange && field(row, "tsym") == symbol)
            .map(|(_, row)| row)
    }

    /// The order with this id.
    pub(crate) fn find(&self, order_id: &str) -> Option<&OfflineOrder> {
        self.orders.iter().find(|o| o.id == order_id)
    }

    fn index_of(&self, order_id: &str) -> Option<usize> {
        self.orders.iter().position(|o| o.id == order_id)
    }

    // ----- orders: strategy side -----

    /// Books a new order as the default place mode says; the order id.
    pub(crate) fn place(
        &mut self,
        payload: &RawObject,
        now: DateTime<Utc>,
    ) -> Result<String, String> {
        let order_type = field(payload, "prctyp");
        for leg in ["blprc", "bpprc", "trailprc"] {
            number(payload.get(leg), leg)?;
        }
        let quantity = whole(payload.get("qty"), "qty")?;
        let price = order_price(&order_type, payload.get("prc"))?;
        let trigger_price = number(payload.get("trgprc"), "trgprc")?;
        let mut order = OfflineOrder {
            id: format!("{}{:08}", self.day, self.order_seq + 1),
            exchange: field(payload, "exch"),
            symbol: field(payload, "tsym"),
            side: field(payload, "trantype"),
            quantity,
            price,
            trigger_price,
            order_type,
            product: field(payload, "prd"),
            status: "PENDING".to_owned(),
            filled_quantity: 0,
            average_price: None,
            reject_reason: None,
            payload: redact_object(payload),
            history: Vec::new(),
        };
        let instrument = self
            .find_instrument(&order.exchange, &order.symbol)
            .cloned();
        let mut steps = vec![history_row(
            &order,
            &self.client_id,
            instrument.as_ref(),
            now,
            "NewAck",
        )];
        let mut events = vec![order_update(&order, &self.client_id, now, "NewAck", None)];
        let next = match self.default_place {
            PlaceMode::Open => {
                order.status = working_status(&order.order_type).to_owned();
                Some("New")
            }
            PlaceMode::Reject => {
                order.status = "REJECTED".to_owned();
                order.reject_reason = Some(self.default_reject_message.clone());
                Some("Rejected")
            }
            PlaceMode::Pending => None,
        };
        if let Some(report) = next {
            steps.push(history_row(
                &order,
                &self.client_id,
                instrument.as_ref(),
                now,
                report,
            ));
            events.push(order_update(&order, &self.client_id, now, report, None));
        }
        steps.reverse();
        order.history = steps;
        self.order_seq += 1;
        let id = order.id.clone();
        self.orders.push(order);
        self.events.extend(events);
        Ok(id)
    }

    /// Applies a `ModifyOrder`.
    pub(crate) fn modify(
        &mut self,
        payload: &RawObject,
        now: DateTime<Utc>,
    ) -> Result<Outcome, String> {
        let order_id = field(payload, "norenordno");
        let Some(order) = self.find(&order_id) else {
            return Ok(Outcome::refused("Order not found to Modify"));
        };
        if !OPEN_STATES.contains(&order.status.as_str()) {
            return Ok(Outcome::refused("order is not open to modify"));
        }
        let mut next = order.clone();
        if payload.get("prctyp").is_some() {
            next.order_type = field(payload, "prctyp");
        }
        if payload.get("qty").is_some() {
            let quantity = whole(payload.get("qty"), "qty")?;
            if quantity <= order.filled_quantity {
                return Ok(Outcome::refused(format!(
                    "quantity must be more than the filled quantity {}",
                    order.filled_quantity
                )));
            }
            next.quantity = quantity;
        }
        if payload.get("prc").is_some() || next.order_type == "MKT" || next.order_type == "SL-MKT" {
            next.price = order_price(&next.order_type, payload.get("prc"))?;
        }
        if payload.get("trgprc").is_some() {
            next.trigger_price = number(payload.get("trgprc"), "trgprc")?;
        } else if !next.order_type.starts_with("SL") {
            next.trigger_price = None;
        }
        if next.order_type != order.order_type && order.status != "PENDING" {
            next.status = working_status(&next.order_type).to_owned();
        }
        self.update(next, "Replaced", now);
        Ok(Outcome::Done(order_id))
    }

    /// Applies a `CancelOrder`, or an `ExitSNOOrder` when `exit`.
    pub(crate) fn close_order(
        &mut self,
        order_id: &str,
        exit: bool,
        now: DateTime<Utc>,
    ) -> Outcome {
        let Some(order) = self.find(order_id) else {
            return Outcome::refused(if exit {
                "Order not found to Exit"
            } else {
                "Order not found to Cancel"
            });
        };
        if exit && !EXITABLE.contains(&order.product.as_str()) {
            return Outcome::refused("order is not a cover or bracket order");
        }
        if !OPEN_STATES.contains(&order.status.as_str()) {
            return Outcome::refused(if exit {
                "order is not open to exit"
            } else {
                "order is not open to cancel"
            });
        }
        let mut next = order.clone();
        next.status = "CANCELED".to_owned();
        self.update(next, "Canceled", now);
        Outcome::Done(order_id.to_owned())
    }

    // ----- orders: test side -----

    /// The order with this id in one of `states`, or why not.
    fn require(
        &self,
        order_id: &str,
        states: &[&str],
        action: &str,
    ) -> Result<&OfflineOrder, String> {
        let order = self
            .find(order_id)
            .ok_or_else(|| format!("no order with id \"{order_id}\""))?;
        if !states.contains(&order.status.as_str()) {
            return Err(format!(
                "cannot {action} order {order_id}: it is {}, not {}",
                order.status,
                states.join(" or ")
            ));
        }
        Ok(order)
    }

    /// Moves an order in one of `states` to the copy `change` makes, reported as `report`.
    pub(crate) fn transition(
        &mut self,
        order_id: &str,
        states: &[&str],
        action: &str,
        report: &str,
        change: impl FnOnce(&mut OfflineOrder),
        now: DateTime<Utc>,
    ) -> Result<(), String> {
        let mut next = self.require(order_id, states, action)?.clone();
        change(&mut next);
        self.update(next, report, now);
        Ok(())
    }

    /// `PENDING` → `OPEN` (`TRIGGER_PENDING` for a stop order).
    pub(crate) fn accept(&mut self, order_id: &str, now: DateTime<Utc>) -> Result<(), String> {
        self.transition(
            order_id,
            &["PENDING"],
            "accept",
            "New",
            |o| {
                o.status = working_status(&o.order_type).to_owned();
            },
            now,
        )
    }

    /// An open order → `REJECTED` with `message`.
    pub(crate) fn reject(
        &mut self,
        order_id: &str,
        message: &str,
        now: DateTime<Utc>,
    ) -> Result<(), String> {
        self.transition(
            order_id,
            &OPEN_STATES,
            "reject",
            "Rejected",
            |o| {
                o.status = "REJECTED".to_owned();
                o.reject_reason = Some(message.to_owned());
            },
            now,
        )
    }

    /// An open order → `CANCELED`, as the exchange would.
    pub(crate) fn cancel(&mut self, order_id: &str, now: DateTime<Utc>) -> Result<(), String> {
        self.transition(
            order_id,
            &OPEN_STATES,
            "cancel",
            "Canceled",
            |o| {
                o.status = "CANCELED".to_owned();
            },
            now,
        )
    }

    /// `TRIGGER_PENDING` → `OPEN`.
    pub(crate) fn trigger(&mut self, order_id: &str, now: DateTime<Utc>) -> Result<(), String> {
        self.transition(
            order_id,
            &["TRIGGER_PENDING"],
            "trigger",
            "New",
            |o| {
                o.status = "OPEN".to_owned();
            },
            now,
        )
    }

    /// Fills `quantity` (`None`: all that is open) of an order at `price`; partial fills accumulate.
    pub(crate) fn fill(
        &mut self,
        order_id: &str,
        price: Decimal,
        quantity: Option<u64>,
        now: DateTime<Utc>,
    ) -> Result<(), String> {
        let order = self.require(order_id, &FILLABLE, "fill")?;
        let remaining = order.quantity - order.filled_quantity;
        let count = match quantity {
            None => remaining,
            Some(q) => i64::try_from(q).unwrap_or(i64::MAX),
        };
        if count < 1 || count > remaining {
            return Err(format!("fill quantity must be 1 to {remaining}"));
        }
        let filled = order.filled_quantity + count;
        let value = self
            .filled_value
            .get(order_id)
            .copied()
            .unwrap_or_default()
            .checked_add(
                price
                    .checked_mul(Decimal::from(count))
                    .ok_or("the fill value is too large")?,
            )
            .ok_or("the fill value is too large")?;
        let average = value
            .checked_div(Decimal::from(filled))
            .ok_or("the fill value is too large")?
            .round_dp(16);
        let mut next = order.clone();
        next.filled_quantity = filled;
        next.average_price = Some(average);
        next.status = if filled == order.quantity {
            "COMPLETE"
        } else {
            "OPEN"
        }
        .to_owned();
        let instrument = self
            .find_instrument(&order.exchange, &order.symbol)
            .cloned();
        let fill = Fill {
            id: (self.fill_seq + 1).to_string(),
            quantity: count,
            price,
        };
        let row = history_row(&next, &self.client_id, instrument.as_ref(), now, "Fill");
        let trade = trade_row(&next, &self.client_id, instrument.as_ref(), now, &fill);
        let (index, position) = self.position_after_fill(&next, count, price)?;
        let om = order_update(&next, &self.client_id, now, "Fill", Some(&fill));
        let pm = position_update(&position);
        // Everything is computed: apply it.
        self.fill_seq += 1;
        self.filled_value.insert(order_id.to_owned(), value);
        next.history.insert(0, row);
        if let Some(slot) = self.index_of(order_id).and_then(|i| self.orders.get_mut(i)) {
            *slot = next;
        }
        self.trades.push(trade);
        match index.and_then(|i| self.positions.get_mut(i)) {
            Some(slot) => *slot = position,
            None => self.positions.push(position),
        }
        self.events.extend([om, pm]);
        Ok(())
    }

    /// Replaces the order by `next` with the history row of `report`, and sends its `om`.
    fn update(&mut self, mut next: OfflineOrder, report: &str, now: DateTime<Utc>) {
        let instrument = self.find_instrument(&next.exchange, &next.symbol).cloned();
        let row = history_row(&next, &self.client_id, instrument.as_ref(), now, report);
        let om = order_update(&next, &self.client_id, now, report, None);
        next.history.insert(0, row);
        if let Some(slot) = self.index_of(&next.id).and_then(|i| self.orders.get_mut(i)) {
            *slot = next;
        }
        self.events.push(om);
    }

    // ----- quotes -----

    /// Sets checked quote fields (wire keys) of an instrument.
    pub(crate) fn merge_quote(&mut self, exchange: &str, token: &str, wire: &[(String, String)]) {
        let quote = self
            .quotes
            .entry((exchange.to_owned(), token.to_owned()))
            .or_default();
        for (key, value) in wire {
            match quote.iter_mut().find(|(k, _)| k == key) {
                Some(slot) => slot.1.clone_from(value),
                None => quote.push((key.clone(), value.clone())),
            }
        }
    }

    /// Sets checked quote fields of an instrument and sends them as a touchline feed (`tf`) and a depth feed (`df`).
    pub(crate) fn tick(
        &mut self,
        exchange: &str,
        token: &str,
        wire: &[(String, String)],
        now: DateTime<Utc>,
    ) {
        self.merge_quote(exchange, token, wire);
        self.events
            .push(quote_feed("tf", exchange, token, wire, now));
        self.events
            .push(quote_feed("df", exchange, token, wire, now));
    }

    // ----- positions -----

    /// A flat position row of the instrument.
    fn new_position(&self, exchange: &str, symbol: &str, product: &str) -> RawObject {
        position_row(
            &self.client_id,
            exchange,
            symbol,
            product,
            self.find_instrument(exchange, symbol),
        )
    }

    /// The index of the order's position row (`None` when new) and its values after the fill; nothing is changed.
    fn position_after_fill(
        &self,
        o: &OfflineOrder,
        count: i64,
        price: Decimal,
    ) -> Result<(Option<usize>, RawObject), String> {
        let index = self.positions.iter().position(|r| {
            field(r, "exch") == o.exchange
                && field(r, "tsym") == o.symbol
                && field(r, "prd") == o.product
        });
        let mut row = match index.and_then(|i| self.positions.get(i)) {
            Some(r) => r.clone(),
            None => self.new_position(&o.exchange, &o.symbol, &o.product),
        };
        let side = if o.side == "B" { "buy" } else { "sell" };
        let (qty_key, amount_key) = (format!("day{side}qty"), format!("day{side}amt"));
        let held = whole(row.get(&qty_key), &qty_key)?;
        let amount = number(row.get(&amount_key), &amount_key)?.unwrap_or_default();
        let total = price
            .checked_mul(Decimal::from(count))
            .and_then(|t| t.checked_add(amount))
            .ok_or("the position value is too large")?;
        row.insert(qty_key, string((held + count).to_string()));
        row.insert(amount_key, string(price_text(&total)));
        recompute_position(&mut row)?;
        Ok((index, row))
    }

    /// Builds the position book from rows the test gave: quantities become whole-number text, amounts must be
    /// numbers, a product name becomes the API's code; a row with only `netqty` and `netavgprc` is carried forward as
    /// a buy or a sell.
    pub(crate) fn position_rows(&self, given: Vec<RawObject>) -> Result<Vec<RawObject>, String> {
        let mut rows = Vec::with_capacity(given.len());
        for mut values in given {
            if values.get("prd").is_some() {
                let code = product_code(values.get("prd"))?;
                values.insert("prd".to_owned(), string(code));
            }
            for key in super::replies::POSITION_QUANTITIES {
                if values.get(key).is_some() {
                    let n = whole(values.get(key), key)?;
                    values.insert(key.to_owned(), string(n.to_string()));
                }
            }
            for key in super::replies::POSITION_AMOUNTS {
                number(values.get(key), key)?;
            }
            let mut row = self.new_position(
                &field(&values, "exch"),
                &field(&values, "tsym"),
                &field(&values, "prd"),
            );
            super::replies::merge(&mut row, &values);
            let net = whole(values.get("netqty"), "netqty")?;
            let carried = ["cfbuyqty", "cfsellqty", "daybuyqty", "daysellqty"]
                .iter()
                .any(|k| values.get(k).is_some());
            if net != 0 && !carried {
                let side = if net > 0 { "buy" } else { "sell" };
                let average = number(values.get("netavgprc"), "netavgprc")?.unwrap_or_default();
                let size = net.unsigned_abs();
                let amount = average
                    .checked_mul(Decimal::from(size))
                    .ok_or("the position value is too large")?;
                row.insert(format!("cf{side}qty"), string(size.to_string()));
                row.insert(format!("cf{side}amt"), string(price_text(&amount)));
            }
            recompute_position(&mut row)?;
            rows.push(row);
        }
        Ok(rows)
    }

    // ----- GTTs -----

    /// The next alert id.
    fn new_alert_id(&mut self) -> String {
        self.alert_seq += 1;
        format!("{}{:08}", self.day, self.alert_seq)
    }

    /// The pending GTT or OCO with this id.
    fn pending_index(&self, alert_id: &str) -> Option<usize> {
        self.pending.iter().position(|a| a.id == alert_id)
    }

    /// Stores a `PlaceGTTOrder` as a pending GTT; its alert id.
    pub(crate) fn place_gtt(
        &mut self,
        payload: &RawObject,
        now: DateTime<Utc>,
    ) -> Result<String, String> {
        let fields = gtt_fields(payload)?;
        let id = self.new_alert_id();
        self.pending.push(Alert::gtt(id.clone(), fields, now));
        Ok(id)
    }

    /// Applies a `ModifyGTTOrder`.
    pub(crate) fn modify_gtt(&mut self, payload: &RawObject) -> Result<Outcome, String> {
        let alert_id = field(payload, "al_id");
        let fields = gtt_fields(payload)?;
        let Some(alert) = self
            .pending_index(&alert_id)
            .and_then(|i| self.pending.get_mut(i))
            .filter(|a| !a.oco)
        else {
            return Ok(Outcome::refused("GTT not found to Modify"));
        };
        // Documented: the alert type cannot be modified.
        if field(&fields, "ai_t") != field(&alert.fields, "ai_t") {
            return Ok(Outcome::refused("ai_t cannot be modified"));
        }
        alert.fields = fields;
        Ok(Outcome::Done(alert_id))
    }

    /// Applies a `CancelGTTOrder`.
    pub(crate) fn cancel_gtt(&mut self, alert_id: &str) -> Outcome {
        match self.pending_index(alert_id) {
            Some(i) if self.pending.get(i).is_some_and(|a| !a.oco) => {
                self.pending.remove(i);
                Outcome::Done(alert_id.to_owned())
            }
            _ => Outcome::refused("GTT not found to Cancel"),
        }
    }

    /// Fires a pending GTT: its order is placed as a new order would be (`add_ord_id` = the alert id) and the GTT is
    /// listed as triggered; the new order id.
    pub(crate) fn trigger_gtt(
        &mut self,
        alert_id: &str,
        now: DateTime<Utc>,
    ) -> Result<String, String> {
        let Some(index) = self.pending_index(alert_id) else {
            return Err(format!("no pending GTT with alert id \"{alert_id}\""));
        };
        let Some(alert) = self.pending.get(index) else {
            return Err(format!("no pending GTT with alert id \"{alert_id}\""));
        };
        if alert.oco {
            return Err(
                "OCO alerts are never triggered by the offline broker: no fired OCO has been observed yet".to_owned(),
            );
        }
        let mut payload = RawObject::new();
        for key in GTT_ORDER_FIELDS {
            if let Some(v) = alert.fields.get(key) {
                payload.insert(key.to_owned(), v.clone());
            }
        }
        payload.insert("uid".to_owned(), string(self.client_id.as_str()));
        payload.insert("actid".to_owned(), string(self.client_id.as_str()));
        payload.insert("add_ord_id".to_owned(), string(alert_id));
        // Checks first: a failure changes nothing.
        let order_id = self.place(&payload, now)?;
        let mut fired = self.pending.remove(index);
        fired.at = now;
        self.triggered.push(fired);
        Ok(order_id)
    }

    // ----- OCOs (kept with the GTTs, flagged) -----

    /// Stores a `PlaceOCOOrder` as a pending OCO; its alert id.
    pub(crate) fn place_oco(
        &mut self,
        payload: &RawObject,
        now: DateTime<Utc>,
    ) -> Result<String, String> {
        let mut alert = oco_alert(payload, now)?;
        alert.id = self.new_alert_id();
        let id = alert.id.clone();
        self.pending.push(alert);
        Ok(id)
    }

    /// Applies a `ModifyOCOOrder`; `false` for an unknown or cancelled alert id.
    pub(crate) fn modify_oco(
        &mut self,
        payload: &RawObject,
        now: DateTime<Utc>,
    ) -> Result<bool, String> {
        let changed = oco_alert(payload, now)?;
        let alert_id = field(payload, "al_id");
        let Some(old) = self
            .pending_index(&alert_id)
            .and_then(|i| self.pending.get_mut(i))
            .filter(|a| a.oco)
        else {
            return Ok(false);
        };
        old.fields = changed.fields;
        old.first_leg = changed.first_leg;
        old.second_leg = changed.second_leg;
        old.x = changed.x;
        old.y = changed.y;
        Ok(true)
    }

    /// Applies a `CancelOCOOrder`: the OCO leaves the pending list and is listed as triggered, `CANCELLED`.
    pub(crate) fn cancel_oco(&mut self, alert_id: &str) -> bool {
        match self.pending_index(alert_id) {
            Some(i) if self.pending.get(i).is_some_and(|a| a.oco) => {
                let mut cancelled = self.pending.remove(i);
                cancelled.cancelled = true;
                self.triggered.push(cancelled);
                true
            }
            _ => false,
        }
    }
}

impl Alert {
    fn gtt(id: String, fields: RawObject, at: DateTime<Utc>) -> Self {
        Self {
            id,
            oco: false,
            cancelled: false,
            at,
            fields,
            first_leg: RawObject::new(),
            second_leg: RawObject::new(),
            x: Decimal::ZERO,
            y: Decimal::ZERO,
        }
    }
}

/// A GTT's fields from a Place / Modify payload, or what is unusable.
fn gtt_fields(payload: &RawObject) -> Result<RawObject, String> {
    let absent = missing(payload, &GTT_REQUIRED);
    if !absent.is_empty() {
        return Err(format!("{} required", absent.join(", ")));
    }
    for key in ["d", "prc", "trgprc"] {
        number(payload.get(key), key)?;
    }
    whole(payload.get("qty"), "qty")?;
    let mut fields = RawObject::new();
    for (key, value) in redact_object(payload).iter() {
        if key != "uid" && key != "al_id" {
            fields.insert(key.to_owned(), value.clone());
        }
    }
    Ok(fields)
}

/// An OCO from a Place / Modify payload (no id yet), or what is unusable.
fn oco_alert(payload: &RawObject, now: DateTime<Utc>) -> Result<Alert, String> {
    let absent = missing(payload, &OCO_REQUIRED);
    if !absent.is_empty() {
        return Err(format!("{} required", absent.join(", ")));
    }
    if !OCO_ALERT_TYPES.contains(&field(payload, "ai_t").as_str()) {
        return Err(format!(
            "ai_t must be one of {}",
            OCO_ALERT_TYPES.join(", ")
        ));
    }
    let mut fields = RawObject::new();
    for key in OCO_REQUIRED {
        if let Some(v) = payload.get(key) {
            fields.insert(key.to_owned(), v.clone());
        }
    }
    let want_triggers = || "oivariable required: one trigger each for x and y".to_owned();
    let Some(RawValue::Array(triggers)) = payload.get("oivariable") else {
        return Err(want_triggers());
    };
    let (mut x, mut y) = (None, None);
    if triggers.len() != 2 {
        return Err(want_triggers());
    }
    for item in triggers {
        let RawValue::Object(trigger) = item else {
            return Err(want_triggers());
        };
        let value = number(trigger.get("d"), "d")
            .ok()
            .flatten()
            .ok_or_else(want_triggers)?;
        let slot = match field(trigger, "var_name").as_str() {
            "x" => &mut x,
            "y" => &mut y,
            _ => return Err(want_triggers()),
        };
        if slot.replace(value).is_some() {
            return Err(want_triggers());
        }
    }
    let (Some(x), Some(y)) = (x, y) else {
        return Err(want_triggers());
    };
    let mut legs = Vec::with_capacity(2);
    for key in ["place_order_params", "place_order_params_leg2"] {
        let Some(RawValue::Object(leg)) = payload.get(key) else {
            return Err(format!("{key} required"));
        };
        let absent = missing(leg, &OCO_LEG_REQUIRED);
        if !absent.is_empty() {
            return Err(format!("{key}: {} required", absent.join(", ")));
        }
        for name in ["prc", "trgprc"] {
            number(leg.get(name), name)?;
        }
        whole(leg.get("qty"), "qty")?;
        let mut kept = RawObject::new();
        for name in OCO_LEG_REQUIRED.iter().chain(&["trgprc", "remarks"]) {
            if let Some(v) = leg.get(name) {
                kept.insert((*name).to_owned(), v.clone());
            }
        }
        legs.push(kept);
    }
    let mut legs = legs.into_iter();
    let (Some(first_leg), Some(second_leg)) = (legs.next(), legs.next()) else {
        return Err("place_order_params required".to_owned());
    };
    Ok(Alert {
        id: String::new(),
        oco: true,
        cancelled: false,
        at: now,
        fields,
        first_leg,
        second_leg,
        x,
        y,
    })
}

/// Derives the net, average and realised values of a position from its buy and sell totals.
fn recompute_position(row: &mut RawObject) -> Result<(), String> {
    let qty = |key: &str| whole(row.get(key), key);
    let amount = |key: &str| number(row.get(key), key).map(Option::unwrap_or_default);
    let avg = |total: Decimal, count: i64| {
        if count == 0 {
            Decimal::ZERO
        } else {
            total
                .checked_div(Decimal::from(count))
                .unwrap_or_default()
                .round_dp(16)
        }
    };
    let (cf_buy, day_buy) = (qty("cfbuyqty")?, qty("daybuyqty")?);
    let (cf_sell, day_sell) = (qty("cfsellqty")?, qty("daysellqty")?);
    let (cf_buy_amt, day_buy_amt) = (amount("cfbuyamt")?, amount("daybuyamt")?);
    let (cf_sell_amt, day_sell_amt) = (amount("cfsellamt")?, amount("daysellamt")?);
    let (buy_qty, sell_qty) = (cf_buy + day_buy, cf_sell + day_sell);
    let buy_amt = cf_buy_amt.checked_add(day_buy_amt).unwrap_or_default();
    let sell_amt = cf_sell_amt.checked_add(day_sell_amt).unwrap_or_default();
    let (buy_avg, sell_avg) = (avg(buy_amt, buy_qty), avg(sell_amt, sell_qty));
    let net = buy_qty - sell_qty;
    let net_avg = match net {
        n if n > 0 => buy_avg,
        n if n < 0 => sell_avg,
        _ => Decimal::ZERO,
    };
    let realised = Decimal::from(buy_qty.min(sell_qty))
        .checked_mul(sell_avg - buy_avg)
        .unwrap_or_default();
    for (key, value) in [
        ("netqty", net.to_string()),
        ("netavgprc", average_text(&net_avg)),
        ("dayavgprc", average_text(&net_avg)),
        ("bep", average_text(&net_avg)),
        ("daybuyavgprc", average_text(&avg(day_buy_amt, day_buy))),
        ("daysellavgprc", average_text(&avg(day_sell_amt, day_sell))),
        ("cfbuyavgprc", average_text(&avg(cf_buy_amt, cf_buy))),
        ("cfsellavgprc", average_text(&avg(cf_sell_amt, cf_sell))),
        ("totbuyamt", price_text(&buy_amt)),
        ("totsellamt", price_text(&sell_amt)),
        ("totbuyavgprc", average_text(&buy_avg)),
        ("totsellavgprc", average_text(&sell_avg)),
        ("rpnl", price_text(&realised)),
    ] {
        row.insert(key.to_owned(), string(value));
    }
    Ok(())
}
