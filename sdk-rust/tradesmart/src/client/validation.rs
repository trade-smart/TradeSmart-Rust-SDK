//! Client-side validation and the wire payloads of the order, GTT and OCO writes and of `order_margin` (contract
//! §2.4, §2.8, §2.9). Validation runs in two steps, as the reference implementation's: every field is checked on its
//! own and each failure is recorded under its wire key (or wire path); only when every field passed are the rules
//! that span several fields checked, and the first one broken is the error, with no field. A failure is
//! `Error::RequestValidation`: nothing is sent and no outcome line is logged, and no error text holds a value, a
//! price or a symbol.

use std::convert::Infallible;
use std::str::FromStr;

use rust_decimal::Decimal;

use super::params::{
    GttFields, ModifyOrderParams, OcoFields, OcoLeg, OrderMarginParams, PlaceOrderParams,
};
use crate::core::decimal::parse_decimal_text;
use crate::core::fields::py_strip;
use crate::error::{Error, FieldError};
use crate::models::{
    Exchange, GttAlertType, GttValidity, OrderType, Product, TransactionType, Validity,
};
use crate::payload::{Payload, Value};
use crate::price::Price;

/// The leg keys of an OCO body: the stop-loss always first, the target second (contract §2.9).
pub(crate) const OCO_FIRST_LEG: &str = "place_order_params";
pub(crate) const OCO_SECOND_LEG: &str = "place_order_params_leg2";

/// A wire enum a parameter takes: resolved again from its text when it is `Unknown` (so `Unknown("nse")` is NSE, as
/// the contract resolves any case and the member words), then known or not.
pub(crate) trait WireEnum: Clone + FromStr<Err = Infallible> {
    /// The text of an `Unknown` value, else `None`.
    fn unknown_text(&self) -> Option<&str>;
    /// The wire code.
    fn code(&self) -> &str;
}

macro_rules! wire_enum {
    ($($t:ident),*) => {$(
        impl WireEnum for $t {
            fn unknown_text(&self) -> Option<&str> {
                match self {
                    Self::Unknown(s) => Some(s),
                    _ => None,
                }
            }
            fn code(&self) -> &str {
                self.as_str()
            }
        }
    )*};
}

wire_enum!(
    Exchange,
    TransactionType,
    OrderType,
    Validity,
    Product,
    GttAlertType,
    GttValidity
);

/// `v` resolved through its text when it is `Unknown`.
fn resolved<E: WireEnum>(v: &E) -> E {
    match v.unknown_text() {
        Some(text) => {
            let Ok(e) = text.parse::<E>();
            e
        }
        None => v.clone(),
    }
}

/// The lower bound of a price check.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Bound {
    /// Any finite number (a GTT trigger value).
    AnySign,
    /// At least 0 (every order price field).
    NotNegative,
    /// Above 0 (an OCO trigger value).
    Positive,
}

/// A price that passed its own check: its wire text and value.
#[derive(Clone)]
struct Checked {
    text: String,
    value: Decimal,
}

/// The failures of one call's parameters.
#[derive(Default)]
struct Checks {
    errors: Vec<FieldError>,
}

impl Checks {
    /// Records a failure at `loc` (wire keys and list indexes; empty for a rule spanning several fields).
    fn fail(&mut self, kind: &str, msg: &str, loc: &[&str]) {
        self.errors.push(FieldError {
            kind: kind.to_owned(),
            loc: loc.iter().map(|p| (*p).to_owned()).collect(),
            msg: msg.to_owned(),
        });
    }

    fn failed(&self) -> bool {
        !self.errors.is_empty()
    }

    /// The `Error::RequestValidation` of the recorded failures.
    fn error(mut self) -> Error {
        if self.errors.is_empty() {
            // Not reached: every missing value records a failure.
            self.fail("value_error", "invalid parameters", &[]);
        }
        Error::validation_errors(self.errors)
    }

    /// `Err` with the recorded failures when there are any.
    fn finish(self) -> Result<Self, Error> {
        if self.failed() {
            return Err(self.error());
        }
        Ok(self)
    }

    /// The error of a broken rule spanning several fields (no path).
    fn rule(mut self, msg: &str) -> Error {
        self.fail("value_error", msg, &[]);
        self.error()
    }

