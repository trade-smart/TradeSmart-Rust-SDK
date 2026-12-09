//! Sliced orders (contract §5.7): an order larger than the exchange freeze limit, placed as slices that each fit
//! within it, one after another, each an ordinary `PlaceOrder` through [`AsyncTradeSmart::place_order`] (its
//! validation, the client-side order rate limit and one outcome line per slice; never retried).
//!
//! The slice size comes from the script master's lot size (the parsed-row cache, contract §8.4) and
//! `GetSecurityInfo`'s freeze quantity; the plan and every refusal before sending are in
//! [`crate::core::slice_plan`]. Before the first slice the per-minute order window is checked (read only, nothing
//! recorded) and an order it has no room for is refused up front.
//!
//! Sending stops at the first failure. A definite one is returned in the result (`complete` false, `error` set); an
//! ambiguous one is `Error::OrderStatusUnknown` carrying the partial result in `sliced_result`. A dropped call
//! stops further slices: a guard logs the interrupted summary on `tradesmart.orders`. The summary line gives
//! counts and quantities only (INFO for a complete call, WARNING otherwise).

use std::fmt;

use super::AsyncTradeSmart;
use super::params::PlaceOrderParams;
use super::validation::place_order_payload;
use crate::core::decimal::parse_decimal_text;
use crate::core::fields::py_strip;
use crate::core::redact::redact_clean;
use crate::core::request_names::RateGroup;
use crate::core::slice_plan::{
    DEFAULT_MAX_SLICES, MINUTE, check_disclosed, check_rate_fit, plan_slices, room_refusal,
};
use crate::error::Error;
use crate::instruments::InstrumentRow;
use crate::log::{SafeText, ts_info, ts_warn};
use crate::models::{Exchange, OrderType, Product, SecurityInfo, TransactionType, Validity};
use crate::price::Price;

/// The parameters of [`AsyncTradeSmart::place_sliced_order`] (contract §5.7): every [`PlaceOrderParams`] value, with
/// the same meaning and sent unchanged on every slice except the quantity, plus the slicing limits.
///
/// `new` takes the exchange, the trading symbol (looked up in the exchange's script master, trimmed and in any letter
/// case, and sent as given), the whole quantity, the side, the product and the order type. The quantity is in the
/// exchange's trade units on every exchange, MCX included: a whole multiple of the lot size (2 lots of 100 are 200).
/// Each slice carries its own part of it. Give the order a unique [`tag`](Self::tag): every slice carries it, and it
/// is how you find the slices in `orders()` after an unknown outcome.
///
/// ```
/// use tradesmart::{Exchange, OrderType, PlaceSlicedOrderParams, Price, Product, TransactionType};
///
/// let params = PlaceSlicedOrderParams::new(Exchange::Nfo, "NIFTY26DECFUT", 3965, TransactionType::Buy, Product::Nrml, OrderType::Limit)
///     .price(Price::text("24000.05"))
///     .tag("sliced-1")
///     .max_slice_quantity(650);
/// # let _ = params;
/// ```
///
/// `Debug` shows your own values (symbol, prices, tag); the SDK never logs a params value.
#[derive(Debug, Clone)]
pub struct PlaceSlicedOrderParams {
    pub(crate) order: PlaceOrderParams,
    pub(crate) max_slice_quantity: Option<i64>,
    pub(crate) max_slices: Option<u32>,
}

impl PlaceSlicedOrderParams {
    /// An order of `quantity` units of `tradingsymbol` on `exchange`, to be sliced: `transaction_type` (buy or sell),
    /// `product` and `order_type`; validity `DAY`, not an AMO, at most 25 slices.
    pub fn new(
        exchange: Exchange,
        tradingsymbol: impl Into<String>,
        quantity: i64,
        transaction_type: TransactionType,
        product: Product,
        order_type: OrderType,
    ) -> Self {
        Self {
            order: PlaceOrderParams::new(
                exchange,
                tradingsymbol,
                quantity,
                transaction_type,
                product,
                order_type,
            ),
            max_slice_quantity: None,
            max_slices: None,
        }
    }

