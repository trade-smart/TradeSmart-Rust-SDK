//! The parameters of the order, GTT and OCO writes and of `order_margin` (contract §2.4, §2.8, §2.9).
//! `new(...)` takes the identity of the order (exchange, symbol, side, product, order type, alert
//! type) and at most one number, the quantity, so no two number-like arguments sit side by side where a swap would
//! still compile. Every price, trigger value and tag is a named setter. A required value left unset is refused at the
//! call (`Error::RequestValidation`, kind `missing`, naming the wire key), and nothing is sent. Nothing is checked
//! here: the call validates every value before anything is sent (an invalid one is `Error::RequestValidation`,
//! naming the wire key, never the value).
//!
//! `Debug` on these types shows the caller's own values (symbol, prices, tag): they are yours to print. The SDK never
//! logs a params value.

use crate::models::{
    Exchange, GttAlertType, GttValidity, OrderType, Product, TransactionType, Validity,
};
use crate::price::Price;

/// The parameters of [`AsyncTradeSmart::place_order`](crate::AsyncTradeSmart::place_order) (contract §2.4).
///
/// `new` takes the exchange, the trading symbol, the quantity (in trade units, a whole multiple of the lot size), the
/// side, the product and the order type. A `LIMIT` or `SL` order needs a [`price`](Self::price) above 0; a `MARKET`
/// or `SL_M` order without one is sent with price `0`. `SL` and `SL_M` need a [`trigger_price`](Self::trigger_price)
/// above 0. Give every order a unique [`tag`](Self::tag): after an `Error::OrderStatusUnknown` it is how you find the
/// order in `orders()`.
///
/// ```
/// use tradesmart::{Exchange, OrderType, PlaceOrderParams, Price, Product, TransactionType};
///
/// let params = PlaceOrderParams::new(Exchange::Nse, "RELIANCE-EQ", 1, TransactionType::Buy, Product::Mis, OrderType::Limit)
///     .price(Price::text("2500.05"))
///     .tag("my-order-1");
/// # let _ = params;
/// ```
///
/// `Debug` shows your own values (symbol, prices, tag); the SDK never logs a params value.
#[derive(Debug, Clone)]
pub struct PlaceOrderParams {
    pub(crate) exchange: Option<Exchange>,
    pub(crate) tradingsymbol: Option<String>,
    pub(crate) quantity: Option<i64>,
    pub(crate) transaction_type: Option<TransactionType>,
    pub(crate) product: Option<Product>,
    pub(crate) order_type: Option<OrderType>,
    pub(crate) price: Option<Price>,
    pub(crate) trigger_price: Option<Price>,
    pub(crate) validity: Option<Validity>,
    pub(crate) disclosed_quantity: Option<i64>,
    pub(crate) amo: bool,
    pub(crate) tag: Option<String>,
    pub(crate) book_loss_price: Option<Price>,
    pub(crate) book_profit_price: Option<Price>,
    pub(crate) trail_price: Option<Price>,
    pub(crate) market_protection: Option<Price>,
    pub(crate) algo_id: Option<String>,
}

impl PlaceOrderParams {
    /// An order of `quantity` `tradingsymbol` on `exchange`: `transaction_type` (buy or sell), `product` and
    /// `order_type`; validity `DAY`, not an AMO.
    pub fn new(
        exchange: Exchange,
        tradingsymbol: impl Into<String>,
        quantity: i64,
        transaction_type: TransactionType,
        product: Product,
        order_type: OrderType,
    ) -> Self {
        Self {
            exchange: Some(exchange),
            tradingsymbol: Some(tradingsymbol.into()),
            quantity: Some(quantity),
            transaction_type: Some(transaction_type),
            product: Some(product),
            order_type: Some(order_type),
            price: None,
            trigger_price: None,
            validity: None,
            disclosed_quantity: None,
            amo: false,
            tag: None,
            book_loss_price: None,
            book_profit_price: None,
            trail_price: None,
            market_protection: None,
            algo_id: None,
        }
    }

    /// The limit price (`prc`): at least 0, above 0 for `LIMIT` and `SL`.
    #[must_use]
    pub fn price(mut self, price: impl Into<Price>) -> Self {
        self.price = Some(price.into());
        self
    }

    /// The trigger price (`trgprc`) of an `SL` or `SL_M` order, above 0; refused for the other order types.
    #[must_use]
    pub fn trigger_price(mut self, trigger_price: impl Into<Price>) -> Self {
        self.trigger_price = Some(trigger_price.into());
        self
    }

    /// The validity (`ret`); `DAY` when not set.
    #[must_use]
    pub fn validity(mut self, validity: Validity) -> Self {
        self.validity = Some(validity);
        self
    }