    /// A required value: `None` records `missing` at `loc`.
    fn required<'p, T>(&mut self, v: Option<&'p T>, what: &str, loc: &[&str]) -> Option<&'p T> {
        if v.is_none() {
            self.fail("missing", &format!("{what} is required"), loc);
        }
        v
    }

    /// A required enum, resolved; missing or unknown is recorded at `loc`.
    fn enumeration<E: WireEnum>(&mut self, v: Option<&E>, what: &str, loc: &[&str]) -> Option<E> {
        let e = resolved(self.required(v, what, loc)?);
        if e.unknown_text().is_some() {
            self.fail("enum", &format!("unknown {what}"), loc);
            return None;
        }
        Some(e)
    }

    fn exchange(&mut self, v: Option<&Exchange>) -> Option<Exchange> {
        self.enumeration(v, "exchange", &["exch"])
    }

    /// The exchange of a GTT or OCO: NSE, NFO, BSE, BFO or MCX.
    fn alert_exchange(&mut self, v: Option<&Exchange>) -> Option<Exchange> {
        let e = self.exchange(v)?;
        if !matches!(
            e,
            Exchange::Nse | Exchange::Nfo | Exchange::Bse | Exchange::Bfo | Exchange::Mcx
        ) {
            self.fail(
                "value_error",
                "a GTT or OCO is offered on NSE, NFO, BSE, BFO and MCX only",
                &["exch"],
            );
            return None;
        }
        Some(e)
    }

    fn product(&mut self, v: Option<&Product>) -> Option<Product> {
        self.enumeration(v, "product", &["prd"])
    }

    /// The product of a GTT or OCO order: CNC, NRML or CO.
    fn alert_product(&mut self, v: Option<&Product>) -> Option<Product> {
        let p = self.product(v)?;
        if !matches!(p, Product::Cnc | Product::Nrml | Product::Co) {
            self.fail(
                "value_error",
                "a GTT or OCO order's product must be CNC, NRML or CO (not MIS, BO or MTF)",
                &["prd"],
            );
            return None;
        }
        Some(p)
    }

    fn transaction_type(&mut self, v: Option<&TransactionType>) -> Option<TransactionType> {
        self.enumeration(v, "transaction type", &["trantype"])
    }

    /// An order type at `leg` (when given) and `prctyp`.
    fn order_type(&mut self, v: Option<&OrderType>, leg: Option<&str>) -> Option<OrderType> {
        match leg {
            Some(leg) => self.enumeration(v, "order type", &[leg, "prctyp"]),
            None => self.enumeration(v, "order type", &["prctyp"]),
        }
    }

    /// A validity (`ret`); `None` takes `fallback` (none on a modify: then it is missing).
    fn validity(&mut self, v: Option<&Validity>, fallback: Option<Validity>) -> Option<Validity> {
        let v = v.cloned().or(fallback);
        self.enumeration(v.as_ref(), "validity", &["ret"])
    }

    /// The validity of a GTT or OCO alert (`validity`); `None` takes `fallback` (none on a modify).
    fn alert_validity(
        &mut self,
        v: Option<&GttValidity>,
        fallback: Option<GttValidity>,
    ) -> Option<GttValidity> {
        let v = v.cloned().or(fallback);
        self.enumeration(v.as_ref(), "alert validity", &["validity"])
    }

    /// A required text (the trading symbol), sent as given.
    fn text<'p>(&mut self, v: Option<&'p String>, what: &str, field: &str) -> Option<&'p str> {
        self.required(v, what, &[field]).map(String::as_str)
    }

    /// A quantity of at least 1.
    fn quantity(&mut self, q: Option<i64>) -> Option<i64> {
        let q = *self.required(q.as_ref(), "quantity", &["qty"])?;
        if q < 1 {
            self.fail(
                "greater_than_equal",
                "quantity must be at least 1",
                &["qty"],
            );
            return None;
        }
        Some(q)
    }

    /// A required text holding a non-whitespace character.
    fn non_blank<'p>(&mut self, s: Option<&'p str>, field: &str, what: &str) -> Option<&'p str> {
        match s {
            Some(s) if !py_strip(s).is_empty() => Some(s),
            _ => {
                self.fail(
                    "string_pattern_mismatch",
                    &format!("{what} must be a non-blank string"),
                    &[field],
                );
                None
            }
        }
    }

    /// A required price at `loc`.
    fn price(&mut self, p: Option<&Price>, bound: Bound, loc: &[&str]) -> Option<Checked> {
        let p = self.required(p, "a price", loc)?;
        self.given_price(p, bound, loc)
    }

    /// A price that may be absent: `None` when absent or invalid (the failure is recorded).
    fn optional_price(&mut self, p: Option<&Price>, bound: Bound, loc: &[&str]) -> Option<Checked> {
        self.given_price(p?, bound, loc)
    }

    fn given_price(&mut self, p: &Price, bound: Bound, loc: &[&str]) -> Option<Checked> {
        let text = match p.checked_text() {
            Ok(text) => text.into_owned(),
            Err((kind, msg)) => {
                self.fail(kind, msg, loc);
                return None;
            }
        };
        let Some(value) = parse_decimal_text(&text) else {
            // Not reached: a wire text is plain decimal text.
            self.fail("decimal_parsing", "expected decimal text", loc);
            return None;
        };
        match bound {
            // A negative zero (`"-0.00"`) is zero.
            Bound::NotNegative if value < Decimal::ZERO => {
                self.fail(
                    "greater_than_equal",
                    "must be greater than or equal to 0",
                    loc,
                );
                None
            }
            Bound::Positive if value <= Decimal::ZERO => {
                self.fail("greater_than", "must be greater than 0", loc);
                None
            }
            _ => Some(Checked { text, value }),
        }
    }

    /// The price of an order of `order_type` (`None` when it did not resolve): a `MARKET` or `SL_M` order without a
    /// price is sent with `0`; any other order needs one.
    fn order_price(
        &mut self,
        p: Option<&Price>,
        order_type: Option<&OrderType>,
        loc: &[&str],
    ) -> Option<Checked> {
        if p.is_none() && order_type.is_some_and(is_market) {
            return Some(Checked {
                text: "0".to_owned(),
                value: Decimal::ZERO,
            });
        }
        self.price(p, Bound::NotNegative, loc)
    }

    /// An optional disclosed quantity of at least 0.
    fn disclosed(&mut self, q: Option<i64>) -> Option<i64> {
        let q = q?;
        if q < 0 {
            self.fail(
                "greater_than_equal",
                "disclosed quantity must be at least 0",
                &["dscqty"],
            );
        }
        Some(q)
    }

    /// The `algo_id` to send: the call's own (a non-blank string), else the configured one.
    fn algo_id(&mut self, own: Option<&String>, configured: Option<&String>) -> Option<String> {
        match own {
            None => configured.cloned(),
            Some(id) => {
                if py_strip(id).is_empty() {
                    self.fail(
                        "string_pattern_mismatch",
                        "algo_id must be a non-blank string",
                        &["algo_id"],
                    );
                }
                Some(id.clone())
            }
        }
    }

    /// An order id: a non-empty string.
    fn order_id(&mut self, order_id: &str) {
        if order_id.is_empty() {
            self.fail(
                "string_too_short",
                "the order id must not be empty",
                &["norenordno"],
            );
        }
    }

    /// An alert id: a non-blank string.
    fn alert_id(&mut self, alert_id: &str) {
        self.non_blank(Some(alert_id), "al_id", "the alert id");
    }
}

