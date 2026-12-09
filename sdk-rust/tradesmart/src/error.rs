//! The SDK's error type (contract §4.1): one [`Error`] enum, one variant per error class the SDK
//! raises, with the contract's class tree as predicates.

use std::fmt;
use std::panic::{RefUnwindSafe, UnwindSafe};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::client::SlicedOrderResult;
use crate::core::redact::{
    BODY_LIMIT, redact_body, redact_clean, redact_clean_object, redact_object,
};
use crate::raw::RawObject;
use crate::time_input::FieldInput;

/// Every error the SDK returns: one variant per error class of the contract's taxonomy.
///
/// The contract's classes form a tree (`TradeSmartError` at the root); the variants are its classes, and the
/// `is_*` predicates answer for a class and all its ancestors, so `err.is_api()` is true for every API error and
/// `err.is_order_rejected()` is true for [`Error::PriceBand`] too. [`Error::contract_name`] gives the class name.
/// [`Error::Value`], the contract's `ValueError` (an invalid argument to a helper such as the Greeks), stands outside
/// that tree.
///
/// `Display` and `Debug` never show a token, secret key, checksum or auth code, nor a control or bidi character:
/// every text is redacted, cleaned (control characters become spaces) and redacted again. On the REST call path an error never chains the underlying failure (`source()` is `None`),
/// except an [`Error::OrderStatusUnknown`] caused by the SDK's own timeout after the request was sent, whose
/// source is that timeout.
///
/// Every variant's attributes are boxed, so the error is a tag and one pointer (16 bytes on a 64-bit target) and
/// a `Result<_, Error>` stays small on every call path; field access reads through the box (`e.endpoint`).
#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum Error {
    /// `TradeSmartError`: an error of no more specific class (for example a stream used after it was closed).
    TradeSmart(Box<TradeSmartError>),
    /// `ConfigurationError`: bad configuration, missing keys, a closed client or a bad `request()` name; nothing
    /// was sent.
    Configuration(Box<ConfigurationError>),
    /// `RequestValidationError`: parameters failed the client's validation; nothing was sent.
    RequestValidation(Box<RequestValidationError>),
    /// `SubscriptionLimitError`: more than 1000 stream subscriptions.
    SubscriptionLimit(Box<SubscriptionLimitError>),
    /// `NetworkError` (a `TransportError`): the connection could not be opened or was lost. On an order call it
    /// is returned only when the connection never opened.
    Network(Box<TransportErrorInfo>),
    /// `RequestTimeoutError` (a `TransportError`): a timeout. On an order call it is returned only for a connect
    /// or pool-wait timeout.
    RequestTimeout(Box<TransportErrorInfo>),
    /// `OrderStatusUnknownError`: a state-changing request may or may not have executed. Check `orders()` (or
    /// `pending_gtts()` for the GTT and OCO writes) before acting; never resend automatically.
    OrderStatusUnknown(Box<OrderStatusUnknownError>),
    /// `APIError`: the API answered with an error.
    Api(Box<ApiError>),
    /// `AuthenticationError` (an `APIError`): missing, invalid or expired credentials.
    Authentication(Box<ApiError>),
    /// `RateLimitError` (an `APIError`): a server 429 or the client's rate limiter.
    RateLimit(Box<RateLimitError>),
    /// `NotFoundError` (an `APIError`): HTTP 404.
    NotFound(Box<ApiError>),
    /// `ServerError` (an `APIError`): HTTP 5xx on a read.
    Server(Box<ApiError>),
    /// `OrderRejectedError` (an `APIError`): `Not_Ok` on a state-changing call; the request was not accepted.
    OrderRejected(Box<ApiError>),
    /// `PriceBandError` (an `OrderRejectedError`): `PlaceOrder`, `PlaceMultiOrder`, `ModifyOrder` or `ExitSNOOrder`
    /// refused because the price is outside the exchange's LPP band or circuit limits. The order was not placed;
    /// re-pricing it is the fix.
    PriceBand(Box<ApiError>),
    /// `ResponseParseError`: the body is not the expected JSON (on a read).
    ResponseParse(Box<ResponseParseError>),
    /// `ValueError`: an invalid argument to a helper that calls no server, for example a Greeks input
    /// ([`greeks`](crate::greeks)). The contract's `ValueError` is not a `TradeSmartError`: it is outside the SDK's
    /// class tree, so no other predicate answers for it.
    Value(Box<ValueError>),
}

/// Debug-formats text through [`redact_clean`]: redacted, control and bidi characters replaced by spaces, redacted again.
struct Redacted<'a>(&'a str);

impl fmt::Debug for Redacted<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&redact_clean(self.0), f)
    }
}

/// An error class whose only attribute is its text.
macro_rules! message_error {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[non_exhaustive]
        #[derive(Clone)]
        pub struct $name {
            /// The error text (redacted and cleaned of control characters); it never holds a token, secret key, checksum or
            /// auth code.
            pub message: String,
        }

        impl $name {
            /// The error with `message`, redacted and cleaned.
            pub(crate) fn new(message: &str) -> Self {
                Self { message: redact_clean(message).into_owned() }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&redact_clean(&self.message))
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct(stringify!($name)).field("message", &Redacted(&self.message)).finish()
            }
        }
    };
}

