//! The read methods (contract §2.3, §4.3). Each builds its payload, refuses invalid parameters before anything is
//! sent, and runs through [`AsyncTradeSmart::call`]: a read is retried as §5.1 says, and a list read returns an empty
//! `Vec` for a `Not_Ok` "no data" reply.

use std::sync::Arc;

use bytes::Bytes;

use super::engine::{CallSpec, Reply};
use super::{AsyncTradeSmart, HistoricalDataOptions, HoldingsOptions};
use crate::core::classify::Expect;
use crate::core::fields::UnknownShapes;
use crate::core::json::parse_json;
use crate::error::{Error, ResponseParseError};
use crate::models::Gtt;
use crate::models::support::{ModelError, ParseContext};
use crate::models::{
    Candle, DailyCandle, Exchange, Holding, Limits, OptionContract, Order, OrderHistoryEntry,
    Position, Product, Quote, ScripMatch, SecurityInfo, Trade, TriggeredGtt, UserDetails,
};
use crate::payload::Payload;
use crate::price::Price;
use crate::raw::RawValue;
use crate::time_input::TimeInput;

/// The largest `count` of `option_chain` (strikes on either side).
const MAX_OPTION_CHAIN_COUNT: u32 = 50;

/// The `TPSeries` intervals in minutes.
const TPSERIES_INTERVALS: [u32; 9] = [1, 3, 5, 10, 15, 30, 60, 120, 240];

/// A generated model's top-level parser.
type ParseFn<M> = fn(&RawValue, &Bytes, &mut ParseContext) -> Result<M, ModelError>;

/// The error of one item of a reply (a record, a list row, an `EODChartData` element) that cannot be read: the
/// endpoint's `Error::ResponseParse` with `message` (naming fields, never values), no HTTP status and the redacted
/// item as `body` (contract §4.3; Python's per-record parse error). A string item is its own text.
fn item_error(reply: &Reply<'_>, message: &str, item: &RawValue) -> Error {
    let body = match item {
        RawValue::String(text) => text.clone(),
        other => other.to_json_string(),
    };
    Error::response_parse(ResponseParseError::new(
        message,
        reply.endpoint,
        None,
        &body,
    ))
}

/// Parses `value` as one record of its own (its raw text is built from its own object, never from the body).
fn parse_row<M>(
    reply: &Reply<'_>,
    pc: &mut ParseContext,
    parse: ParseFn<M>,
    value: &RawValue,
) -> Result<M, Error> {
    parse(value, &Bytes::new(), pc).map_err(|e| item_error(reply, &e.to_string(), value))
}

/// Parses every row of `items`, in order; the first failing row fails the reply.
fn parse_rows<M>(
    reply: &Reply<'_>,
    shapes: &Arc<UnknownShapes>,
    parse: ParseFn<M>,
    items: &[RawValue],
) -> Result<Vec<M>, Error> {
    let mut pc = ParseContext::for_endpoint(reply.endpoint, shapes.clone());
    let rows: Result<Vec<M>, Error> = items
        .iter()
        .map(|item| parse_row(reply, &mut pc, parse, item))
        .collect();
    pc.log_reports();
    rows
}

/// A read whose success is one object, parsed as a model.
fn object_spec<'a, M: Send + 'a>(
    shapes: &Arc<UnknownShapes>,
    endpoint: &'static str,
    payload: Payload,
    parse: ParseFn<M>,
) -> CallSpec<'a, M> {
    let shapes = shapes.clone();
    CallSpec::new(endpoint, payload, move |reply: Reply<'_>| {
        let Some(value) = &reply.value else {
            return Err(reply.unreadable("the reply is empty"));
        };
        let mut pc = ParseContext::for_endpoint(reply.endpoint, shapes);
        let parsed = parse_row(&reply, &mut pc, parse, value);
        pc.log_reports();
        parsed
    })
}