fn is_market(t: &OrderType) -> bool {
    matches!(t, OrderType::Market | OrderType::SlM)
}

fn is_stop(t: &OrderType) -> bool {
    matches!(t, OrderType::Sl | OrderType::SlM)
}

/// The order price rule over the order type, the price and the trigger price: above 0 for `LIMIT` and `SL`; a trigger
/// above 0 for `SL` and `SL_M`.
fn price_rule(
    order_type: &OrderType,
    price: &Checked,
    trigger: Option<&Checked>,
) -> Option<String> {
    if !is_market(order_type) && price.value <= Decimal::ZERO {
        return Some(format!(
            "price must be greater than 0 for {} orders",
            order_type.code()
        ));
    }
    if is_stop(order_type) && !trigger.is_some_and(|t| t.value > Decimal::ZERO) {
        return Some(format!(
            "trigger_price is required and must be greater than 0 for {}",
            order_type.code()
        ));
    }
    None
}

/// A trigger price on an order type that has none.
fn trigger_type_rule(order_type: &OrderType, trigger: Option<&Checked>) -> Option<String> {
    (trigger.is_some() && !is_stop(order_type))
        .then(|| "trigger_price applies to SL-LMT and SL-MKT orders only".to_owned())
}

/// The cover and bracket rule: the book prices and the trail only for CO and BO, the book profit only for BO.
fn legs_rule(
    product: &Product,
    book_loss: Option<&Checked>,
    book_profit: Option<&Checked>,
    trail: Option<&Checked>,
) -> Option<String> {
    let cover_or_bracket = matches!(product, Product::Co | Product::Bo);
    if !cover_or_bracket && (book_loss.is_some() || book_profit.is_some() || trail.is_some()) {
        return Some(
            "book_loss_price, book_profit_price and trail_price apply to cover/bracket orders only"
                .to_owned(),
        );
    }
    if book_profit.is_some() && *product != Product::Bo {
        return Some("book_profit_price applies to bracket orders only".to_owned());
    }
    None
}