message_error!(
    /// A plain `TradeSmartError` (contract §4.1): an SDK error of no more specific class, such as a stream used
    /// after it was closed.
    TradeSmartError
);
message_error!(
    /// A `ConfigurationError` (contract §4.1): bad configuration, missing keys, a closed client or a bad
    /// `request()` name. Nothing was sent.
    ConfigurationError
);
message_error!(
    /// A `SubscriptionLimitError` (contract §4.1): a stream subscription over the limit (1000).
    SubscriptionLimitError
);
message_error!(
    /// A `ValueError` (the contract's error for an invalid argument): a helper that calls no server refused its input,
    /// for example a Greeks function given a non-positive strike. The text is the Python SDK's; it never holds a price.
    ValueError
);
/// The attributes of a `TransportError` (contract §4.1): [`Error::Network`] or [`Error::RequestTimeout`].
#[non_exhaustive]
#[derive(Clone)]
pub struct TransportErrorInfo {
    /// The error text (redacted and cleaned of control characters); it never holds a token, secret key, checksum or
    /// auth code.
    pub message: String,
    /// False for a failure the same request would meet again (a response over the body cap): never retried.
    pub(crate) retryable: bool,
}

impl TransportErrorInfo {
    /// The error with `message`, redacted and cleaned; retried on a read like any transport failure.
    pub(crate) fn new(message: &str) -> Self {
        Self {
            message: redact_clean(message).into_owned(),
            retryable: true,
        }
    }
}

impl fmt::Display for TransportErrorInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&redact_clean(&self.message))
    }
}

impl fmt::Debug for TransportErrorInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransportErrorInfo")
            .field("message", &Redacted(&self.message))
            .finish()
    }
}

/// One failed check of a [`RequestValidationError`].
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldError {
    /// A short machine-readable kind, for example `value_error`, `enum` or `greater_than_equal` (informative).
    pub kind: String,
    /// The path of the failing field as wire keys (for example `["qty"]`); empty for a rule that spans several
    /// fields.
    pub loc: Vec<String>,
    /// An English description; it never holds the value.
    pub msg: String,
}

/// A `RequestValidationError` (contract §4.1): parameters failed the client's validation. Nothing was sent.
#[non_exhaustive]
#[derive(Clone)]
pub struct RequestValidationError {
    /// `Invalid request parameters: ` followed by the wire keys (or a cross-field rule's message); never a value.
    pub message: String,
    /// One entry per failed check.
    pub errors: Vec<FieldError>,
}

/// The attributes of an `APIError` (contract §4.1), carried by every API error variant.
#[non_exhaustive]
#[derive(Clone)]
pub struct ApiError {
    /// The error text (redacted and cleaned), for example `PlaceOrder failed: <emsg>`.
    pub message: String,
    /// The endpoint name, for example `PlaceOrder` (also for the client's rate limiter).
    pub endpoint: String,
    /// The HTTP status, or `None` for an error raised on the client side.
    pub http_status: Option<u16>,
    /// The server's `emsg` as it sent it (possibly blank); `None` when missing or not a string. Print it only after
    /// cleaning: it may hold control characters. `Debug` shows it redacted and cleaned.
    pub emsg: Option<String>,
    /// The server's `request_time`, or `None`.
    pub request_time: Option<DateTime<Utc>>,
    /// The response object with every secret masked, or `None`. Its strings keep the server's characters; `Debug`
    /// shows them cleaned of control characters.
    pub raw: Option<RawObject>,
}

/// A `RateLimitError` (contract §4.1): a server 429 or the client's rate limiter.
#[non_exhaustive]
#[derive(Clone)]
pub struct RateLimitError {
    /// The `APIError` attributes; `endpoint` is the endpoint name for the client limiter too, whose group appears
    /// only in the message.
    pub api: ApiError,
    /// How long to wait before retrying, or `None` when unknown.
    pub retry_after: Option<Duration>,
}

/// An `OrderStatusUnknownError` (contract §4.1): a state-changing request may or may not have executed.
#[non_exhaustive]
#[derive(Clone)]
pub struct OrderStatusUnknownError {
    /// What happened (redacted and cleaned), for example `read timed out`.
    pub message: String,
    /// The endpoint name, for example `PlaceOrder`.
    pub endpoint: String,
    /// The HTTP status when a response arrived, else `None`.
    pub http_status: Option<u16>,
    /// The response body, redacted, cleaned of control characters and cut to 2000 characters; `None` when no
    /// response arrived.
    pub body: Option<String>,
    /// The partial result when raised by `place_sliced_order`, else `None`.
    pub sliced_result: Option<SlicedOrderResult>,
    /// The SDK's own timeout after the request was sent, else `None` (the one permitted chain; it holds no secret).
    cause: Option<Arc<dyn std::error::Error + Send + Sync + UnwindSafe + RefUnwindSafe>>,
}

/// A `ResponseParseError` (contract §4.1): the body is not the expected JSON.
#[non_exhaustive]
#[derive(Clone)]
pub struct ResponseParseError {
    /// The error text (redacted and cleaned); it names fields only, never values.
    pub message: String,
    /// The endpoint name, for example `Limits`.
    pub endpoint: String,
    /// The HTTP status, or `None`.
    pub http_status: Option<u16>,
    /// The response body, redacted, cleaned of control characters and cut to 2000 characters.
    pub body: String,
}