/// A read whose success is a list of records; the empty signal is an empty list.
fn list_spec<'a, M: Send + 'a>(
    shapes: &Arc<UnknownShapes>,
    endpoint: &'static str,
    payload: Payload,
    parse: ParseFn<M>,
) -> CallSpec<'a, Vec<M>> {
    let shapes = shapes.clone();
    CallSpec::new(endpoint, payload, move |reply: Reply<'_>| {
        match &reply.value {
            None => Ok(Vec::new()),
            Some(RawValue::Array(items)) => parse_rows(&reply, &shapes, parse, items),
            Some(_) => Err(reply.unreadable("expected a JSON list")),
        }
    })
    .expect(Expect::List)
    .allow_empty(true)
}

/// A read whose success is `{"stat":"Ok","values":[...]}` (`SearchScrip`, `GetOptionChain`): the empty signal and
/// `[]` are an empty list; a reply without a `values` list is unreadable.
fn values_spec<'a, M: Send + 'a>(
    shapes: &Arc<UnknownShapes>,
    endpoint: &'static str,
    payload: Payload,
    parse: ParseFn<M>,
) -> CallSpec<'a, Vec<M>> {
    let shapes = shapes.clone();
    CallSpec::new(endpoint, payload, move |reply: Reply<'_>| {
        match &reply.value {
            None => Ok(Vec::new()),
            Some(RawValue::Array(items)) if items.is_empty() => Ok(Vec::new()),
            Some(RawValue::Object(o)) => match o.get("values") {
                Some(RawValue::Array(items)) => parse_rows(&reply, &shapes, parse, items),
                _ => Err(reply.unreadable("response has no 'values' list")),
            },
            Some(_) => Err(reply.unreadable("response has no 'values' list")),
        }
    })
    .allow_empty(true)
}

/// The wire code of a known exchange, else a `RequestValidation` error on `exch`.
pub(super) fn exchange_code(exchange: &Exchange) -> Result<&str, Error> {
    if exchange.is_known() {
        Ok(exchange.as_str())
    } else {
        Err(Error::validation("exch", "enum", "unknown exchange"))
    }
}

/// The wire text of a request time, else a `RequestValidation` error on `time`.
fn epoch_text(time: &TimeInput) -> Result<String, Error> {
    Ok(time.epoch_seconds()?.to_string())
}

impl AsyncTradeSmart {
    /// The details of the logged-in client (`UserDetails`).
    ///
    /// # Errors
    ///
    /// Every error of a call (contract §4.1); no `Error::RequestValidation`.
    pub async fn profile(&self) -> Result<UserDetails, Error> {
        let payload = Payload::new().with("uid", self.client_id());
        self.call(object_spec(
            &self.inner.shapes,
            "UserDetails",
            payload,
            UserDetails::parse,
        ))
        .await
    }

    /// The funds, limits and margins (`Limits`).
    ///
    /// # Errors
    ///
    /// Every error of a call (contract §4.1).
    pub async fn margins(&self) -> Result<Limits, Error> {
        self.call(object_spec(
            &self.inner.shapes,
            "Limits",
            self.uid_actid(),
            Limits::parse,
        ))
        .await
    }

    /// The open positions (`PositionBook`); empty when there are none.
    ///
    /// # Errors
    ///
    /// Every error of a call (contract §4.1).
    pub async fn positions(&self) -> Result<Vec<Position>, Error> {
        self.call(list_spec(
            &self.inner.shapes,
            "PositionBook",
            self.uid_actid(),
            Position::parse,
        ))
        .await
    }

    /// The holdings of a product (`Holdings`, default `Product::Cnc`); empty when there are none.
    ///
    /// # Errors
    ///
    /// `Error::RequestValidation` on `prd` for a product that is not a member (nothing sent), and every error of a
    /// call (contract §4.1).
    pub async fn holdings(&self, options: HoldingsOptions) -> Result<Vec<Holding>, Error> {
        let product = options.product.unwrap_or(Product::Cnc);
        if !product.is_known() {
            return Err(Error::validation("prd", "enum", "unknown product"));
        }
        let payload = self.uid_actid().with("prd", product.as_str());
        self.call(list_spec(
            &self.inner.shapes,
            "Holdings",
            payload,
            Holding::parse,
        ))
        .await
    }