/// The disclosed-quantity rule: at most the quantity.
fn disclosed_rule(disclosed: Option<i64>, quantity: i64) -> Option<String> {
    disclosed
        .is_some_and(|d| d > quantity)
        .then(|| "disclosed_quantity cannot exceed quantity".to_owned())
}

/// The first broken rule.
fn first_rule<const N: usize>(rules: [Option<String>; N]) -> Option<String> {
    rules.into_iter().flatten().next()
}

fn push_opt(p: &mut Payload, key: &str, value: Option<impl Into<Value>>) {
    if let Some(v) = value {
        p.push(key, v);
    }
}

/// The text of a checked price that may be absent.
fn text_of(p: Option<&Checked>) -> Option<String> {
    p.map(|c| c.text.clone())
}

/// Validates `p` and builds the `PlaceOrder` payload of client `uid`; `configured_algo_id` is
/// `ClientConfig::algo_id`.
pub(crate) fn place_order_payload(
    uid: &str,
    configured_algo_id: Option<&String>,
    p: &PlaceOrderParams,
) -> Result<Payload, Error> {
    let mut k = Checks::default();
    let exch = k.exchange(p.exchange.as_ref());
    let tsym = k.text(p.tradingsymbol.as_ref(), "tradingsymbol", "tsym");
    let qty = k.quantity(p.quantity);
    let order_type = k.order_type(p.order_type.as_ref(), None);
    let price = k.order_price(p.price.as_ref(), order_type.as_ref(), &["prc"]);
    let trigger = k.optional_price(p.trigger_price.as_ref(), Bound::NotNegative, &["trgprc"]);
    let dscqty = k.disclosed(p.disclosed_quantity);
    let product = k.product(p.product.as_ref());
    let side = k.transaction_type(p.transaction_type.as_ref());
    let validity = k.validity(p.validity.as_ref(), Some(Validity::Day));
    let book_loss = k.optional_price(p.book_loss_price.as_ref(), Bound::NotNegative, &["blprc"]);
    let book_profit =
        k.optional_price(p.book_profit_price.as_ref(), Bound::NotNegative, &["bpprc"]);
    let trail = k.optional_price(p.trail_price.as_ref(), Bound::NotNegative, &["trailprc"]);
    let protection = k.optional_price(
        p.market_protection.as_ref(),
        Bound::NotNegative,
        &["mkt_protection"],
    );
    let algo_id = k.algo_id(p.algo_id.as_ref(), configured_algo_id);
    let k = k.finish()?;
    let (
        Some(exch),
        Some(tsym),
        Some(qty),
        Some(order_type),
        Some(price),
        Some(product),
        Some(side),
        Some(validity),
    ) = (exch, tsym, qty, order_type, price, product, side, validity)
    else {
        return Err(k.error());
    };
    let cover_rule = match product {
        Product::Co if book_loss.is_none() => {
            Some("book_loss_price is required for cover orders".to_owned())
        }
        Product::Bo if book_loss.is_none() || book_profit.is_none() => {
            Some("book_loss_price and book_profit_price are required for bracket orders".to_owned())
        }
        _ => None,
    };
    let mtf_rule = (product == Product::Mtf && exch == Exchange::Mcx)
        .then(|| "MTF is not offered for MCX".to_owned());
    if let Some(broken) = first_rule([
        price_rule(&order_type, &price, trigger.as_ref()),
        disclosed_rule(dscqty, qty),
        cover_rule,
        trigger_type_rule(&order_type, trigger.as_ref()),
        legs_rule(
            &product,
            book_loss.as_ref(),
            book_profit.as_ref(),
            trail.as_ref(),
        ),
        mtf_rule,
    ]) {
        return Err(k.rule(&broken));
    }
    let mut w = Payload::new()
        .with("uid", uid)
        .with("actid", uid)
        .with("exch", exch.code())
        .with("tsym", tsym)
        .with("qty", qty)
        .with("prc", price.text);
    push_opt(&mut w, "trgprc", text_of(trigger.as_ref()));
    push_opt(&mut w, "dscqty", dscqty);
    w.push("prd", product.code());
    w.push("trantype", side.code());
    w.push("prctyp", order_type.code());
    w.push("ret", validity.code());
    w.push("amo", if p.amo { "Yes" } else { "No" });
    push_opt(&mut w, "remarks", p.tag.clone());
    w.push("ordersource", "API");
    push_opt(&mut w, "blprc", text_of(book_loss.as_ref()));
    push_opt(&mut w, "bpprc", text_of(book_profit.as_ref()));
    push_opt(&mut w, "trailprc", text_of(trail.as_ref()));
    push_opt(&mut w, "mkt_protection", text_of(protection.as_ref()));
    push_opt(&mut w, "algo_id", algo_id);
    Ok(w)
}