    /// The disclosed quantity (`dscqty`): at least 0 and at most the quantity.
    #[must_use]
    pub fn disclosed_quantity(mut self, disclosed_quantity: i64) -> Self {
        self.disclosed_quantity = Some(disclosed_quantity);
        self
    }

    /// Whether the order is an after-market order (`amo`, sent as `Yes` or `No`); `false` when not set.
    #[must_use]
    pub fn amo(mut self, amo: bool) -> Self {
        self.amo = amo;
        self
    }

    /// Your tag for the order (`remarks`), sent as given. Make it unique per order: it finds the order in `orders()`
    /// after an unknown outcome.
    #[must_use]
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.tag = Some(tag.into());
        self
    }

    /// The stop-loss distance of a cover or bracket order (`blprc`), at least 0; required for `CO` and `BO`, refused
    /// for the other products.
    #[must_use]
    pub fn book_loss_price(mut self, price: impl Into<Price>) -> Self {
        self.book_loss_price = Some(price.into());
        self
    }

    /// The target distance of a bracket order (`bpprc`), at least 0; required for `BO`, refused for the other
    /// products.
    #[must_use]
    pub fn book_profit_price(mut self, price: impl Into<Price>) -> Self {
        self.book_profit_price = Some(price.into());
        self
    }

    /// The trailing distance of a cover or bracket order (`trailprc`), at least 0; refused for the other products.
    #[must_use]
    pub fn trail_price(mut self, price: impl Into<Price>) -> Self {
        self.trail_price = Some(price.into());
        self
    }

    /// The market protection (`mkt_protection`), at least 0.
    #[must_use]
    pub fn market_protection(mut self, protection: impl Into<Price>) -> Self {
        self.market_protection = Some(protection.into());
        self
    }

    /// The algo id for this order (`algo_id`, a non-blank string), instead of [`ClientConfig::algo_id`](crate::ClientConfig::algo_id).
    #[must_use]
    pub fn algo_id(mut self, algo_id: impl Into<String>) -> Self {
        self.algo_id = Some(algo_id.into());
        self
    }
}

/// The parameters of [`AsyncTradeSmart::modify_order`](crate::AsyncTradeSmart::modify_order) (contract §2.4): the
/// whole order as it should be.
///
/// `new` takes the exchange, the trading symbol, the quantity, the order type and the product. A `LIMIT` or `SL`
/// order needs a [`price`](Self::price) above 0 (a `MARKET` or `SL_M` order without one is sent with price `0`).
/// The validity is sent only when set.
///
/// `Debug` shows your own values (symbol, prices, tag); the SDK never logs a params value.
#[derive(Debug, Clone)]
pub struct ModifyOrderParams {
    pub(crate) exchange: Option<Exchange>,
    pub(crate) tradingsymbol: Option<String>,
    pub(crate) quantity: Option<i64>,
    pub(crate) order_type: Option<OrderType>,
    pub(crate) product: Option<Product>,
    pub(crate) price: Option<Price>,
    pub(crate) trigger_price: Option<Price>,
    pub(crate) validity: Option<Validity>,
    pub(crate) tag: Option<String>,
    pub(crate) book_loss_price: Option<Price>,
    pub(crate) book_profit_price: Option<Price>,
    pub(crate) trail_price: Option<Price>,
    pub(crate) algo_id: Option<String>,
}

impl ModifyOrderParams {
    /// The order as `quantity` `tradingsymbol` on `exchange`, of `order_type` and `product`.
    pub fn new(
        exchange: Exchange,
        tradingsymbol: impl Into<String>,
        quantity: i64,
        order_type: OrderType,
        product: Product,
    ) -> Self {
        Self {
            exchange: Some(exchange),
            tradingsymbol: Some(tradingsymbol.into()),
            quantity: Some(quantity),
            order_type: Some(order_type),
            product: Some(product),
            price: None,
            trigger_price: None,
            validity: None,
            tag: None,
            book_loss_price: None,
            book_profit_price: None,
            trail_price: None,
            algo_id: None,
        }
    }

    /// The limit price (`prc`): at least 0, above 0 for `LIMIT` and `SL`. A price read from a reply (a `Decimal`)
    /// is sent with its own digits: `101.10` stays `101.10`.
    #[must_use]
    pub fn price(mut self, price: impl Into<Price>) -> Self {
        self.price = Some(price.into());
        self
    }

    /// The trigger price (`trgprc`) of an `SL` or `SL_M` order, above 0; refused for the other order types.
    #[must_use]
    pub fn trigger_price(mut self, trigger_price: impl Into<Price>) -> Self {
        self.trigger_price = Some(trigger_price.into());
        self
    }

    /// The validity (`ret`); not sent when not set.
    #[must_use]
    pub fn validity(mut self, validity: Validity) -> Self {
        self.validity = Some(validity);
        self
    }