    /// The limit price (`prc`) of every slice, as in [`PlaceOrderParams::price`].
    #[must_use]
    pub fn price(mut self, price: impl Into<Price>) -> Self {
        self.order = self.order.price(price);
        self
    }

    /// The trigger price (`trgprc`) of every slice, as in [`PlaceOrderParams::trigger_price`].
    #[must_use]
    pub fn trigger_price(mut self, trigger_price: impl Into<Price>) -> Self {
        self.order = self.order.trigger_price(trigger_price);
        self
    }

    /// The validity (`ret`) of every slice; `DAY` when not set.
    #[must_use]
    pub fn validity(mut self, validity: Validity) -> Self {
        self.order = self.order.validity(validity);
        self
    }

    /// The disclosed quantity (`dscqty`) of every slice: at most the smallest slice.
    #[must_use]
    pub fn disclosed_quantity(mut self, disclosed_quantity: i64) -> Self {
        self.order = self.order.disclosed_quantity(disclosed_quantity);
        self
    }

    /// Whether every slice is an after-market order (`amo`); `false` when not set.
    #[must_use]
    pub fn amo(mut self, amo: bool) -> Self {
        self.order = self.order.amo(amo);
        self
    }

    /// Your tag (`remarks`), sent on every slice: the key to find the slices in `orders()`.
    #[must_use]
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.order = self.order.tag(tag);
        self
    }

    /// The stop-loss distance of a cover or bracket order (`blprc`), as in [`PlaceOrderParams::book_loss_price`].
    #[must_use]
    pub fn book_loss_price(mut self, price: impl Into<Price>) -> Self {
        self.order = self.order.book_loss_price(price);
        self
    }

    /// The target distance of a bracket order (`bpprc`), as in [`PlaceOrderParams::book_profit_price`].
    #[must_use]
    pub fn book_profit_price(mut self, price: impl Into<Price>) -> Self {
        self.order = self.order.book_profit_price(price);
        self
    }

    /// The trailing distance of a cover or bracket order (`trailprc`), as in [`PlaceOrderParams::trail_price`].
    #[must_use]
    pub fn trail_price(mut self, price: impl Into<Price>) -> Self {
        self.order = self.order.trail_price(price);
        self
    }

    /// The market protection (`mkt_protection`) of every slice, at least 0.
    #[must_use]
    pub fn market_protection(mut self, protection: impl Into<Price>) -> Self {
        self.order = self.order.market_protection(protection);
        self
    }

    /// The algo id of every slice (`algo_id`, a non-blank string), instead of
    /// [`ClientConfig::algo_id`](crate::ClientConfig::algo_id).
    #[must_use]
    pub fn algo_id(mut self, algo_id: impl Into<String>) -> Self {
        self.order = self.order.algo_id(algo_id);
        self
    }

    /// Caps a slice below the exchange freeze limit (it never raises it): at least 1 and a whole number of lots, in
    /// trade units. Required when the contract's freeze quantity is unknown.
    #[must_use]
    pub fn max_slice_quantity(mut self, max_slice_quantity: i64) -> Self {
        self.max_slice_quantity = Some(max_slice_quantity);
        self
    }

    /// The most slices the order may need, at least 1; 25 when not set. An order needing more is refused before
    /// anything is sent.
    #[must_use]
    pub fn max_slices(mut self, max_slices: u32) -> Self {
        self.max_slices = Some(max_slices);
        self
    }

    /// The `PlaceOrder` of one slice of `quantity` units.
    fn slice(&self, quantity: i64) -> PlaceOrderParams {
        let mut order = self.order.clone();
        order.quantity = Some(quantity);
        order
    }
}