/// Validates `p` and builds the `ModifyOrder` payload of order `order_id`.
pub(crate) fn modify_order_payload(
    uid: &str,
    configured_algo_id: Option<&String>,
    order_id: &str,
    p: &ModifyOrderParams,
) -> Result<Payload, Error> {
    let mut k = Checks::default();
    let exch = k.exchange(p.exchange.as_ref());
    k.order_id(order_id);
    let tsym = k.text(p.tradingsymbol.as_ref(), "tradingsymbol", "tsym");
    let qty = k.quantity(p.quantity);
    let order_type = k.order_type(p.order_type.as_ref(), None);
    let price = k.order_price(p.price.as_ref(), order_type.as_ref(), &["prc"]);
    let product = k.product(p.product.as_ref());
    let trigger = k.optional_price(p.trigger_price.as_ref(), Bound::NotNegative, &["trgprc"]);
    let validity = p.validity.as_ref().and_then(|v| k.validity(Some(v), None));
    let book_loss = k.optional_price(p.book_loss_price.as_ref(), Bound::NotNegative, &["blprc"]);
    let book_profit =
        k.optional_price(p.book_profit_price.as_ref(), Bound::NotNegative, &["bpprc"]);
    let trail = k.optional_price(p.trail_price.as_ref(), Bound::NotNegative, &["trailprc"]);
    let algo_id = k.algo_id(p.algo_id.as_ref(), configured_algo_id);
    let k = k.finish()?;
    let (Some(exch), Some(tsym), Some(qty), Some(order_type), Some(price), Some(product)) =
        (exch, tsym, qty, order_type, price, product)
    else {
        return Err(k.error());
    };
    if let Some(broken) = first_rule([
        price_rule(&order_type, &price, trigger.as_ref()),
        trigger_type_rule(&order_type, trigger.as_ref()),
        legs_rule(
            &product,
            book_loss.as_ref(),
            book_profit.as_ref(),
            trail.as_ref(),
        ),
    ]) {
        return Err(k.rule(&broken));
    }
    let mut w = Payload::new()
        .with("uid", uid)
        .with("actid", uid)
        .with("exch", exch.code())
        .with("norenordno", order_id)
        .with("tsym", tsym)
        .with("qty", qty)
        .with("prc", price.text)
        .with("prctyp", order_type.code())
        .with("prd", product.code());
    push_opt(&mut w, "trgprc", text_of(trigger.as_ref()));
    push_opt(
        &mut w,
        "ret",
        validity.as_ref().map(|v| v.code().to_owned()),
    );
    push_opt(&mut w, "remarks", p.tag.clone());
    w.push("ordersource", "API");
    push_opt(&mut w, "blprc", text_of(book_loss.as_ref()));
    push_opt(&mut w, "bpprc", text_of(book_profit.as_ref()));
    push_opt(&mut w, "trailprc", text_of(trail.as_ref()));
    push_opt(&mut w, "algo_id", algo_id);
    Ok(w)
}

/// Validates and builds the `CancelOrder` payload.
pub(crate) fn cancel_order_payload(uid: &str, order_id: &str) -> Result<Payload, Error> {
    let mut k = Checks::default();
    k.order_id(order_id);
    k.finish()?;
    Ok(Payload::new().with("uid", uid).with("norenordno", order_id))
}