    /// The orders of the day (`OrderBook`); empty when there are none.
    ///
    /// # Errors
    ///
    /// Every error of a call (contract §4.1).
    pub async fn orders(&self) -> Result<Vec<Order>, Error> {
        let payload = Payload::new().with("uid", self.client_id());
        self.call(list_spec(
            &self.inner.shapes,
            "OrderBook",
            payload,
            Order::parse,
        ))
        .await
    }

    /// The state transitions of one order (`SingleOrdHist`); empty when the order is unknown.
    ///
    /// # Errors
    ///
    /// Every error of a call (contract §4.1).
    pub async fn order_history(&self, order_id: &str) -> Result<Vec<OrderHistoryEntry>, Error> {
        let payload = Payload::new()
            .with("uid", self.client_id())
            .with("norenordno", order_id);
        self.call(list_spec(
            &self.inner.shapes,
            "SingleOrdHist",
            payload,
            OrderHistoryEntry::parse,
        ))
        .await
    }

    /// The trades executed today (`TradeBook`); empty when there are none.
    ///
    /// # Errors
    ///
    /// Every error of a call (contract §4.1).
    pub async fn trades(&self) -> Result<Vec<Trade>, Error> {
        self.call(list_spec(
            &self.inner.shapes,
            "TradeBook",
            self.uid_actid(),
            Trade::parse,
        ))
        .await
    }

    /// The GTTs and OCOs that have not triggered yet (`GetPendingGTTOrder`); empty when there are none.
    ///
    /// # Errors
    ///
    /// Every error of a call (contract §4.1).
    pub async fn pending_gtts(&self) -> Result<Vec<Gtt>, Error> {
        let payload = Payload::new().with("uid", self.client_id());
        self.call(list_spec(
            &self.inner.shapes,
            "GetPendingGTTOrder",
            payload,
            Gtt::parse,
        ))
        .await
    }

    /// The GTTs and OCOs that triggered or were cancelled (`GetTrgOi`); empty when there are none.
    ///
    /// # Errors
    ///
    /// Every error of a call (contract §4.1).
    pub async fn triggered_gtts(&self) -> Result<Vec<TriggeredGtt>, Error> {
        self.call(list_spec(
            &self.inner.shapes,
            "GetTrgOi",
            self.uid_actid(),
            TriggeredGtt::parse,
        ))
        .await
    }