/// The result of [`AsyncTradeSmart::place_sliced_order`] (contract §5.7, `models.json` record `SlicedOrderResult`):
/// the planned slices and what was placed. Quantities are in trade units on every exchange, MCX included.
///
/// `Debug` shows the order ids (server text) redacted and cleaned of control characters, and the error as its own
/// `Debug` does.
#[non_exhaustive]
#[derive(Clone)]
pub struct SlicedOrderResult {
    /// The whole quantity asked for.
    pub requested_quantity: i64,
    /// The planned slices, in order.
    pub slice_quantities: Vec<i64>,
    /// The order ids of the acknowledged slices, in order.
    pub order_ids: Vec<String>,
    /// The sum of the acknowledged slices.
    pub placed_quantity: i64,
    /// `requested_quantity - placed_quantity`.
    pub unsent_quantity: i64,
    /// Whether every slice was placed.
    pub complete: bool,
    /// The definite failure that stopped sending (that slice was not placed; nothing more was sent), else `None`.
    pub error: Option<Error>,
}

impl fmt::Debug for SlicedOrderResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ids: Vec<_> = self.order_ids.iter().map(|id| redact_clean(id)).collect();
        f.debug_struct("SlicedOrderResult")
            .field("requested_quantity", &self.requested_quantity)
            .field("slice_quantities", &self.slice_quantities)
            .field("order_ids", &ids)
            .field("placed_quantity", &self.placed_quantity)
            .field("unsent_quantity", &self.unsent_quantity)
            .field("complete", &self.complete)
            .field("error", &self.error)
            .finish()
    }
}

impl AsyncTradeSmart {
    /// Places an order larger than the exchange freeze limit as slices that each fit within it, one after another,
    /// each an ordinary [`place_order`](Self::place_order) (its validation, the client-side order rate limit and one
    /// outcome line per slice; never retried). There is no waiting for fills between slices, and every slice carries
    /// the same tag.
    ///
    /// The slice size comes from the script master's lot size (the row whose `TradingSymbol` matches) and
    /// `security_info()`'s freeze quantity: `floor(frzqty / lot) * lot`, lowered by `max_slice_quantity`. A quantity
    /// within one slice goes out as one order.
    ///
    /// Sending stops at the first failure. A definite one (a rejection, a client-side rate-limit refusal, a closed
    /// client, any error whose outcome is known: that slice was not placed) is returned in the result: `complete`
    /// false and `error` set. Dropping the future stops further slices; the slices already placed are in the log (one
    /// outcome line each, and a WARNING summary), so check `orders()` by your tag.
    ///
    /// # Errors
    ///
    /// Refused before any order is sent: `Error::RequestValidation` for an invalid argument, no script-master row or
    /// lot size, a `security_info()` lot size that differs from the script master's, an unknown freeze quantity
    /// without `max_slice_quantity`, a largest slice below one lot, more slices than `max_slices`, a disclosed
    /// quantity above the smallest slice, or anything `place_order` itself refuses; `Error::Configuration` when the
    /// client-side order rate limit would always stop the slices part-way (or the client is closed);
    /// `Error::RateLimit` (endpoint `PlaceOrder`, `retry_after` set, naming the minute window) when other order calls
    /// this minute (places, modifies, cancels, exits) leave too little room; or the error of the script-master or
    /// `security_info()` read.
    ///
    /// `Error::OrderStatusUnknown` when a slice may or may not have been placed: its `sliced_result` holds the partial
    /// result (that slice counted as unsent) and nothing more was sent. Check `orders()` (every slice carries your
    /// tag) before sending anything again.
    pub async fn place_sliced_order(
        &self,
        params: PlaceSlicedOrderParams,
    ) -> Result<SlicedOrderResult, Error> {
        let max_slices = params.max_slices.unwrap_or(DEFAULT_MAX_SLICES);
        let (exchange, quantity) = check_arguments(&params, max_slices)?;
        let (token, lot) = {
            let index = self.script_index(&exchange).await?;
            let symbol = params.order.tradingsymbol.as_deref().unwrap_or("");
            contract(index.instrument_row(symbol), exchange.as_str())?
        };
        let info = self.security_info(exchange, &token).await?;
        let sizes = self.slice_plan(&params, quantity, lot, &info, max_slices)?;
        let mut progress = SliceProgress::new(quantity, sizes);
        while let Some(size) = progress.next_slice() {
            match self.place_order(params.slice(size)).await {
                Ok(id) => progress.ids.push(id),
                Err(mut err) => {
                    if let Error::OrderStatusUnknown(unknown) = &mut err {
                        let partial = progress.finish("unknown", None);
                        unknown.message = format!(
                            "{}; place_sliced_order: slice {} of {} has an unknown outcome; {} slice(s) placed ({} of \
                             {}), nothing more was sent; check orders() before sending anything again",
                            unknown.message,
                            partial.order_ids.len().saturating_add(1),
                            partial.slice_quantities.len(),
                            partial.order_ids.len(),
                            partial.placed_quantity,
                            partial.requested_quantity,
                        );
                        unknown.sliced_result = Some(partial);
                        return Err(err);
                    }
                    let word = format!("stopped ({})", err.contract_name());
                    return Ok(progress.finish(&word, Some(err)));
                }
            }
        }
        Ok(progress.finish("complete", None))
    }