/// Validates and builds the `ExitSNOOrder` payload: the product is CO or BO.
pub(crate) fn exit_order_payload(
    uid: &str,
    order_id: &str,
    product: &Product,
) -> Result<Payload, Error> {
    let mut k = Checks::default();
    k.order_id(order_id);
    let product = k.product(Some(product));
    let k = k.finish()?;
    let Some(product) = product else {
        return Err(k.error());
    };
    if !matches!(product, Product::Co | Product::Bo) {
        return Err(k.rule("product must be H (cover) or B (bracket)"));
    }
    Ok(Payload::new()
        .with("uid", uid)
        .with("norenordno", order_id)
        .with("prd", product.code()))
}

/// Validates and builds the `GetOrderMargin` payload.
pub(crate) fn order_margin_payload(uid: &str, p: &OrderMarginParams) -> Result<Payload, Error> {
    let mut k = Checks::default();
    let exch = k.exchange(p.exchange.as_ref());
    let tsym = k.text(p.tradingsymbol.as_ref(), "tradingsymbol", "tsym");
    let qty = k.quantity(p.quantity);
    let price = k.price(p.price.as_ref(), Bound::NotNegative, &["prc"]);
    let product = k.product(p.product.as_ref());
    let side = k.transaction_type(p.transaction_type.as_ref());
    let order_type = k.order_type(p.order_type.as_ref(), None);
    let trigger = k.optional_price(p.trigger_price.as_ref(), Bound::NotNegative, &["trgprc"]);
    let book_loss = k.optional_price(p.book_loss_price.as_ref(), Bound::NotNegative, &["blprc"]);
    let k = k.finish()?;
    let (
        Some(exch),
        Some(tsym),
        Some(qty),
        Some(price),
        Some(product),
        Some(side),
        Some(order_type),
    ) = (exch, tsym, qty, price, product, side, order_type)
    else {
        return Err(k.error());
    };
    let mut w = Payload::new()
        .with("uid", uid)
        .with("actid", uid)
        .with("exch", exch.code())
        .with("tsym", tsym)
        .with("qty", qty)
        .with("prc", price.text)
        .with("prd", product.code())
        .with("trantype", side.code())
        .with("prctyp", order_type.code());
    push_opt(&mut w, "trgprc", text_of(trigger.as_ref()));
    push_opt(&mut w, "blprc", text_of(book_loss.as_ref()));
    push_opt(&mut w, "norenordno", p.order_id.clone());
    push_opt(&mut w, "snonum", p.sno_number.clone());
    Ok(w)
}

/// Validates `p` and builds the `PlaceGTTOrder` payload, or the `ModifyGTTOrder` payload of `alert_id` when given
/// (no default validities there).
pub(crate) fn gtt_payload(
    uid: &str,
    alert_id: Option<&str>,
    p: &GttFields,
) -> Result<Payload, Error> {
    let mut k = Checks::default();
    if let Some(id) = alert_id {
        k.alert_id(id);
    }
    let exch = k.alert_exchange(p.exchange.as_ref());
    let tsym = k.text(p.tradingsymbol.as_ref(), "tradingsymbol", "tsym");
    let mut alert_type = k.enumeration(p.alert_type.as_ref(), "alert type", &["ai_t"]);
    if alert_type
        .as_ref()
        .is_some_and(|t| matches!(t, GttAlertType::OcoBuy | GttAlertType::OcoSell))
    {
        k.fail(
            "value_error",
            "an OCO is placed and changed with place_oco and modify_oco, not with a GTT",
            &["ai_t"],
        );
        alert_type = None;
    }
    let trigger_value = k.price(p.trigger_value.as_ref(), Bound::AnySign, &["d"]);
    let modify = alert_id.is_some();
    let alert_validity = k.alert_validity(
        p.alert_validity.as_ref(),
        (!modify).then_some(GttValidity::Gtt),
    );
    // Never given is `missing`; given but blank is a pattern mismatch.
    let tag = k
        .required(p.tag.as_ref(), "the tag", &["remarks"])
        .and_then(|tag| k.non_blank(Some(tag.as_str()), "remarks", "the tag"));
    let side = k.transaction_type(p.transaction_type.as_ref());
    let order_type = k.order_type(p.order_type.as_ref(), None);
    let product = k.alert_product(p.product.as_ref());
    let validity = k.validity(p.validity.as_ref(), (!modify).then_some(Validity::Day));
    let qty = k.quantity(p.quantity);
    let price = k.order_price(p.price.as_ref(), order_type.as_ref(), &["prc"]);
    let trigger_price = k.optional_price(p.trigger_price.as_ref(), Bound::NotNegative, &["trgprc"]);
    let dscqty = k.disclosed(p.disclosed_quantity);
    let k = k.finish()?;
    let (
        Some(exch),
        Some(tsym),
        Some(alert_type),
        Some(trigger_value),
        Some(alert_validity),
        Some(tag),
        Some(side),
        Some(order_type),
        Some(product),
        Some(validity),
        Some(qty),
        Some(price),
    ) = (
        exch,
        tsym,
        alert_type,
        trigger_value,
        alert_validity,
        tag,
        side,
        order_type,
        product,
        validity,
        qty,
        price,
    )
    else {
        return Err(k.error());
    };
    if let Some(broken) = first_rule([
        price_rule(&order_type, &price, trigger_price.as_ref()),
        trigger_type_rule(&order_type, trigger_price.as_ref()),
        disclosed_rule(dscqty, qty),
    ]) {
        return Err(k.rule(&broken));
    }
    let mut w = Payload::new().with("uid", uid).with("actid", uid);
    push_opt(&mut w, "al_id", alert_id);
    w.push("exch", exch.code());
    w.push("tsym", tsym);
    w.push("ai_t", alert_type.code());
    w.push("d", trigger_value.text);
    w.push("validity", alert_validity.code());
    w.push("remarks", tag);
    w.push("trantype", side.code());
    w.push("prctyp", order_type.code());
    w.push("prd", product.code());
    w.push("ret", validity.code());
    w.push("qty", qty);
    w.push("prc", price.text);
    push_opt(&mut w, "trgprc", text_of(trigger_price.as_ref()));
    push_opt(&mut w, "dscqty", dscqty);
    Ok(w)
}