impl Error {
    /// The contract's class name of this error, for example `"PriceBandError"` or `"APIError"`.
    pub fn contract_name(&self) -> &'static str {
        match self {
            Self::TradeSmart(_) => "TradeSmartError",
            Self::Configuration(_) => "ConfigurationError",
            Self::RequestValidation(_) => "RequestValidationError",
            Self::SubscriptionLimit(_) => "SubscriptionLimitError",
            Self::Network(_) => "NetworkError",
            Self::RequestTimeout(_) => "RequestTimeoutError",
            Self::OrderStatusUnknown(_) => "OrderStatusUnknownError",
            Self::Api(_) => "APIError",
            Self::Authentication(_) => "AuthenticationError",
            Self::RateLimit(_) => "RateLimitError",
            Self::NotFound(_) => "NotFoundError",
            Self::Server(_) => "ServerError",
            Self::OrderRejected(_) => "OrderRejectedError",
            Self::PriceBand(_) => "PriceBandError",
            Self::ResponseParse(_) => "ResponseParseError",
            Self::Value(_) => "ValueError",
        }
    }

    /// Whether this is a `ValueError`: an invalid argument to a helper that calls no server.
    pub fn is_value(&self) -> bool {
        matches!(self, Self::Value(_))
    }

    /// Whether this is a `ConfigurationError`.
    pub fn is_configuration(&self) -> bool {
        matches!(self, Self::Configuration(_))
    }

    /// Whether this is a `RequestValidationError`.
    pub fn is_request_validation(&self) -> bool {
        matches!(self, Self::RequestValidation(_))
    }

    /// Whether this is a `SubscriptionLimitError`.
    pub fn is_subscription_limit(&self) -> bool {
        matches!(self, Self::SubscriptionLimit(_))
    }

    /// Whether this is a `TransportError`: [`Error::Network`] or [`Error::RequestTimeout`].
    pub fn is_transport(&self) -> bool {
        matches!(self, Self::Network(_) | Self::RequestTimeout(_))
    }

    /// Whether this is a `NetworkError`.
    pub fn is_network(&self) -> bool {
        matches!(self, Self::Network(_))
    }

    /// Whether this is a `RequestTimeoutError`.
    pub fn is_request_timeout(&self) -> bool {
        matches!(self, Self::RequestTimeout(_))
    }

    /// Whether this is an `OrderStatusUnknownError`.
    pub fn is_order_status_unknown(&self) -> bool {
        matches!(self, Self::OrderStatusUnknown(_))
    }

    /// Whether this is an `APIError` or one of its subclasses (authentication, rate limit, not found, server,
    /// order rejected, price band).
    pub fn is_api(&self) -> bool {
        self.as_api().is_some()
    }

    /// Whether this is an `AuthenticationError`.
    pub fn is_authentication(&self) -> bool {
        matches!(self, Self::Authentication(_))
    }

    /// Whether this is a `RateLimitError`.
    pub fn is_rate_limit(&self) -> bool {
        matches!(self, Self::RateLimit(_))
    }

    /// Whether this is a `NotFoundError`.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound(_))
    }

    /// Whether this is a `ServerError`.
    pub fn is_server(&self) -> bool {
        matches!(self, Self::Server(_))
    }

    /// Whether this is an `OrderRejectedError`, including its subclass `PriceBandError`.
    pub fn is_order_rejected(&self) -> bool {
        matches!(self, Self::OrderRejected(_) | Self::PriceBand(_))
    }

    /// Whether this is a `PriceBandError`.
    pub fn is_price_band(&self) -> bool {
        matches!(self, Self::PriceBand(_))
    }

    /// Whether this is a `ResponseParseError`.
    pub fn is_response_parse(&self) -> bool {
        matches!(self, Self::ResponseParse(_))
    }

    /// The `APIError` attributes of any API error variant (for a rate limit, [`RateLimitError::api`]); `None`
    /// for the other classes.
    pub fn as_api(&self) -> Option<&ApiError> {
        match self {
            Self::Api(e)
            | Self::Authentication(e)
            | Self::NotFound(e)
            | Self::Server(e)
            | Self::OrderRejected(e)
            | Self::PriceBand(e) => Some(&**e),
            Self::RateLimit(e) => Some(&e.api),
            _ => None,
        }
    }

    /// A plain `TradeSmartError` with `message` (redacted and cleaned).
    pub(crate) fn tradesmart(message: &str) -> Self {
        Self::TradeSmart(Box::new(TradeSmartError::new(message)))
    }

    /// A `ValueError` with `message` (redacted and cleaned).
    pub(crate) fn value(message: impl Into<String>) -> Self {
        Self::Value(Box::new(ValueError::new(&message.into())))
    }

    /// A `ConfigurationError` with `message` (redacted and cleaned).
    pub(crate) fn configuration(message: &str) -> Self {
        Self::Configuration(Box::new(ConfigurationError::new(message)))
    }

    /// A `SubscriptionLimitError` with `message` (redacted and cleaned).
    pub(crate) fn subscription_limit(message: &str) -> Self {
        Self::SubscriptionLimit(Box::new(SubscriptionLimitError::new(message)))
    }

    /// A `NetworkError` with `message` (redacted and cleaned).
    pub(crate) fn network(message: &str) -> Self {
        Self::Network(Box::new(TransportErrorInfo::new(message)))
    }

    /// A `NetworkError` with `message` (redacted and cleaned) that a read never retries: the same request would
    /// meet it again (a response over the body cap).
    pub(crate) fn network_not_retried(message: &str) -> Self {
        let mut info = TransportErrorInfo::new(message);
        info.retryable = false;
        Self::Network(Box::new(info))
    }

    /// A `RequestTimeoutError` with `message` (redacted and cleaned).
    pub(crate) fn request_timeout(message: &str) -> Self {
        Self::RequestTimeout(Box::new(TransportErrorInfo::new(message)))
    }

    /// An `OrderStatusUnknownError` with the attributes `e`.
    pub(crate) fn order_status_unknown(e: OrderStatusUnknownError) -> Self {
        Self::OrderStatusUnknown(Box::new(e))
    }

    /// A `ResponseParseError` with the attributes `e`.
    pub(crate) fn response_parse(e: ResponseParseError) -> Self {
        Self::ResponseParse(Box::new(e))
    }

    /// A `RateLimitError` with the attributes `e`.
    pub(crate) fn rate_limit(e: RateLimitError) -> Self {
        Self::RateLimit(Box::new(e))
    }

    /// A plain `APIError` with the attributes `e`.
    pub(crate) fn api(e: ApiError) -> Self {
        Self::Api(Box::new(e))
    }

    /// An `AuthenticationError` with the attributes `e`.
    pub(crate) fn authentication(e: ApiError) -> Self {
        Self::Authentication(Box::new(e))
    }

    /// A `NotFoundError` with the attributes `e`.
    pub(crate) fn not_found(e: ApiError) -> Self {
        Self::NotFound(Box::new(e))
    }

    /// A `ServerError` with the attributes `e`.
    pub(crate) fn server(e: ApiError) -> Self {
        Self::Server(Box::new(e))
    }

    /// An `OrderRejectedError` with the attributes `e`.
    pub(crate) fn order_rejected(e: ApiError) -> Self {
        Self::OrderRejected(Box::new(e))
    }

    /// A `PriceBandError` with the attributes `e`.
    pub(crate) fn price_band(e: ApiError) -> Self {
        Self::PriceBand(Box::new(e))
    }

    /// A `RequestValidationError` for one failed check of the wire key `field` (empty for a rule that spans
    /// several fields: its `msg` then names the rule). The text is `Invalid request parameters: <field>` (or
    /// `<msg>`); it never holds the value.
    pub(crate) fn validation(field: &str, kind: &str, msg: &str) -> Self {
        let (loc, name) = if field.is_empty() {
            (Vec::new(), msg)
        } else {
            (vec![field.to_owned()], field)
        };
        Self::RequestValidation(Box::new(RequestValidationError {
            message: redact_clean(&format!("Invalid request parameters: {name}")).into_owned(),
            errors: vec![FieldError {
                kind: kind.to_owned(),
                loc,
                msg: msg.to_owned(),
            }],
        }))
    }

    /// A `RequestValidationError` of the failed checks `errors` (at least one). The text is
    /// `Invalid request parameters: ` followed by each failing path (`a.b`), or a cross-field rule's `msg` where an
    /// entry has no path, sorted and once each; it never holds a value.
    pub(crate) fn validation_errors(errors: Vec<FieldError>) -> Self {
        let mut names: Vec<String> = errors
            .iter()
            .map(|e| {
                if e.loc.is_empty() {
                    e.msg.clone()
                } else {
                    e.loc.join(".")
                }
            })
            .collect();
        names.sort();
        names.dedup();
        Self::RequestValidation(Box::new(RequestValidationError {
            message: redact_clean(&format!("Invalid request parameters: {}", names.join(", ")))
                .into_owned(),
            errors,
        }))
    }

    /// A `RequestValidationError` for several failed checks, each `(wire key, kind, msg)`, kept in `errors` in the
    /// order given. The text is `Invalid request parameters: <key>, <key>` with the keys sorted and each named once,
    /// as Python's (`cnt, strprc`); it never holds a value.
    pub(crate) fn validation_fields(checks: &[(&str, &str, &str)]) -> Self {
        let mut names: Vec<&str> = checks.iter().map(|(field, _, _)| *field).collect();
        names.sort_unstable();
        names.dedup();
        Self::RequestValidation(Box::new(RequestValidationError {
            message: redact_clean(&format!("Invalid request parameters: {}", names.join(", ")))
                .into_owned(),
            errors: checks
                .iter()
                .map(|(field, kind, msg)| FieldError {
                    kind: (*kind).to_owned(),
                    loc: vec![(*field).to_owned()],
                    msg: (*msg).to_owned(),
                })
                .collect(),
        }))
    }

    /// A `RequestValidationError` with its own text `message` and one failed check at the path `loc` (for example
    /// `Invalid request parameters: instruments.0 (unknown exchange)` at `["instruments", "0"]`). Neither may hold
    /// a value.
    pub(crate) fn validation_at(message: &str, loc: &[&str], kind: &str, msg: &str) -> Self {
        Self::RequestValidation(Box::new(RequestValidationError {
            message: redact_clean(message).into_owned(),
            errors: vec![FieldError {
                kind: kind.to_owned(),
                loc: loc.iter().map(|part| (*part).to_owned()).collect(),
                msg: msg.to_owned(),
            }],
        }))
    }
}