    /// Your tag (`remarks`), sent as given.
    #[must_use]
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.tag = Some(tag.into());
        self
    }

    /// The stop-loss distance of a cover or bracket order (`blprc`), at least 0; refused for the other products.
    #[must_use]
    pub fn book_loss_price(mut self, price: impl Into<Price>) -> Self {
        self.book_loss_price = Some(price.into());
        self
    }

    /// The target distance of a bracket order (`bpprc`), at least 0; refused for the other products.
    #[must_use]
    pub fn book_profit_price(mut self, price: impl Into<Price>) -> Self {
        self.book_profit_price = Some(price.into());
        self
    }

    /// The trailing distance of a cover or bracket order (`trailprc`), at least 0; refused for the other products.
    #[must_use]
    pub fn trail_price(mut self, price: impl Into<Price>) -> Self {
        self.trail_price = Some(price.into());
        self
    }

    /// The algo id for this call (`algo_id`, a non-blank string), instead of [`ClientConfig::algo_id`](crate::ClientConfig::algo_id).
    #[must_use]
    pub fn algo_id(mut self, algo_id: impl Into<String>) -> Self {
        self.algo_id = Some(algo_id.into());
        self
    }
}

/// The parameters of [`AsyncTradeSmart::order_margin`](crate::AsyncTradeSmart::order_margin) (contract §2.3): the
/// order whose margin to compute. Every order type is accepted; the server decides.
///
/// `Debug` shows your own values (symbol, prices, tag); the SDK never logs a params value.
#[derive(Debug, Clone)]
pub struct OrderMarginParams {
    pub(crate) exchange: Option<Exchange>,
    pub(crate) tradingsymbol: Option<String>,
    pub(crate) quantity: Option<i64>,
    pub(crate) price: Option<Price>,
    pub(crate) product: Option<Product>,
    pub(crate) transaction_type: Option<TransactionType>,
    pub(crate) order_type: Option<OrderType>,
    pub(crate) trigger_price: Option<Price>,
    pub(crate) book_loss_price: Option<Price>,
    pub(crate) order_id: Option<String>,
    pub(crate) sno_number: Option<String>,
}

impl OrderMarginParams {
    /// The margin of an order of `quantity` `tradingsymbol` on `exchange`, with `product`, `transaction_type` and
    /// `order_type`. Set its [`price`](Self::price): the call refuses the parameters without one.
    pub fn new(
        exchange: Exchange,
        tradingsymbol: impl Into<String>,
        quantity: i64,
        product: Product,
        transaction_type: TransactionType,
        order_type: OrderType,
    ) -> Self {
        Self {
            exchange: Some(exchange),
            tradingsymbol: Some(tradingsymbol.into()),
            quantity: Some(quantity),
            price: None,
            product: Some(product),
            transaction_type: Some(transaction_type),
            order_type: Some(order_type),
            trigger_price: None,
            book_loss_price: None,
            order_id: None,
            sno_number: None,
        }
    }

    /// The price (`prc`), at least 0; **required** (unset, the call refuses the parameters with `prc` missing).
    #[must_use]
    pub fn price(mut self, price: impl Into<Price>) -> Self {
        self.price = Some(price.into());
        self
    }

    /// The trigger price (`trgprc`), at least 0.
    #[must_use]
    pub fn trigger_price(mut self, trigger_price: impl Into<Price>) -> Self {
        self.trigger_price = Some(trigger_price.into());
        self
    }

    /// The book loss price (`blprc`), at least 0.
    #[must_use]
    pub fn book_loss_price(mut self, price: impl Into<Price>) -> Self {
        self.book_loss_price = Some(price.into());
        self
    }

    /// The id of an existing order (`norenordno`), to compute the margin of a change to it.
    #[must_use]
    pub fn order_id(mut self, order_id: impl Into<String>) -> Self {
        self.order_id = Some(order_id.into());
        self
    }

    /// The `snonum` of a cover or bracket order's leg.
    #[must_use]
    pub fn sno_number(mut self, sno_number: impl Into<String>) -> Self {
        self.sno_number = Some(sno_number.into());
        self
    }
}

/// The GTT fields shared by place and modify.
#[derive(Debug, Clone)]
pub(crate) struct GttFields {
    pub(crate) exchange: Option<Exchange>,
    pub(crate) tradingsymbol: Option<String>,
    pub(crate) alert_type: Option<GttAlertType>,
    pub(crate) trigger_value: Option<Price>,
    pub(crate) quantity: Option<i64>,
    pub(crate) transaction_type: Option<TransactionType>,
    pub(crate) product: Option<Product>,
    pub(crate) order_type: Option<OrderType>,
    pub(crate) tag: Option<String>,
    pub(crate) price: Option<Price>,
    pub(crate) trigger_price: Option<Price>,
    pub(crate) validity: Option<Validity>,
    pub(crate) alert_validity: Option<GttValidity>,
    pub(crate) disclosed_quantity: Option<i64>,
}