/// Validates and builds the `CancelGTTOrder` or `CancelOCOOrder` payload.
pub(crate) fn cancel_alert_payload(uid: &str, alert_id: &str) -> Result<Payload, Error> {
    let mut k = Checks::default();
    k.alert_id(alert_id);
    k.finish()?;
    Ok(Payload::new().with("uid", uid).with("al_id", alert_id))
}

/// The checked order of one OCO leg.
struct LegOrder {
    order_type: OrderType,
    price: Checked,
    trigger: Option<Checked>,
}

/// Checks the order of `leg` under `key`: the order type (`LIMIT` when not set), its price and its trigger price.
fn oco_leg(k: &mut Checks, leg: Option<&OcoLeg>, key: &str) -> Option<LegOrder> {
    let leg = k.required(leg, "a leg", &[key])?;
    let given = leg.order_type.clone().unwrap_or(OrderType::Limit);
    let order_type = k.order_type(Some(&given), Some(key));
    let price = k.order_price(leg.price.as_ref(), order_type.as_ref(), &[key, "prc"]);
    if let (Some(t), Some(p)) = (&order_type, &price) {
        if !is_market(t) && p.value <= Decimal::ZERO {
            k.fail(
                "value_error",
                &format!("price must be greater than 0 for {} orders", t.code()),
                &[key, "prc"],
            );
        }
    }
    let trigger = match &leg.trigger_price {
        None => {
            if order_type.as_ref().is_some_and(is_stop) {
                k.fail(
                    "value_error",
                    &stop_trigger_message(order_type.as_ref()),
                    &[key, "trgprc"],
                );
            }
            None
        }
        Some(tp) => {
            let checked = k.given_price(tp, Bound::NotNegative, &[key, "trgprc"]);
            if let (Some(c), Some(t)) = (&checked, &order_type) {
                if is_stop(t) && c.value <= Decimal::ZERO {
                    k.fail(
                        "value_error",
                        &stop_trigger_message(Some(t)),
                        &[key, "trgprc"],
                    );
                } else if !is_stop(t) {
                    k.fail(
                        "value_error",
                        "trigger_price applies to SL-LMT and SL-MKT orders only",
                        &[key, "trgprc"],
                    );
                }
            }
            checked
        }
    };
    Some(LegOrder {
        order_type: order_type?,
        price: price?,
        trigger,
    })
}

fn stop_trigger_message(order_type: Option<&OrderType>) -> String {
    format!(
        "trigger_price is required and must be greater than 0 for {}",
        order_type.map_or("", |t| t.code())
    )
}

