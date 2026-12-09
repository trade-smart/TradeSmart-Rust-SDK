//! The order writes (contract §2.3, §2.4, §5.2–§5.6) and `order_margin`. Each validates its parameters first (a
//! failure is `Error::RequestValidation`: nothing is sent and no outcome line is logged), then runs through the
//! engine: the writes are sent at most once and never retried, an ambiguous outcome is `Error::OrderStatusUnknown`
//! (check `orders()` before acting, never resend), and each logs one outcome line. `order_margin` is a read: retried
//! as reads are, and it logs no outcome line.

use std::sync::Arc;

use bytes::Bytes;

use super::AsyncTradeSmart;
use super::engine::{CallSpec, Reply};
use super::params::{ModifyOrderParams, OrderMarginParams, PlaceOrderParams};
use super::validation::{
    cancel_order_payload, exit_order_payload, modify_order_payload, order_margin_payload,
    place_order_payload,
};
use crate::core::fields::{UnknownShapes, py_strip};
use crate::error::{Error, ResponseParseError};
use crate::models::support::{ModelError, ParseContext};
use crate::models::{OrderAck, OrderMargin, Product};
use crate::payload::Payload;
use crate::raw::RawValue;

/// A model parser (`Model::parse`).
type Parser<M> = fn(&RawValue, &Bytes, &mut ParseContext) -> Result<M, ModelError>;

/// Parses the object of `reply` with `parse` (lenient fields logged, and unknown timestamp shapes reported once per
/// client through its registry `shapes`). A failure (a value that is
/// not an object included) is the reply's "cannot be read" error: `Error::OrderStatusUnknown` on a write, else
/// `Error::ResponseParse` with the parser's message, `Could not parse <Endpoint> response (fields: ...)` (field names
/// only, never a value).
pub(super) fn decode<M>(
    reply: &Reply<'_>,
    shapes: Arc<UnknownShapes>,
    parse: Parser<M>,
) -> Result<M, Error> {
    let Some(value) = &reply.value else {
        // Not reached: neither a write nor `order_margin` takes the empty signal.
        return Err(unreadable(
            reply,
            &format!("Could not parse {} response (no data)", reply.endpoint),
        ));
    };
    let src = match value {
        RawValue::Object(_) => Bytes::copy_from_slice(reply.body),
        _ => Bytes::new(),
    };
    let mut pc = ParseContext::for_endpoint(reply.endpoint, shapes);
    let parsed = parse(value, &src, &mut pc);
    pc.log_reports();
    parsed.map_err(|e| unreadable(reply, &e.to_string()))
}

/// The error of a success that cannot be read (`what` names fields only).
fn unreadable(reply: &Reply<'_>, what: &str) -> Error {
    if reply.state_changing {
        return reply.unreadable(what);
    }
    Error::response_parse(ResponseParseError::new(
        what,
        reply.endpoint,
        Some(reply.status),
        &String::from_utf8_lossy(reply.body),
    ))
}

/// A non-blank acknowledgement value, trimmed: a string, or an integer as its digits; `None` for anything else.
fn ack_text(v: Option<&RawValue>) -> Option<String> {
    let text = match v? {
        RawValue::String(s) => s.as_str(),
        RawValue::Number(n) if !n.as_str().contains(['.', 'e', 'E']) => n.as_str(),
        _ => return None,
    };
    let text = py_strip(text);
    (!text.is_empty()).then(|| text.to_owned())
}

/// The order id of a `PlaceOrder` success (its non-blank `norenordno`, as received), else the reply's "cannot be
/// read" error (`Error::OrderStatusUnknown`).
pub(crate) fn place_order_ack(
    reply: &Reply<'_>,
    shapes: Arc<UnknownShapes>,
) -> Result<String, Error> {
    let ack = decode(reply, shapes, OrderAck::parse)?;
    match ack.order_id {
        Some(id) if !py_strip(&id).is_empty() => Ok(id.into_string()),
        _ => Err(unreadable(
            reply,
            "the server accepted the request (stat Ok) but the acknowledgement carried no order number",
        )),
    }
}

/// The call of a state-changing endpoint whose result is the acknowledged id.
pub(super) fn write_spec<'a>(
    endpoint: &str,
    payload: Payload,
    decode: impl for<'r> FnOnce(Reply<'r>) -> Result<String, Error> + Send + 'a,
) -> CallSpec<'a, String> {
    CallSpec::new(endpoint, payload, decode)
        .state_changing(true)
        .ack_id(|id: &String| Some(id.clone()))
}