/// The parameters of [`AsyncTradeSmart::place_gtt`](crate::AsyncTradeSmart::place_gtt) (contract §2.8).
///
/// A GTT is held on TradeSmart's server: when the value its `alert_type` watches crosses the
/// [`trigger_value`](Self::trigger_value), the server sends the order the other fields describe. **A GTT whose
/// condition is already true when it is placed fires at once.** `new` takes the exchange (NSE, NFO, BSE, BFO or MCX),
/// the trading symbol, the alert type (not the OCO codes: use [`PlaceOcoParams`]), the quantity, the side, the product
/// (CNC, NRML or CO) and the order type. Two setters are **required**: [`trigger_value`](Self::trigger_value) (`d`,
/// any finite number) and [`tag`](Self::tag) (`remarks`, a non-blank text: it finds the GTT in `pending_gtts()` after
/// an unknown outcome); left unset, the call refuses the parameters as missing and sends nothing. Validity `DAY` and
/// alert validity `GTT` unless set.
///
/// ```
/// use tradesmart::{Exchange, GttAlertType, OrderType, PlaceGttParams, Price, Product, TransactionType};
///
/// let params = PlaceGttParams::new(
///     Exchange::Nse, "INFY-EQ", GttAlertType::LtpBelow, 1, TransactionType::Buy, Product::Cnc, OrderType::Limit,
/// )
/// .trigger_value(Price::text("1500"))
/// .price(Price::text("1500"))
/// .tag("buy-infy-below-1500");
/// # let _ = params;
/// ```
///
/// `Debug` shows your own values (symbol, prices, tag); the SDK never logs a params value.
#[derive(Debug, Clone)]
pub struct PlaceGttParams(pub(crate) GttFields);

/// The GTT fields of `new`, the rest unset.
fn gtt_fields(
    exchange: Exchange,
    tradingsymbol: String,
    alert_type: GttAlertType,
    quantity: i64,
    transaction_type: TransactionType,
    product: Product,
    order_type: OrderType,
) -> GttFields {
    GttFields {
        exchange: Some(exchange),
        tradingsymbol: Some(tradingsymbol),
        alert_type: Some(alert_type),
        trigger_value: None,
        quantity: Some(quantity),
        transaction_type: Some(transaction_type),
        product: Some(product),
        order_type: Some(order_type),
        tag: None,
        price: None,
        trigger_price: None,
        validity: None,
        alert_validity: None,
        disclosed_quantity: None,
    }
}

impl PlaceGttParams {
    /// A GTT on `quantity` `tradingsymbol` that, when `alert_type` crosses the trigger value, places the order.
    pub fn new(
        exchange: Exchange,
        tradingsymbol: impl Into<String>,
        alert_type: GttAlertType,
        quantity: i64,
        transaction_type: TransactionType,
        product: Product,
        order_type: OrderType,
    ) -> Self {
        Self(gtt_fields(
            exchange,
            tradingsymbol.into(),
            alert_type,
            quantity,
            transaction_type,
            product,
            order_type,
        ))
    }

    /// The value the alert type watches for (`d`): any finite number (a % change can be negative). **Required.** Not
    /// the order's [`trigger_price`](Self::trigger_price).
    #[must_use]
    pub fn trigger_value(mut self, trigger_value: impl Into<Price>) -> Self {
        self.0.trigger_value = Some(trigger_value.into());
        self
    }

    /// Your tag (`remarks`), a non-blank text. **Required**: it finds the GTT in `pending_gtts()` after an unknown
    /// outcome.
    #[must_use]
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.0.tag = Some(tag.into());
        self
    }

    /// The order's limit price (`prc`), as [`PlaceOrderParams::price`].
    #[must_use]
    pub fn price(mut self, price: impl Into<Price>) -> Self {
        self.0.price = Some(price.into());
        self
    }

    /// The order's stop-loss trigger price (`trgprc`), as [`PlaceOrderParams::trigger_price`]; not the GTT's
    /// trigger value.
    #[must_use]
    pub fn trigger_price(mut self, trigger_price: impl Into<Price>) -> Self {
        self.0.trigger_price = Some(trigger_price.into());
        self
    }

    /// The order's validity (`ret`); `DAY` when not set.
    #[must_use]
    pub fn validity(mut self, validity: Validity) -> Self {
        self.0.validity = Some(validity);
        self
    }

    /// How long the GTT lives (`validity`): `GTT` (until it fires or is cancelled; the default) or `DAY`.
    #[must_use]
    pub fn alert_validity(mut self, alert_validity: GttValidity) -> Self {
        self.0.alert_validity = Some(alert_validity);
        self
    }

    /// The order's disclosed quantity (`dscqty`): at least 0 and at most the quantity.
    #[must_use]
    pub fn disclosed_quantity(mut self, disclosed_quantity: i64) -> Self {
        self.0.disclosed_quantity = Some(disclosed_quantity);
        self
    }
}