/// Validates `p` and builds the `PlaceOCOOrder` payload, or the `ModifyOCOOrder` payload of `alert_id` when given
/// (no default validities there).
pub(crate) fn oco_payload(
    uid: &str,
    alert_id: Option<&str>,
    p: &OcoFields,
) -> Result<Payload, Error> {
    let mut k = Checks::default();
    if let Some(id) = alert_id {
        k.alert_id(id);
    }
    let modify = alert_id.is_some();
    let exch = k.alert_exchange(p.exchange.as_ref());
    let tsym = k.text(p.tradingsymbol.as_ref(), "tradingsymbol", "tsym");
    let alert_validity = k.alert_validity(
        p.alert_validity.as_ref(),
        (!modify).then_some(GttValidity::Gtt),
    );
    let side = k.transaction_type(p.transaction_type.as_ref());
    let product = k.alert_product(p.product.as_ref());
    let validity = k.validity(p.validity.as_ref(), (!modify).then_some(Validity::Day));
    let qty = k.quantity(p.quantity);
    if let Some(tag) = &p.tag {
        k.non_blank(Some(tag), "remarks", "the tag");
    }
    let stop_trigger = p.stop_loss.as_ref().and_then(|leg| {
        k.price(
            leg.trigger_value.as_ref(),
            Bound::Positive,
            &["oivariable", "0", "d"],
        )
    });
    let target_trigger = p.target.as_ref().and_then(|leg| {
        k.price(
            leg.trigger_value.as_ref(),
            Bound::Positive,
            &["oivariable", "1", "d"],
        )
    });
    if let (Some(stop), Some(target), Some(side)) = (&stop_trigger, &target_trigger, &side) {
        match side {
            TransactionType::Buy if stop.value <= target.value => k.fail(
                "value_error",
                "a BUY OCO needs the stop-loss trigger above the target trigger",
                &["oivariable"],
            ),
            TransactionType::Sell if stop.value >= target.value => k.fail(
                "value_error",
                "a SELL OCO needs the stop-loss trigger below the target trigger",
                &["oivariable"],
            ),
            _ => {}
        }
    }
    let stop_loss = oco_leg(&mut k, p.stop_loss.as_ref(), OCO_FIRST_LEG);
    let target = oco_leg(&mut k, p.target.as_ref(), OCO_SECOND_LEG);
    let k = k.finish()?;
    let (
        Some(exch),
        Some(tsym),
        Some(alert_validity),
        Some(side),
        Some(product),
        Some(validity),
        Some(qty),
        Some(stop_trigger),
        Some(target_trigger),
        Some(stop_loss),
        Some(target),
    ) = (
        exch,
        tsym,
        alert_validity,
        side,
        product,
        validity,
        qty,
        stop_trigger,
        target_trigger,
        stop_loss,
        target,
    )
    else {
        return Err(k.error());
    };
    let leg = |o: LegOrder| {
        let mut l = Payload::new()
            .with("tsym", tsym)
            .with("exch", exch.code())
            .with("trantype", side.code())
            .with("prctyp", o.order_type.code())
            .with("prd", product.code())
            .with("ret", validity.code())
            .with("actid", uid)
            .with("uid", uid)
            .with("qty", qty)
            .with("prc", o.price.text)
            .with("ordersource", "API");
        push_opt(&mut l, "trgprc", text_of(o.trigger.as_ref()));
        push_opt(&mut l, "remarks", p.tag.clone());
        Value::Object(l)
    };
    let alert_type = if side == TransactionType::Sell {
        GttAlertType::OcoSell
    } else {
        GttAlertType::OcoBuy
    };
    let triggers = Value::List(vec![
        Value::Object(
            Payload::new()
                .with("var_name", "x")
                .with("d", stop_trigger.text),
        ),
        Value::Object(
            Payload::new()
                .with("var_name", "y")
                .with("d", target_trigger.text),
        ),
    ]);
    let mut w = Payload::new().with("uid", uid);
    push_opt(&mut w, "al_id", alert_id);
    w.push("tsym", tsym);
    w.push("exch", exch.code());
    w.push("validity", alert_validity.code());
    w.push("ai_t", alert_type.code());
    w.push("oivariable", triggers);
    w.push(OCO_FIRST_LEG, leg(stop_loss));
    w.push(OCO_SECOND_LEG, leg(target));
    Ok(w)
}