impl From<FieldInput> for Error {
    /// A refused request value is a `RequestValidationError` on its field.
    fn from(e: FieldInput) -> Self {
        Self::validation(e.field, "value_error", e.reason)
    }
}

impl ApiError {
    /// The attributes of an API error: `message` redacted, `emsg` kept as the server sent it, `raw` with every
    /// secret masked.
    pub(crate) fn new(
        message: &str,
        endpoint: &str,
        http_status: Option<u16>,
        emsg: Option<&str>,
        request_time: Option<DateTime<Utc>>,
        raw: Option<&RawObject>,
    ) -> Self {
        Self {
            message: redact_clean(message).into_owned(),
            endpoint: endpoint.to_owned(),
            http_status,
            emsg: emsg.map(str::to_owned),
            request_time,
            raw: raw.map(redact_object),
        }
    }
}

impl RateLimitError {
    /// A rate-limit error with the API attributes and the wait, if known.
    pub(crate) fn new(api: ApiError, retry_after: Option<Duration>) -> Self {
        Self { api, retry_after }
    }
}

impl OrderStatusUnknownError {
    /// An unknown outcome of `endpoint`: `message` redacted, `body` (when a response arrived) redacted and cut to
    /// 2000 characters.
    pub(crate) fn new(
        endpoint: &str,
        message: &str,
        http_status: Option<u16>,
        body: Option<&str>,
    ) -> Self {
        Self {
            message: redact_clean(message).into_owned(),
            endpoint: endpoint.to_owned(),
            http_status,
            body: body.map(|b| redact_body(b, BODY_LIMIT)),
            sliced_result: None,
            cause: None,
        }
    }