/// The parameters of [`AsyncTradeSmart::modify_gtt`](crate::AsyncTradeSmart::modify_gtt) (contract §2.8): the whole
/// GTT again, every field sent.
///
/// `new` takes the same fields as [`PlaceGttParams::new`]. Required setters: [`trigger_value`](Self::trigger_value),
/// [`tag`](Self::tag), and, with **no default**, [`validity`](Self::validity) and
/// [`alert_validity`](Self::alert_validity), so a modify never silently turns a `DAY` GTT into a `GTT` one; left unset,
/// each is refused as missing and nothing is sent. A modify that makes the condition true fires the GTT at once. Pass
/// the disclosed quantity again to keep it.
///
/// `Debug` shows your own values (symbol, prices, tag); the SDK never logs a params value.
#[derive(Debug, Clone)]
pub struct ModifyGttParams(pub(crate) GttFields);

impl ModifyGttParams {
    /// The GTT as it should be: `quantity` `tradingsymbol`, firing when `alert_type` crosses the trigger value.
    pub fn new(
        exchange: Exchange,
        tradingsymbol: impl Into<String>,
        alert_type: GttAlertType,
        quantity: i64,
        transaction_type: TransactionType,
        product: Product,
        order_type: OrderType,
    ) -> Self {
        Self(gtt_fields(
            exchange,
            tradingsymbol.into(),
            alert_type,
            quantity,
            transaction_type,
            product,
            order_type,
        ))
    }

    /// The value the alert type watches for (`d`), any finite number. **Required.**
    #[must_use]
    pub fn trigger_value(mut self, trigger_value: impl Into<Price>) -> Self {
        self.0.trigger_value = Some(trigger_value.into());
        self
    }

    /// Your tag (`remarks`), a non-blank text. **Required.**
    #[must_use]
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.0.tag = Some(tag.into());
        self
    }

    /// The order's validity (`ret`). **Required** (no default on a modify).
    #[must_use]
    pub fn validity(mut self, validity: Validity) -> Self {
        self.0.validity = Some(validity);
        self
    }

    /// How long the GTT lives (`validity`): `GTT` or `DAY`. **Required** (no default on a modify).
    #[must_use]
    pub fn alert_validity(mut self, alert_validity: GttValidity) -> Self {
        self.0.alert_validity = Some(alert_validity);
        self
    }

    /// The order's limit price (`prc`), as [`PlaceOrderParams::price`].
    #[must_use]
    pub fn price(mut self, price: impl Into<Price>) -> Self {
        self.0.price = Some(price.into());
        self
    }

    /// The order's stop-loss trigger price (`trgprc`), as [`PlaceOrderParams::trigger_price`].
    #[must_use]
    pub fn trigger_price(mut self, trigger_price: impl Into<Price>) -> Self {
        self.0.trigger_price = Some(trigger_price.into());
        self
    }

    /// The order's disclosed quantity (`dscqty`): at least 0 and at most the quantity.
    #[must_use]
    pub fn disclosed_quantity(mut self, disclosed_quantity: i64) -> Self {
        self.0.disclosed_quantity = Some(disclosed_quantity);
        self
    }
}

/// One side of an OCO request (contract §2.9): the trigger value that fires it and the order it then places.
///
/// Build it with `new()` (or `default()`) and setters. The [`trigger_value`](Self::trigger_value) (a finite number
/// above 0) is **required**: left unset, the call refuses the OCO as missing (`oivariable`, `0` or `1`, `d`). The
/// order type is `LIMIT` unless set; a `LIMIT` or `SL` leg needs a [`price`](Self::price) above 0 (a `MARKET` or
/// `SL_M` leg without one is sent with price `0`); an `SL` or `SL_M` leg needs a
/// [`trigger_price`](Self::trigger_price) above 0 (the stop-loss trigger of the leg's order, not the OCO trigger
/// value).
///
/// `Debug` shows your own values (symbol, prices, tag); the SDK never logs a params value.
#[derive(Debug, Clone, Default)]
pub struct OcoLeg {
    pub(crate) trigger_value: Option<Price>,
    pub(crate) price: Option<Price>,
    pub(crate) order_type: Option<OrderType>,
    pub(crate) trigger_price: Option<Price>,
}

impl OcoLeg {
    /// A leg with nothing set: set its trigger value, and its price unless it is a `MARKET` or `SL_M` leg.
    pub fn new() -> Self {
        Self::default()
    }

    /// The last price that fires the leg (`d` of its `oivariable` item), above 0. **Required.**
    #[must_use]
    pub fn trigger_value(mut self, trigger_value: impl Into<Price>) -> Self {
        self.trigger_value = Some(trigger_value.into());
        self
    }