impl AsyncTradeSmart {
    /// Places an order and returns its order id (`norenordno`, as received).
    ///
    /// Sent at most once and never retried. An `Ok` reply means TradeSmart accepted the request, not that the order
    /// is open: its state is in `orders()`, `order_history()` or the stream's order updates.
    ///
    /// # Errors
    ///
    /// `Error::RequestValidation` for invalid parameters (nothing sent). `Error::OrderStatusUnknown` when the order
    /// may have been placed (a timeout or lost connection after sending, an unreadable acknowledgement): look the
    /// order up by its tag in `orders()` before acting, never resend blindly. `Error::PriceBand` (an
    /// `is_order_rejected()` error) for a price outside the LPP band or circuit limits, `Error::OrderRejected` for
    /// any other refusal, and every error of a call (contract §4.1).
    pub async fn place_order(&self, params: PlaceOrderParams) -> Result<String, Error> {
        let payload = place_order_payload(
            self.client_id(),
            self.inner.config.algo_id.as_ref(),
            &params,
        )?;
        let shapes = self.inner.shapes.clone();
        let spec = write_spec("PlaceOrder", payload, move |reply: Reply<'_>| {
            place_order_ack(&reply, shapes)
        });
        self.call(spec).await
    }

    /// Changes the open order `order_id` and returns its order id: the acknowledgement's `norenordno`, else its
    /// `result`, else `order_id`. Every field is sent again (the validity only when set). Sent at most once and never
    /// retried.
    ///
    /// # Errors
    ///
    /// As [`AsyncTradeSmart::place_order`]; an empty `order_id` is `Error::RequestValidation`.
    pub async fn modify_order(
        &self,
        order_id: &str,
        params: ModifyOrderParams,
    ) -> Result<String, Error> {
        let payload = modify_order_payload(
            self.client_id(),
            self.inner.config.algo_id.as_ref(),
            order_id,
            &params,
        )?;
        let caller = order_id.to_owned();
        let shapes = self.inner.shapes.clone();
        let spec = write_spec("ModifyOrder", payload, move |reply: Reply<'_>| {
            let ack = decode(&reply, shapes, OrderAck::parse)?;
            let raw = match &reply.value {
                Some(RawValue::Object(o)) => Some(o),
                _ => None,
            };
            let from_ack = ack
                .order_id
                .as_deref()
                .map(py_strip)
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
            Ok(from_ack
                .or_else(|| ack_text(raw.and_then(|o| o.get("result"))))
                .unwrap_or(caller))
        });
        self.call(spec).await
    }

    /// Cancels the open order `order_id` and returns `order_id`. An `Ok` reply means the request was accepted, not
    /// that the order is cancelled: check `orders()` or `order_history()`. Sent at most once and never retried.
    ///
    /// # Errors
    ///
    /// As [`AsyncTradeSmart::place_order`]; an empty `order_id` is `Error::RequestValidation`.
    pub async fn cancel_order(&self, order_id: &str) -> Result<String, Error> {
        let payload = cancel_order_payload(self.client_id(), order_id)?;
        let caller = order_id.to_owned();
        let shapes = self.inner.shapes.clone();
        let spec = write_spec("CancelOrder", payload, move |reply: Reply<'_>| {
            decode(&reply, shapes, OrderAck::parse)?;
            Ok(caller)
        });
        self.call(spec).await
    }

    /// Exits the cover (`Product::Co`) or bracket (`Product::Bo`) order `order_id` and returns `order_id`. Sent at
    /// most once and never retried.
    ///
    /// # Errors
    ///
    /// As [`AsyncTradeSmart::place_order`]; an empty `order_id` or another product is `Error::RequestValidation`.
    pub async fn exit_order(&self, order_id: &str, product: Product) -> Result<String, Error> {
        let payload = exit_order_payload(self.client_id(), order_id, &product)?;
        let caller = order_id.to_owned();
        let shapes = self.inner.shapes.clone();
        let spec = write_spec("ExitSNOOrder", payload, move |reply: Reply<'_>| {
            decode(&reply, shapes, OrderAck::parse)?;
            Ok(caller)
        });
        self.call(spec).await
    }

    /// The margin an order would need (`GetOrderMargin`). A read: retried as reads are, no outcome line.
    ///
    /// # Errors
    ///
    /// `Error::RequestValidation` for invalid parameters (nothing sent), `Error::ResponseParse` for a reply that
    /// cannot be read, and every error of a read (contract §4.1).
    pub async fn order_margin(&self, params: OrderMarginParams) -> Result<OrderMargin, Error> {
        let payload = order_margin_payload(self.client_id(), &params)?;
        let shapes = self.inner.shapes.clone();
        let spec = CallSpec::new("GetOrderMargin", payload, move |reply: Reply<'_>| {
            decode(&reply, shapes, OrderMargin::parse)
        });
        self.call(spec).await
    }
}