    /// The slices and every refusal after the reads: the plan, the disclosed quantity, the order rate limits (the
    /// configuration, then the room in the current minute, read only) and `place_order`'s own checks on the first
    /// slice. Nothing is sent when one fails.
    fn slice_plan(
        &self,
        params: &PlaceSlicedOrderParams,
        quantity: i64,
        lot: i64,
        info: &SecurityInfo,
        max_slices: u32,
    ) -> Result<Vec<i64>, Error> {
        if info.lot_size.is_some_and(|ls| ls != lot) {
            return Err(Error::validation(
                "",
                "value_error",
                "the lot size of security_info() differs from the script master's (stale data; refresh with \
                 download_instruments and force)",
            ));
        }
        let plan = plan_slices(
            quantity,
            lot,
            info.frzqty,
            params.max_slice_quantity,
            max_slices,
        )?;
        check_disclosed(params.order.disclosed_quantity, &plan)?;
        let config = &self.inner.config;
        check_rate_fit(plan.count(), config)?;
        let limiter = &self.inner.limiter;
        let wait = limiter.wait_for(RateGroup::Orders, plan.count(), MINUTE);
        if let Some(wait) = room_refusal(wait, config) {
            return Err(limiter.minute_refusal(RateGroup::Orders, "PlaceOrder", wait));
        }
        let sizes = plan.sizes();
        if let Some(&first) = sizes.first() {
            place_order_payload(
                self.client_id(),
                config.algo_id.as_ref(),
                &params.slice(first),
            )?;
        }
        Ok(sizes)
    }
}

/// Refuses bad sizes, a blank trading symbol and an unknown exchange before any request; the exchange and the
/// quantity when they pass.
fn check_arguments(
    params: &PlaceSlicedOrderParams,
    max_slices: u32,
) -> Result<(Exchange, i64), Error> {
    let p = &params.order;
    let Some(quantity) = p.quantity else {
        return Err(Error::validation("qty", "missing", "quantity is required"));
    };
    if quantity < 1 {
        return Err(Error::validation(
            "qty",
            "greater_than_equal",
            "quantity must be at least 1",
        ));
    }
    if max_slices < 1 {
        return Err(Error::validation(
            "",
            "value_error",
            "max_slices must be at least 1",
        ));
    }
    if params.max_slice_quantity.is_some_and(|q| q < 1) {
        return Err(Error::validation(
            "",
            "value_error",
            "max_slice_quantity must be at least 1",
        ));
    }
    if p.tradingsymbol
        .as_deref()
        .is_none_or(|s| py_strip(s).is_empty())
    {
        return Err(Error::validation(
            "tsym",
            "string_pattern_mismatch",
            "trading symbol must be a non-blank string",
        ));
    }
    match &p.exchange {
        Some(exchange) if exchange.is_known() => Ok((exchange.clone(), quantity)),
        Some(_) => Err(Error::validation("exch", "enum", "unknown exchange")),
        None => Err(Error::validation("exch", "missing", "exchange is required")),
    }
}