    /// The same error caused by the SDK's own timeout after the request was sent: `source()` is
    /// that timeout. Only for a cause that holds no secret.
    pub(crate) fn with_source<E>(mut self, cause: E) -> Self
    where
        E: std::error::Error + Send + Sync + UnwindSafe + RefUnwindSafe + 'static,
    {
        self.cause = Some(Arc::new(cause));
        self
    }
}

impl ResponseParseError {
    /// A parse error of `endpoint`: `message` redacted, `body` redacted and cut to 2000 characters.
    pub(crate) fn new(message: &str, endpoint: &str, http_status: Option<u16>, body: &str) -> Self {
        Self {
            message: redact_clean(message).into_owned(),
            endpoint: endpoint.to_owned(),
            http_status,
            body: redact_body(body, BODY_LIMIT),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TradeSmart(e) => fmt::Display::fmt(e, f),
            Self::Configuration(e) => fmt::Display::fmt(e, f),
            Self::RequestValidation(e) => fmt::Display::fmt(e, f),
            Self::SubscriptionLimit(e) => fmt::Display::fmt(e, f),
            Self::Network(e) | Self::RequestTimeout(e) => fmt::Display::fmt(e, f),
            Self::OrderStatusUnknown(e) => fmt::Display::fmt(e, f),
            Self::Api(e)
            | Self::Authentication(e)
            | Self::NotFound(e)
            | Self::Server(e)
            | Self::OrderRejected(e)
            | Self::PriceBand(e) => fmt::Display::fmt(e, f),
            Self::RateLimit(e) => fmt::Display::fmt(e, f),
            Self::ResponseParse(e) => fmt::Display::fmt(e, f),
            Self::Value(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::OrderStatusUnknown(e) => e
                .cause
                .as_deref()
                .map(|cause| cause as &(dyn std::error::Error + 'static)),
            _ => None,
        }
    }
}

impl fmt::Display for RequestValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&redact_clean(&self.message))
    }
}

impl fmt::Debug for RequestValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestValidationError")
            .field("message", &Redacted(&self.message))
            .field("errors", &self.errors)
            .finish()
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&redact_clean(&self.message))
    }
}

impl fmt::Debug for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiError")
            .field("message", &Redacted(&self.message))
            .field("endpoint", &Redacted(&self.endpoint))
            .field("http_status", &self.http_status)
            .field("emsg", &self.emsg.as_deref().map(Redacted))
            .field("request_time", &self.request_time)
            .field("raw", &self.raw.as_ref().map(redact_clean_object))
            .finish()
    }
}

impl fmt::Display for RateLimitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.api, f)
    }
}

impl fmt::Debug for RateLimitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RateLimitError")
            .field("api", &self.api)
            .field("retry_after", &self.retry_after)
            .finish()
    }
}

impl fmt::Display for OrderStatusUnknownError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = format!("{}: order status unknown: {}", self.endpoint, self.message);
        f.write_str(&redact_clean(&text))
    }
}

impl fmt::Debug for OrderStatusUnknownError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cause = self.cause.as_ref().map(|c| c.to_string());
        f.debug_struct("OrderStatusUnknownError")
            .field("message", &Redacted(&self.message))
            .field("endpoint", &Redacted(&self.endpoint))
            .field("http_status", &self.http_status)
            .field("body", &self.body.as_deref().map(Redacted))
            .field("sliced_result", &self.sliced_result)
            .field("source", &cause.as_deref().map(Redacted))
            .finish()
    }
}

impl fmt::Display for ResponseParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&redact_clean(&self.message))
    }
}