    /// The leg's limit price (`prc`).
    #[must_use]
    pub fn price(mut self, price: impl Into<Price>) -> Self {
        self.price = Some(price.into());
        self
    }

    /// The leg's order type (`prctyp`); `LIMIT` when not set.
    #[must_use]
    pub fn order_type(mut self, order_type: OrderType) -> Self {
        self.order_type = Some(order_type);
        self
    }

    /// The leg order's stop-loss trigger price (`trgprc`), for `SL` and `SL_M` only.
    #[must_use]
    pub fn trigger_price(mut self, trigger_price: impl Into<Price>) -> Self {
        self.trigger_price = Some(trigger_price.into());
        self
    }
}

/// The OCO fields shared by place and modify.
#[derive(Debug, Clone)]
pub(crate) struct OcoFields {
    pub(crate) exchange: Option<Exchange>,
    pub(crate) tradingsymbol: Option<String>,
    pub(crate) transaction_type: Option<TransactionType>,
    pub(crate) quantity: Option<i64>,
    pub(crate) product: Option<Product>,
    pub(crate) stop_loss: Option<OcoLeg>,
    pub(crate) target: Option<OcoLeg>,
    pub(crate) tag: Option<String>,
    pub(crate) validity: Option<Validity>,
    pub(crate) alert_validity: Option<GttValidity>,
}

impl OcoFields {
    fn new(
        exchange: Exchange,
        tradingsymbol: String,
        transaction_type: TransactionType,
        quantity: i64,
        product: Product,
        stop_loss: OcoLeg,
        target: OcoLeg,
    ) -> Self {
        Self {
            exchange: Some(exchange),
            tradingsymbol: Some(tradingsymbol),
            transaction_type: Some(transaction_type),
            quantity: Some(quantity),
            product: Some(product),
            stop_loss: Some(stop_loss),
            target: Some(target),
            tag: None,
            validity: None,
            alert_validity: None,
        }
    }
}

/// The parameters of [`AsyncTradeSmart::place_oco`](crate::AsyncTradeSmart::place_oco) (contract §2.9).
///
/// An OCO (one cancels the other) is a multi-day exit of one position: a stop-loss and a target wait on TradeSmart's
/// server behind their own trigger values; when the last price reaches one, its order is sent and the other is
/// cancelled. **A trigger already crossed when the OCO is placed may fire at once.** `new` takes the exchange (NSE,
/// NFO, BSE, BFO or MCX), the trading symbol, the side (`BUY` closes a short: the stop-loss trigger must be above the
/// target's; `SELL` closes a long: below), the quantity, the product (CNC, NRML or CO) and the two legs. Validity
/// `DAY` and alert validity `GTT` unless set; the tag, when set, goes to both legs.
///
/// `Debug` shows your own values (symbol, prices, tag); the SDK never logs a params value.
#[derive(Debug, Clone)]
pub struct PlaceOcoParams(pub(crate) OcoFields);

impl PlaceOcoParams {
    /// An OCO on `quantity` `tradingsymbol` with the legs `stop_loss` and `target`.
    pub fn new(
        exchange: Exchange,
        tradingsymbol: impl Into<String>,
        transaction_type: TransactionType,
        quantity: i64,
        product: Product,
        stop_loss: OcoLeg,
        target: OcoLeg,
    ) -> Self {
        Self(OcoFields::new(
            exchange,
            tradingsymbol.into(),
            transaction_type,
            quantity,
            product,
            stop_loss,
            target,
        ))
    }

    /// Your tag (`remarks` of both legs), a non-blank text.
    #[must_use]
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.0.tag = Some(tag.into());
        self
    }

    /// The legs' validity (`ret`); `DAY` when not set.
    #[must_use]
    pub fn validity(mut self, validity: Validity) -> Self {
        self.0.validity = Some(validity);
        self
    }

    /// How long the OCO lives (`validity`): `GTT` (the default) or `DAY`.
    #[must_use]
    pub fn alert_validity(mut self, alert_validity: GttValidity) -> Self {
        self.0.alert_validity = Some(alert_validity);
        self
    }
}

/// The parameters of [`AsyncTradeSmart::modify_oco`](crate::AsyncTradeSmart::modify_oco) (contract §2.9): the whole
/// OCO again.
///
/// `new` takes the same fields as [`PlaceOcoParams::new`]. The [`validity`](Self::validity) and the
/// [`alert_validity`](Self::alert_validity) are **required** setters with no default, so a modify never silently turns
/// a `DAY` OCO into a `GTT` one; left unset, each is refused as missing and nothing is sent.
///
/// `Debug` shows your own values (symbol, prices, tag); the SDK never logs a params value.
#[derive(Debug, Clone)]
pub struct ModifyOcoParams(pub(crate) OcoFields);