/// The script-master row's `Token` (trimmed, non-blank) and `LotSize` (a whole number of at least 1); a missing row or
/// an unusable token or lot size is refused. The messages name the exchange, never the symbol.
fn contract(row: Option<&InstrumentRow>, exchange: &str) -> Result<(String, i64), Error> {
    let Some(row) = row else {
        return Err(Error::validation(
            "",
            "value_error",
            &format!("the trading symbol is not in the {exchange} script master"),
        ));
    };
    let token = py_strip(row.get("Token").unwrap_or(""));
    let lot = parse_decimal_text(py_strip(row.get("LotSize").unwrap_or("")))
        .map(|d| d.normalize())
        .filter(|d| d.scale() == 0)
        .and_then(|d| i64::try_from(d.mantissa()).ok())
        .filter(|lot| *lot >= 1);
    match lot {
        Some(lot) if !token.is_empty() => Ok((token.to_owned(), lot)),
        _ => Err(Error::validation(
            "",
            "value_error",
            &format!(
                "the trading symbol has no usable token or lot size in the {exchange} script master"
            ),
        )),
    }
}

/// The slices of one `place_sliced_order` call and the ids acknowledged so far. Armed while the slices go out: when
/// the call is dropped before it finishes, its drop logs the interrupted summary.
struct SliceProgress {
    requested: i64,
    plan: Vec<i64>,
    ids: Vec<String>,
    armed: bool,
}

impl SliceProgress {
    fn new(requested: i64, plan: Vec<i64>) -> Self {
        Self {
            requested,
            plan,
            ids: Vec::new(),
            armed: true,
        }
    }

    /// The next slice to send, or `None` when every slice was placed.
    fn next_slice(&self) -> Option<i64> {
        self.plan.get(self.ids.len()).copied()
    }

    /// The result so far, with `error`.
    fn result(&self, error: Option<Error>) -> SlicedOrderResult {
        let placed: i64 = self.plan.iter().take(self.ids.len()).sum();
        SlicedOrderResult {
            requested_quantity: self.requested,
            slice_quantities: self.plan.clone(),
            order_ids: self.ids.clone(),
            placed_quantity: placed,
            unsent_quantity: self.requested.saturating_sub(placed),
            complete: self.ids.len() == self.plan.len(),
            error,
        }
    }

    /// Ends the call: the result with `error`, its summary logged under `word`; the drop then logs nothing.
    fn finish(&mut self, word: &str, error: Option<Error>) -> SlicedOrderResult {
        self.armed = false;
        let result = self.result(error);
        summary(word, &result);
        result
    }
}

impl Drop for SliceProgress {
    fn drop(&mut self) {
        if self.armed {
            summary("interrupted (dropped)", &self.result(None));
        }
    }
}

/// The summary line on `tradesmart.orders` (counts and quantities only): INFO for a complete call, else WARNING.
fn summary(word: &str, r: &SlicedOrderResult) {
    let text = SafeText::owned(format!(
        "place_sliced_order {word}: {}/{} slices placed, quantity {} placed, {} unsent",
        r.order_ids.len(),
        r.slice_quantities.len(),
        r.placed_quantity,
        r.unsent_quantity
    ));
    if r.complete && r.error.is_none() && word == "complete" {
        ts_info!(T_ORDERS, text);
    } else {
        ts_warn!(T_ORDERS, text);
    }
}