    /// The GTT alert families enabled for the account (`GetEnabledGTTs`, such as `ATP` and `LTP`), in the server's
    /// order; empty when there are none.
    ///
    /// # Errors
    ///
    /// `Error::ResponseParse` when `ai_ts` is not a list of objects with a text `ai_t`, and every error of a call
    /// (contract §4.1).
    pub async fn gtt_alert_types(&self) -> Result<Vec<String>, Error> {
        let payload = Payload::new().with("uid", self.client_id());
        let spec = CallSpec::new("GetEnabledGTTs", payload, |reply: Reply<'_>| {
            let unreadable =
                || reply.unreadable("ai_ts must be a list of objects with a text ai_t");
            let object = match &reply.value {
                None => return Ok(Vec::new()),
                Some(RawValue::Array(items)) if items.is_empty() => return Ok(Vec::new()),
                Some(RawValue::Object(o)) => o,
                Some(_) => return Err(unreadable()),
            };
            let items = match object.get("ai_ts") {
                None | Some(RawValue::Null) => return Ok(Vec::new()),
                Some(RawValue::Array(items)) => items,
                Some(_) => return Err(unreadable()),
            };
            items
                .iter()
                .map(|item| match item {
                    RawValue::Object(o) => match o.get("ai_t") {
                        Some(RawValue::String(family)) => Ok(family.clone()),
                        _ => Err(unreadable()),
                    },
                    _ => Err(unreadable()),
                })
                .collect()
        })
        .allow_empty(true);
        self.call(spec).await
    }

    /// Searches instruments by text (`SearchScrip`); empty when nothing matches.
    ///
    /// # Errors
    ///
    /// Every error of a call (contract §4.1).
    pub async fn search_instruments(&self, text: &str) -> Result<Vec<ScripMatch>, Error> {
        let payload = Payload::new()
            .with("uid", self.client_id())
            .with("stext", text);
        self.call(values_spec(
            &self.inner.shapes,
            "SearchScrip",
            payload,
            ScripMatch::parse,
        ))
        .await
    }

    /// A snapshot quote with market depth (`GetQuotes`), in the quotes rate group (100 a second, 1000 a minute).
    ///
    /// # Errors
    ///
    /// `Error::RequestValidation` on `exch` for an exchange that is not a member (nothing sent), and every error of
    /// a call (contract §4.1).
    pub async fn quote(&self, exchange: Exchange, token: &str) -> Result<Quote, Error> {
        let payload = self.exchange_token(&exchange, token)?;
        self.call(object_spec(
            &self.inner.shapes,
            "GetQuotes",
            payload,
            Quote::parse,
        ))
        .await
    }

    /// The properties of a security (`GetSecurityInfo`).
    ///
    /// # Errors
    ///
    /// As [`AsyncTradeSmart::quote`].
    pub async fn security_info(
        &self,
        exchange: Exchange,
        token: &str,
    ) -> Result<SecurityInfo, Error> {
        let payload = self.exchange_token(&exchange, token)?;
        self.call(object_spec(
            &self.inner.shapes,
            "GetSecurityInfo",
            payload,
            SecurityInfo::parse,
        ))
        .await
    }

    /// `count` (1 to 50) strikes on either side of `strike_price`, calls and puts (`GetOptionChain`); empty when
    /// there are none. The `option_chain` rate group allows 5 calls a second and 60 a minute per client.
    ///
    /// # Errors
    ///
    /// `Error::RequestValidation` (nothing sent): on `exch` for an exchange that is not a member; else on `strprc`
    /// for a strike that is not decimal text or a finite number and on `cnt` for a count outside 1 to 50, both
    /// named when both are wrong. Every error of a call (contract §4.1).
    pub async fn option_chain(
        &self,
        exchange: Exchange,
        tradingsymbol: &str,
        strike_price: impl Into<Price>,
        count: u32,
    ) -> Result<Vec<OptionContract>, Error> {
        let exch = exchange_code(&exchange)?;
        let strike_price = strike_price.into();
        let mut refused: Vec<(&str, &str, &str)> = Vec::new();
        let strike = match strike_price.checked_text() {
            Ok(text) => text.into_owned(),
            Err((kind, msg)) => {
                refused.push(("strprc", kind, msg));
                String::new()
            }
        };
        if count < 1 {
            refused.push(("cnt", "greater_than_equal", "must be at least 1"));
        } else if count > MAX_OPTION_CHAIN_COUNT {
            refused.push(("cnt", "less_than_equal", "must be at most 50"));
        }
        if !refused.is_empty() {
            return Err(Error::validation_fields(&refused));
        }
        let payload = Payload::new()
            .with("uid", self.client_id())
            .with("exch", exch)
            .with("tsym", tradingsymbol)
            .with("strprc", strike)
            .with("cnt", count.to_string());
        self.call(values_spec(
            &self.inner.shapes,
            "GetOptionChain",
            payload,
            OptionContract::parse,
        ))
        .await
    }

    /// Intraday candles, newest first (`TPSeries`), in the tpseries rate group; empty when there are none. The
    /// options left unset are left out of the request.
    ///
    /// # Errors
    ///
    /// `Error::RequestValidation` (nothing sent), checked in this order: `exch` for an exchange that is not a
    /// member; `time` for a time that cannot be converted (a `NaiveDateTime`, a refused text); `intrv` for an
    /// interval outside 1, 3, 5, 10, 15, 30, 60, 120, 240. Every error of a call (contract §4.1).
    pub async fn historical_data(
        &self,
        exchange: Exchange,
        token: &str,
        options: HistoricalDataOptions,
    ) -> Result<Vec<Candle>, Error> {
        let mut payload = self.exchange_token(&exchange, token)?;
        if let Some(from) = &options.from {
            payload.push("st", epoch_text(from)?);
        }
        if let Some(to) = &options.to {
            payload.push("et", epoch_text(to)?);
        }
        if let Some(interval) = options.interval {
            if !TPSERIES_INTERVALS.contains(&interval) {
                return Err(Error::validation(
                    "intrv",
                    "value_error",
                    "interval must be one of 1, 3, 5, 10, 15, 30, 60, 120, 240 (minutes)",
                ));
            }
            payload.push("intrv", interval.to_string());
        }
        self.call(list_spec(
            &self.inner.shapes,
            "TPSeries",
            payload,
            Candle::parse,
        ))
        .await
    }

    /// The daily candles of `tradingsymbol` (such as `SBIN-EQ`) between two days (`EODChartData`, sent without
    /// `uid` as documented); empty when there are none.
    ///
    /// # Errors
    ///
    /// `Error::RequestValidation` on `exch` for an exchange that is not a member, then on `time` for a time that
    /// cannot be converted (nothing sent); `Error::ResponseParse` for an element that is not a JSON-encoded object;
    /// every error of a call (contract §4.1).
    pub async fn daily_history(
        &self,
        exchange: Exchange,
        tradingsymbol: &str,
        from: impl Into<TimeInput>,
        to: impl Into<TimeInput>,
    ) -> Result<Vec<DailyCandle>, Error> {
        let exch = exchange_code(&exchange)?;
        let from = epoch_text(&from.into())?;
        let to = epoch_text(&to.into())?;
        let payload = Payload::new()
            .with("sym", format!("{exch}:{tradingsymbol}"))
            .with("from", from)
            .with("to", to);
        let shapes = self.inner.shapes.clone();
        let spec = CallSpec::new("EODChartData", payload, move |reply: Reply<'_>| {
            let items = match &reply.value {
                None => return Ok(Vec::new()),
                Some(RawValue::Array(items)) => items,
                Some(_) => return Err(reply.unreadable("expected a JSON list")),
            };
            // Each element is a JSON-encoded object in a string (an object as it is is accepted too). A failing
            // element's error carries that element (as received), not the whole body.
            let element_error = |what: &str, item: &RawValue| {
                item_error(&reply, &format!("{}: {what}", reply.endpoint), item)
            };
            let mut rows = Vec::with_capacity(items.len());
            for item in items {
                let decoded;
                let value = match item {
                    RawValue::String(text) => match parse_json(text.as_bytes()) {
                        Ok(v) => {
                            decoded = v;
                            &decoded
                        }
                        Err(_) => return Err(element_error("element is not valid JSON", item)),
                    },
                    other => other,
                };
                if !matches!(value, RawValue::Object(_)) {
                    return Err(element_error("element is not a JSON object", item));
                }
                rows.push(value.clone());
            }
            parse_rows(&reply, &shapes, DailyCandle::parse, &rows)
        })
        .expect(Expect::List)
        .allow_empty(true);
        self.call(spec).await
    }

    /// `uid` and `actid`, both the client id.
    fn uid_actid(&self) -> Payload {
        Payload::new()
            .with("uid", self.client_id())
            .with("actid", self.client_id())
    }

    /// `uid`, `exch` and `token`, after the exchange is checked.
    fn exchange_token(&self, exchange: &Exchange, token: &str) -> Result<Payload, Error> {
        Ok(Payload::new()
            .with("uid", self.client_id())
            .with("exch", exchange_code(exchange)?)
            .with("token", token))
    }
}