impl ModifyOcoParams {
    /// The OCO as it should be: `quantity` `tradingsymbol` with the legs `stop_loss` and `target`.
    pub fn new(
        exchange: Exchange,
        tradingsymbol: impl Into<String>,
        transaction_type: TransactionType,
        quantity: i64,
        product: Product,
        stop_loss: OcoLeg,
        target: OcoLeg,
    ) -> Self {
        Self(OcoFields::new(
            exchange,
            tradingsymbol.into(),
            transaction_type,
            quantity,
            product,
            stop_loss,
            target,
        ))
    }

    /// The legs' validity (`ret`). **Required** (no default on a modify).
    #[must_use]
    pub fn validity(mut self, validity: Validity) -> Self {
        self.0.validity = Some(validity);
        self
    }

    /// How long the OCO lives (`validity`): `GTT` or `DAY`. **Required** (no default on a modify).
    #[must_use]
    pub fn alert_validity(mut self, alert_validity: GttValidity) -> Self {
        self.0.alert_validity = Some(alert_validity);
        self
    }

    /// Your tag (`remarks` of both legs), a non-blank text.
    #[must_use]
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.0.tag = Some(tag.into());
        self
    }
}

/// Builds the params of a conformance vector's arguments (the contract's parameter names), so a vector can
/// leave out a parameter that `new(...)` requires: the call then refuses it as missing. A value of a JSON type the
/// parameter's Rust type cannot hold is a panic (such cases are pinned skips).
#[cfg(test)]
#[allow(clippy::panic, clippy::unwrap_used)]
pub(crate) struct ParamsBuilder<'a>(&'a crate::raw::RawObject);

#[cfg(test)]
#[allow(clippy::panic, clippy::unwrap_used)]
impl<'a> ParamsBuilder<'a> {
    /// The builder of `args`.
    pub(crate) fn from_vector(args: &'a crate::raw::RawObject) -> Self {
        Self(args)
    }