impl fmt::Debug for ResponseParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResponseParseError")
            .field("message", &Redacted(&self.message))
            .field("endpoint", &Redacted(&self.endpoint))
            .field("http_status", &self.http_status)
            .field("body", &Redacted(&self.body))
            .finish()
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;
    use crate::core::json::parse_json;
    use crate::raw::RawValue;
    use std::error::Error as _;

    type Predicate = fn(&Error) -> bool;

    /// Every class predicate, by its contract class name.
    const PREDICATES: &[(&str, Predicate)] = &[
        ("ConfigurationError", Error::is_configuration),
        ("RequestValidationError", Error::is_request_validation),
        ("SubscriptionLimitError", Error::is_subscription_limit),
        ("TransportError", Error::is_transport),
        ("NetworkError", Error::is_network),
        ("RequestTimeoutError", Error::is_request_timeout),
        ("OrderStatusUnknownError", Error::is_order_status_unknown),
        ("APIError", Error::is_api),
        ("AuthenticationError", Error::is_authentication),
        ("RateLimitError", Error::is_rate_limit),
        ("NotFoundError", Error::is_not_found),
        ("ServerError", Error::is_server),
        ("OrderRejectedError", Error::is_order_rejected),
        ("PriceBandError", Error::is_price_band),
        ("ResponseParseError", Error::is_response_parse),
        ("ValueError", Error::is_value),
    ];

    fn api(endpoint: &str) -> ApiError {
        ApiError::new(
            &format!("{endpoint} failed: x"),
            endpoint,
            Some(400),
            Some("x"),
            None,
            None,
        )
    }

    /// Contract §4.1, one row per variant: the error, its class name and its classes up to (not including)
    /// `TradeSmartError`, which every error is.
    fn table() -> Vec<(Error, &'static str, &'static [&'static str])> {
        vec![
            (
                Error::tradesmart("stream is closed"),
                "TradeSmartError",
                &[],
            ),
            (
                Error::configuration("client is closed"),
                "ConfigurationError",
                &["ConfigurationError"],
            ),
            (
                Error::validation("qty", "greater_than_equal", "must be at least 1"),
                "RequestValidationError",
                &["RequestValidationError"],
            ),
            (
                Error::subscription_limit("too many"),
                "SubscriptionLimitError",
                &["SubscriptionLimitError"],
            ),
            (
                Error::network("connection refused"),
                "NetworkError",
                &["NetworkError", "TransportError"],
            ),
            (
                Error::request_timeout("read timed out"),
                "RequestTimeoutError",
                &["RequestTimeoutError", "TransportError"],
            ),
            (
                Error::order_status_unknown(OrderStatusUnknownError::new(
                    "PlaceOrder",
                    "timed out",
                    None,
                    None,
                )),
                "OrderStatusUnknownError",
                &["OrderStatusUnknownError"],
            ),
            (Error::api(api("Limits")), "APIError", &["APIError"]),
            (
                Error::authentication(api("Limits")),
                "AuthenticationError",
                &["AuthenticationError", "APIError"],
            ),
            (
                Error::rate_limit(RateLimitError::new(
                    api("PlaceOrder"),
                    Some(Duration::from_millis(250)),
                )),
                "RateLimitError",
                &["RateLimitError", "APIError"],
            ),
            (
                Error::not_found(api("Limits")),
                "NotFoundError",
                &["NotFoundError", "APIError"],
            ),
            (
                Error::server(api("Limits")),
                "ServerError",
                &["ServerError", "APIError"],
            ),
            (
                Error::order_rejected(api("CancelOrder")),
                "OrderRejectedError",
                &["OrderRejectedError", "APIError"],
            ),
            (
                Error::price_band(api("PlaceOrder")),
                "PriceBandError",
                &["PriceBandError", "OrderRejectedError", "APIError"],
            ),
            (
                Error::response_parse(ResponseParseError::new(
                    "Limits: response is not JSON",
                    "Limits",
                    Some(200),
                    "<html>",
                )),
                "ResponseParseError",
                &["ResponseParseError"],
            ),
            (
                Error::value("strike must be a positive finite number"),
                "ValueError",
                &["ValueError"],
            ),
        ]
    }

    #[test]
    fn every_variant_answers_each_ancestor_predicate_as_section_4_1_says() {
        let rows = table();
        assert_eq!(rows.len(), 16, "one row per variant");
        let mut failures = Vec::new();
        for (err, name, classes) in &rows {
            if err.contract_name() != *name {
                failures.push(format!(
                    "{name}: contract_name() = {:?}",
                    err.contract_name()
                ));
            }
            for (class, predicate) in PREDICATES {
                let want = classes.contains(class);
                if predicate(err) != want {
                    failures.push(format!("{name}: is {class} = {}, want {want}", !want));
                }
            }
            if err.as_api().is_some() != classes.contains(&"APIError") {
                failures.push(format!("{name}: as_api() is wrong"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn as_api_gives_the_api_fields_of_every_api_class() {
        let err = Error::rate_limit(RateLimitError::new(api("PlaceOrder"), None));
        assert_eq!(
            err.as_api().map(|a| a.endpoint.as_str()),
            Some("PlaceOrder")
        );
        let err = Error::price_band(api("ModifyOrder"));
        assert_eq!(err.as_api().map(|a| a.http_status), Some(Some(400)));
    }

    #[test]
    fn source_is_none_for_every_variant_built_on_the_rest_path() {
        for (err, name, _) in table() {
            assert!(err.source().is_none(), "{name} has a source");
        }
    }

    #[derive(Debug)]
    struct Elapsed;
    impl fmt::Display for Elapsed {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("deadline has elapsed")
        }
    }
    impl std::error::Error for Elapsed {}

    #[test]
    fn an_unknown_outcome_after_the_sdk_timeout_keeps_the_timeout_as_its_source() {
        let err = Error::order_status_unknown(
            OrderStatusUnknownError::new("PlaceOrder", "read timed out", None, None)
                .with_source(Elapsed),
        );
        let source = err.source().expect("a source");
        assert_eq!(source.to_string(), "deadline has elapsed");
        let copy = err.clone();
        assert!(copy.source().is_some());
    }

    fn body_object(json: &str) -> RawObject {
        match parse_json(json.as_bytes()).unwrap() {
            RawValue::Object(o) => o,
            other => panic!("not an object: {other:?}"),
        }
    }

    const SECRET_BODY: &str = r#"{"stat":"Not_Ok","emsg":"Session Expired susertoken=abc","susertoken":"abc","nested":{"Authorization":"Bearer abc"}}"#;

    #[test]
    fn display_and_debug_of_an_api_error_built_from_a_body_with_a_token_hold_no_token() {
        let raw = body_object(SECRET_BODY);
        let api = ApiError::new(
            "Limits failed: Session Expired susertoken=abc",
            "Limits",
            Some(401),
            Some("Session Expired susertoken=abc"),
            None,
            Some(&raw),
        );
        for err in [
            Error::authentication(api.clone()),
            Error::rate_limit(RateLimitError::new(api.clone(), None)),
            Error::price_band(api),
        ] {
            let shown = format!("{err} {err:?} {err:#?}");
            assert!(!shown.contains("abc"), "{shown}");
            assert!(
                shown.contains("Limits failed: Session Expired susertoken=***"),
                "{shown}"
            );
        }
        let err = Error::authentication(ApiError::new("m", "Limits", None, None, None, Some(&raw)));
        let Error::Authentication(a) = &err else {
            unreachable!()
        };
        let kept = a.raw.as_ref().unwrap();
        assert_eq!(
            kept.get("susertoken"),
            Some(&RawValue::String("***".into()))
        );
        assert_eq!(
            kept.keys().collect::<Vec<_>>(),
            raw.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn the_emsg_attribute_keeps_the_server_text_but_never_shows_a_secret() {
        let api = ApiError::new(
            "Limits failed: bad susertoken=***",
            "Limits",
            Some(400),
            Some("bad\nsusertoken=abc"),
            None,
            None,
        );
        assert_eq!(api.emsg.as_deref(), Some("bad\nsusertoken=abc"));
        let shown = format!("{api:?}");
        assert!(!shown.contains("abc"), "{shown}");
    }

    /// Server text that hides a token behind a control character, plus DEL, a C1 control (CSI) and a bidi override.
    const SPLIT_TOKEN: &str = "Bearer\u{1b}abc123 \u{202e}x\u{9b}y\u{7f}z";

    /// No token, and none of the characters cleaning removes, in `shown`.
    fn assert_clean(shown: &str) {
        assert!(!shown.contains("abc123"), "{shown}");
        for c in ['\u{1b}', '\u{202e}', '\u{9b}', '\u{7f}'] {
            assert!(!shown.contains(c), "U+{:04X} in {shown:?}", u32::from(c));
        }
    }

    #[test]
    fn debug_of_emsg_cleans_then_redacts_a_token_split_by_a_control_character() {
        let api = ApiError::new(
            "Limits failed",
            "Limits",
            Some(400),
            Some(SPLIT_TOKEN),
            None,
            None,
        );
        assert_eq!(
            api.emsg.as_deref(),
            Some(SPLIT_TOKEN),
            "the attribute stays as sent"
        );
        let shown = format!("{api:?} {api:#?}");
        assert_clean(&shown);
        assert!(shown.contains("Bearer ***"), "{shown}");
        let err = Error::authentication(api);
        assert_clean(&format!("{err:?}"));
    }

    #[test]
    fn debug_of_raw_cleans_then_redacts_every_string_value() {
        let mut nested = RawObject::new();
        nested.insert("note".into(), RawValue::String(SPLIT_TOKEN.into()));
        let mut raw = RawObject::new();
        raw.insert("stat".into(), RawValue::String("Not_Ok".into()));
        raw.insert("emsg".into(), RawValue::String(SPLIT_TOKEN.into()));
        raw.insert(
            "list".into(),
            RawValue::Array(vec![RawValue::Object(nested)]),
        );
        raw.insert(format!("k{}", '\u{202e}'), RawValue::Null);
        let api = ApiError::new("m", "Limits", None, None, None, Some(&raw));
        let shown = format!("{api:?}");
        assert_clean(&shown);
        assert!(shown.contains(r#""emsg":"Bearer *** "#), "{shown}");
        assert!(shown.contains(r#""note":"Bearer *** "#), "{shown}");
        assert!(shown.contains(r#""stat":"Not_Ok""#), "{shown}");
    }

    #[test]
    fn display_and_debug_of_every_text_field_are_cleaned_too() {
        let errors = [
            Error::network(SPLIT_TOKEN),
            Error::order_status_unknown(OrderStatusUnknownError::new(
                "PlaceOrder",
                SPLIT_TOKEN,
                Some(502),
                Some(SPLIT_TOKEN),
            )),
            Error::response_parse(ResponseParseError::new(
                SPLIT_TOKEN,
                "Limits",
                None,
                SPLIT_TOKEN,
            )),
            Error::api(ApiError::new(SPLIT_TOKEN, "Limits", None, None, None, None)),
        ];
        for err in errors {
            assert_clean(&format!("{err} {err:?}"));
        }
        // The stored SDK texts and bodies are cleaned when built (the emsg attribute alone stays as sent).
        let Error::Network(info) = Error::network(SPLIT_TOKEN) else {
            unreachable!()
        };
        assert_clean(&info.message);
        let unknown =
            OrderStatusUnknownError::new("PlaceOrder", SPLIT_TOKEN, None, Some(SPLIT_TOKEN));
        assert_clean(&unknown.message);
        assert_clean(unknown.body.as_deref().unwrap());
        let json_body = r#"{"stat":"Not_Ok","emsg":"Bearer\u001babc123 \u202ex"}"#;
        let parse = ResponseParseError::new(SPLIT_TOKEN, "Limits", None, json_body);
        assert_clean(&parse.message);
        assert_clean(&parse.body);
        assert!(!parse.body.contains("\\u001b"), "{}", parse.body);
        assert!(parse.body.contains("Bearer ***"), "{}", parse.body);
    }

    #[test]
    fn unknown_and_parse_errors_keep_a_redacted_body_cut_to_2000_characters() {
        let err =
            OrderStatusUnknownError::new("PlaceOrder", "not JSON", Some(502), Some(SECRET_BODY));
        let body = err.body.clone().unwrap();
        assert!(!body.contains("abc"), "{body}");
        assert!(body.contains(r#""susertoken":"***""#), "{body}");
        let e = Error::order_status_unknown(err);
        assert_eq!(e.to_string(), "PlaceOrder: order status unknown: not JSON");
        let shown = format!("{e} {e:?}");
        assert!(!shown.contains("abc"), "{shown}");

        let long = format!("<html>{}</html> susertoken=abc", "é".repeat(3000));
        let err =
            ResponseParseError::new("Limits: response is not JSON", "Limits", Some(200), &long);
        assert_eq!(err.body.chars().count(), BODY_LIMIT);
        let err = OrderStatusUnknownError::new("PlaceOrder", "not JSON", None, Some(&long));
        assert_eq!(
            err.body.as_deref().map(|b| b.chars().count()),
            Some(BODY_LIMIT)
        );
        let short = ResponseParseError::new("m", "Limits", None, "Bearer abc");
        assert_eq!(short.body, "Bearer ***");
    }

    #[test]
    fn messages_are_redacted_when_built_and_when_shown() {
        let err = Error::network("connect to host failed: Authorization: Bearer abc");
        assert!(!format!("{err} {err:?}").contains("abc"));
        let Error::Network(info) = &err else {
            unreachable!()
        };
        assert!(!info.message.contains("abc"));
        let err = Error::configuration("bad secret_key=abc");
        assert_eq!(err.to_string(), "bad secret_key=***");
        let err = Error::response_parse(ResponseParseError::new(
            "susertoken=abc",
            "Limits",
            None,
            "",
        ));
        assert!(!format!("{err} {err:?}").contains("abc"));
    }

    #[test]
    fn display_is_the_message_and_the_unknown_error_names_its_endpoint() {
        assert_eq!(
            Error::tradesmart("stream is closed").to_string(),
            "stream is closed"
        );
        assert_eq!(
            Error::configuration("client is closed; create a new client").to_string(),
            "client is closed; create a new client"
        );
        assert_eq!(
            Error::subscription_limit("over 1000").to_string(),
            "over 1000"
        );
        assert_eq!(
            Error::request_timeout("read timed out").to_string(),
            "read timed out"
        );
        assert_eq!(Error::api(api("Limits")).to_string(), "Limits failed: x");
        assert_eq!(
            Error::rate_limit(RateLimitError::new(api("PlaceOrder"), None)).to_string(),
            "PlaceOrder failed: x"
        );
    }

    #[test]
    fn a_value_error_is_its_message_redacted_and_cleaned() {
        let err = Error::value(String::from("rate must be a finite number, got nan"));
        assert_eq!(err.to_string(), "rate must be a finite number, got nan");
        assert!(err.is_value() && !err.is_api() && !err.is_configuration());
        assert_eq!(err.contract_name(), "ValueError");
        let Error::Value(v) = &err else {
            unreachable!()
        };
        assert_eq!(v.message, "rate must be a finite number, got nan");
        let err = Error::value(SPLIT_TOKEN);
        assert_clean(&format!("{err} {err:?}"));
        let Error::Value(v) = &err else {
            unreachable!()
        };
        assert_clean(&v.message);
        assert!(format!("{err:?}").starts_with("Value(ValueError {"));
    }

    #[test]
    fn validation_names_the_wire_key_never_the_value() {
        let err = Error::validation("qty", "greater_than_equal", "must be at least 1");
        assert_eq!(err.to_string(), "Invalid request parameters: qty");
        let Error::RequestValidation(v) = &err else {
            unreachable!()
        };
        assert_eq!(v.message, "Invalid request parameters: qty");
        assert_eq!(
            v.errors,
            [FieldError {
                kind: "greater_than_equal".into(),
                loc: vec!["qty".into()],
                msg: "must be at least 1".into(),
            }]
        );
        // A rule over several fields: no wire key, the rule's message instead.
        let err = Error::validation("", "value_error", "MTF is not offered for MCX");
        assert_eq!(
            err.to_string(),
            "Invalid request parameters: MTF is not offered for MCX"
        );
        let Error::RequestValidation(v) = &err else {
            unreachable!()
        };
        assert!(v.errors[0].loc.is_empty());
    }

    #[test]
    fn validation_fields_sorts_the_names_in_the_message_and_keeps_the_errors_in_order() {
        // As Python: the message joins the sorted, distinct names; `errors` keeps the checks as given.
        let err = Error::validation_fields(&[
            ("strprc", "value_error", "price must not be blank"),
            ("cnt", "less_than_equal", "must be at most 50"),
            ("cnt", "value_error", "a second check on cnt"),
        ]);
        assert_eq!(err.to_string(), "Invalid request parameters: cnt, strprc");
        let Error::RequestValidation(v) = &err else {
            unreachable!()
        };
        let locs: Vec<&str> = v.errors.iter().map(|e| e.loc[0].as_str()).collect();
        assert_eq!(locs, ["strprc", "cnt", "cnt"]);
    }

    #[test]
    fn a_refused_time_input_is_a_validation_error_on_field_time() {
        let err: Error = FieldInput {
            field: "time",
            reason: "a naive date-time has no time zone",
        }
        .into();
        assert!(err.is_request_validation());
        assert_eq!(err.to_string(), "Invalid request parameters: time");
        let Error::RequestValidation(v) = &err else {
            unreachable!()
        };
        assert_eq!(v.errors[0].kind, "value_error");
        assert_eq!(v.errors[0].loc, ["time"]);
        assert_eq!(v.errors[0].msg, "a naive date-time has no time zone");
    }

    #[test]
    fn the_error_is_a_tag_and_one_pointer() {
        // Every `Result<_, Error>` carries the error's size: each variant's payload is boxed.
        let size = std::mem::size_of::<Error>();
        assert!(size <= 16, "size_of::<Error>() = {size}");
        #[cfg(target_pointer_width = "64")]
        assert_eq!(size, 16, "a tag and one pointer");
        assert!(std::mem::size_of::<Result<(), Error>>() <= 16);
    }

    #[test]
    fn the_error_is_send_sync_static_and_clone() {
        fn check<
            T: Send + Sync + Clone + UnwindSafe + RefUnwindSafe + std::error::Error + 'static,
        >() {
        }
        check::<Error>();
    }
}