    fn get(&self, key: &str) -> Option<&'a crate::raw::RawValue> {
        match self.0.get(key) {
            None | Some(crate::raw::RawValue::Null) => None,
            Some(v) => Some(v),
        }
    }

    /// A text argument; absent is `""`.
    pub(crate) fn text(&self, key: &str) -> &'a str {
        self.opt_text(key).unwrap_or("")
    }

    fn opt_text(&self, key: &str) -> Option<&'a str> {
        match self.get(key) {
            None => None,
            Some(crate::raw::RawValue::String(s)) => Some(s),
            Some(other) => panic!("argument {key} is {other:?}, want text (a pinned skip)"),
        }
    }

    fn opt_int(&self, key: &str) -> Option<i64> {
        match self.get(key) {
            None => None,
            Some(crate::raw::RawValue::Number(n)) => Some(n.as_str().parse().unwrap()),
            Some(other) => panic!("argument {key} is {other:?}, want an integer (a pinned skip)"),
        }
    }

    fn opt_bool(&self, key: &str) -> bool {
        match self.get(key) {
            None => false,
            Some(crate::raw::RawValue::Bool(b)) => *b,
            Some(other) => panic!("argument {key} is {other:?}, want a boolean"),
        }
    }

    /// A price argument: text through [`Price::text`], an integer through `From<i64>`, any other number through
    /// [`Price::from_f64`] (what a caller holds a JSON number like `2000.05` as).
    #[allow(clippy::float_arithmetic)]
    fn opt_price(&self, key: &str) -> Option<Price> {
        match self.get(key) {
            None => None,
            Some(crate::raw::RawValue::String(s)) => Some(Price::text(s.as_str())),
            Some(crate::raw::RawValue::Number(n)) => Some(match n.as_str().parse::<i64>() {
                Ok(i) => Price::from(i),
                Err(_) => Price::from_f64(n.as_str().parse::<f64>().unwrap()),
            }),
            Some(other) => panic!("argument {key} is {other:?}, want a price (a pinned skip)"),
        }
    }

    fn opt_enum<E: std::str::FromStr<Err = std::convert::Infallible>>(
        &self,
        key: &str,
    ) -> Option<E> {
        self.opt_text(key).map(|s| s.parse().unwrap())
    }

    /// An enum argument that must be given (`exit_order`'s product).
    pub(crate) fn product(&self, key: &str) -> Product {
        self.opt_enum(key).unwrap()
    }

    pub(crate) fn place_order(&self) -> PlaceOrderParams {
        PlaceOrderParams {
            exchange: self.opt_enum("exchange"),
            tradingsymbol: self.opt_text("tradingsymbol").map(str::to_owned),
            quantity: self.opt_int("quantity"),
            transaction_type: self.opt_enum("transaction_type"),
            product: self.opt_enum("product"),
            order_type: self.opt_enum("order_type"),
            price: self.opt_price("price"),
            trigger_price: self.opt_price("trigger_price"),
            validity: self.opt_enum("validity"),
            disclosed_quantity: self.opt_int("disclosed_quantity"),
            amo: self.opt_bool("amo"),
            tag: self.opt_text("tag").map(str::to_owned),
            book_loss_price: self.opt_price("book_loss_price"),
            book_profit_price: self.opt_price("book_profit_price"),
            trail_price: self.opt_price("trail_price"),
            market_protection: self.opt_price("market_protection"),
            algo_id: self.opt_text("algo_id").map(str::to_owned),
        }
    }

    pub(crate) fn modify_order(&self) -> ModifyOrderParams {
        ModifyOrderParams {
            exchange: self.opt_enum("exchange"),
            tradingsymbol: self.opt_text("tradingsymbol").map(str::to_owned),
            quantity: self.opt_int("quantity"),
            order_type: self.opt_enum("order_type"),
            product: self.opt_enum("product"),
            price: self.opt_price("price"),
            trigger_price: self.opt_price("trigger_price"),
            validity: self.opt_enum("validity"),
            tag: self.opt_text("tag").map(str::to_owned),
            book_loss_price: self.opt_price("book_loss_price"),
            book_profit_price: self.opt_price("book_profit_price"),
            trail_price: self.opt_price("trail_price"),
            algo_id: self.opt_text("algo_id").map(str::to_owned),
        }
    }

    pub(crate) fn order_margin(&self) -> OrderMarginParams {
        OrderMarginParams {
            exchange: self.opt_enum("exchange"),
            tradingsymbol: self.opt_text("tradingsymbol").map(str::to_owned),
            quantity: self.opt_int("quantity"),
            price: self.opt_price("price"),
            product: self.opt_enum("product"),
            transaction_type: self.opt_enum("transaction_type"),
            order_type: self.opt_enum("order_type"),
            trigger_price: self.opt_price("trigger_price"),
            book_loss_price: self.opt_price("book_loss_price"),
            order_id: self.opt_text("order_id").map(str::to_owned),
            sno_number: self.opt_text("sno_number").map(str::to_owned),
        }
    }

    fn gtt_fields(&self) -> GttFields {
        GttFields {
            exchange: self.opt_enum("exchange"),
            tradingsymbol: self.opt_text("tradingsymbol").map(str::to_owned),
            alert_type: self.opt_enum("alert_type"),
            trigger_value: self.opt_price("trigger_value"),
            quantity: self.opt_int("quantity"),
            transaction_type: self.opt_enum("transaction_type"),
            product: self.opt_enum("product"),
            order_type: self.opt_enum("order_type"),
            tag: self.opt_text("tag").map(str::to_owned),
            price: self.opt_price("price"),
            trigger_price: self.opt_price("trigger_price"),
            validity: self.opt_enum("validity"),
            alert_validity: self.opt_enum("alert_validity"),
            disclosed_quantity: self.opt_int("disclosed_quantity"),
        }
    }

    pub(crate) fn place_gtt(&self) -> PlaceGttParams {
        PlaceGttParams(self.gtt_fields())
    }

    pub(crate) fn modify_gtt(&self) -> ModifyGttParams {
        ModifyGttParams(self.gtt_fields())
    }

    fn leg(&self, key: &str) -> Option<OcoLeg> {
        match self.get(key) {
            None => None,
            Some(crate::raw::RawValue::Object(o)) => {
                let b = ParamsBuilder(o);
                Some(OcoLeg {
                    trigger_value: b.opt_price("trigger_value"),
                    price: b.opt_price("price"),
                    order_type: b.opt_enum("order_type"),
                    trigger_price: b.opt_price("trigger_price"),
                })
            }
            Some(other) => panic!("argument {key} is {other:?}, want a leg object"),
        }
    }

    fn oco_fields(&self) -> OcoFields {
        OcoFields {
            exchange: self.opt_enum("exchange"),
            tradingsymbol: self.opt_text("tradingsymbol").map(str::to_owned),
            transaction_type: self.opt_enum("transaction_type"),
            quantity: self.opt_int("quantity"),
            product: self.opt_enum("product"),
            stop_loss: self.leg("stop_loss"),
            target: self.leg("target"),
            tag: self.opt_text("tag").map(str::to_owned),
            validity: self.opt_enum("validity"),
            alert_validity: self.opt_enum("alert_validity"),
        }
    }

    pub(crate) fn place_oco(&self) -> PlaceOcoParams {
        PlaceOcoParams(self.oco_fields())
    }

    pub(crate) fn modify_oco(&self) -> ModifyOcoParams {
        ModifyOcoParams(self.oco_fields())
    }
}
