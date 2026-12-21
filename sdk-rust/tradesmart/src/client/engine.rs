//! The one call path of every client method (contract §2.5, §3.4, §4.2, §5.1–§5.6, §6.3).
//!
//! [`AsyncTradeSmart::call`] normalises the call (the canonical endpoint name decides whether it is state-changing,
//! its rate group and its success words, so no spelling bypasses a rule), then runs the logged block: the runtime and
//! closed-client checks, and per attempt the token check, the rate limit (before every attempt, retries included) and,
//! after a rate-limit wait, the closed-client and token checks again (a token that expired or a `close()` during the
//! wait sends nothing), the body built once (before anything counts as sent: a failure there is definitive), one send through the transport,
//! the classification and the decoding. A read is retried as §5.1 says, decided on the failure's own kind; a
//! state-changing call is sent at most once. An order endpoint gets one outcome line ([`super::outcome`]).
//!
//! Cancellation is dropping the future: before the request is handed off (the runtime check, the token
//! check, the rate-limit wait, the transport's pool wait and connect, a retry's back-off) nothing is sent and no
//! outcome line is logged; after the hand-off of an order the [`OutcomeGuard`] logs `unknown` with the WARNING. The
//! SDK's own read timeout after the hand-off is not a drop: the call returns `Error::OrderStatusUnknown`, whose
//! `source()` is that timeout.

use bytes::Bytes;
use http::header::{AUTHORIZATION, HeaderValue};
use http::{HeaderMap, Uri};
use tokio::time::Instant;

use super::AsyncTradeSmart;
use super::outcome::{OutcomeGuard, is_order_endpoint, log_outcome, payload_id};
use crate::core::classify::{Classified, Expect, classify};
use crate::core::jdata::encode_jdata;
use crate::core::request_names::{RateGroup, canonical_request_name};
use crate::core::retry::{FailureKind, retry_after_header};
use crate::core::success_words::{check_hint, success_rule};
use crate::error::{Error, OrderStatusUnknownError, ResponseParseError};
use crate::log::{SafeText, ts_debug};
use crate::net::failure::TransportFailure;
use crate::net::pool::SendOptions;
use crate::net::transport::{PreparedRequest, RawResponse};
use crate::payload::Payload;
use crate::raw::RawValue;

/// A success handed to a call's decoder.
pub(crate) struct Reply<'a> {
    /// The parsed success (an object, or a list where one is accepted), or `None` for the empty signal (§4.3).
    pub(crate) value: Option<RawValue>,
    /// The endpoint (canonical name).
    pub(crate) endpoint: &'a str,
    /// The HTTP status.
    pub(crate) status: u16,
    /// The body as received.
    pub(crate) body: &'a [u8],
    /// Whether the call is state-changing.
    pub(crate) state_changing: bool,
}

impl Reply<'_> {
    /// The error of a success that cannot be read (`what` names fields only, never values): an
    /// `Error::OrderStatusUnknown` on a state-changing call (the request may have been executed), else an
    /// `Error::ResponseParse`. Neither chains a cause.
    pub(crate) fn unreadable(&self, what: &str) -> Error {
        let body = String::from_utf8_lossy(self.body);
        if self.state_changing {
            let message = format!(
                "{}: {what}; the request may have been executed, check {} before retrying",
                self.endpoint,
                check_hint(self.endpoint)
            );
            return Error::order_status_unknown(OrderStatusUnknownError::new(
                self.endpoint,
                &message,
                Some(self.status),
                Some(&body),
            ));
        }
        Error::response_parse(ResponseParseError::new(
            &format!("{}: {what}", self.endpoint),
            self.endpoint,
            Some(self.status),
            &body,
        ))
    }
}

/// Turns a success into the call's result.
pub(crate) type Decoder<'a, T> = Box<dyn for<'r> FnOnce(Reply<'r>) -> Result<T, Error> + Send + 'a>;

/// One call, described in full before anything is sent. [`AsyncTradeSmart::call`] normalises it, so a spec cannot
/// bypass a safety rule: the endpoint takes its documented spelling, a name the rules know is state-changing and keeps
/// its rate group, an endpoint with success words of its own is state-changing, and a state-changing call never takes
/// the empty signal.
pub(crate) struct CallSpec<'a, T> {
    endpoint: String,
    payload: Payload,
    state_changing: bool,
    rate_group: Option<RateGroup>,
    expect: Expect,
    allow_empty: bool,
    authenticated: bool,
    decode: Decoder<'a, T>,
    ack_id: Option<fn(&T) -> Option<String>>,
}

impl<'a, T> CallSpec<'a, T> {
    /// An authenticated read of `endpoint` expecting an object, decoded by `decode`.
    pub(crate) fn new(
        endpoint: &str,
        payload: Payload,
        decode: impl for<'r> FnOnce(Reply<'r>) -> Result<T, Error> + Send + 'a,
    ) -> Self {
        Self {
            endpoint: endpoint.to_owned(),
            payload,
            state_changing: false,
            rate_group: None,
            expect: Expect::Object,
            allow_empty: false,
            authenticated: true,
            decode: Box::new(decode),
            ack_id: None,
        }
    }

    /// Marks the call state-changing (sent at most once, never retried).
    #[must_use]
    pub(crate) fn state_changing(mut self, state_changing: bool) -> Self {
        self.state_changing = state_changing;
        self
    }

    /// The success shape.
    #[must_use]
    pub(crate) fn expect(mut self, expect: Expect) -> Self {
        self.expect = expect;
        self
    }

    /// A `Not_Ok` "no data" reply is the empty signal (reads only).
    #[must_use]
    pub(crate) fn allow_empty(mut self, allow_empty: bool) -> Self {
        self.allow_empty = allow_empty;
        self
    }

    /// Sends no `Authorization` header (`GenAcsTok` through `generate_session` only).
    #[must_use]
    pub(crate) fn unauthenticated(mut self) -> Self {
        self.authenticated = false;
        self
    }

    /// The acknowledged id of a result, for the outcome line.
    #[must_use]
    pub(crate) fn ack_id(mut self, ack_id: fn(&T) -> Option<String>) -> Self {
        self.ack_id = Some(ack_id);
        self
    }

    /// The spec with the safety rules applied, or the `Error::Configuration` of a name that is not ASCII letters.
    fn normalized(mut self) -> Result<Self, Error> {
        let name = canonical_request_name(&self.endpoint)?;
        let endpoint = name.endpoint.to_owned();
        self.state_changing =
            self.state_changing || name.state_changing || success_rule(&endpoint).own_words();
        if name.rate_group.is_some() {
            self.rate_group = name.rate_group;
        }
        self.allow_empty = self.allow_empty && !self.state_changing;
        self.endpoint = endpoint;
        Ok(self)
    }
}

/// A failed attempt: the error for the caller, and what decides a read's retry.
struct Attempt {
    error: Error,
    kind: FailureKind,
    retry_after: Option<std::time::Duration>,
}

impl AsyncTradeSmart {
    /// Runs `spec`: the one path every client method takes (see the module documentation).
    pub(crate) async fn call<T>(&self, spec: CallSpec<'_, T>) -> Result<T, Error> {
        let mut spec = spec.normalized()?;
        let started = Instant::now();
        let logged = is_order_endpoint(&spec.endpoint);
        let id = logged
            .then(|| payload_id(&spec.endpoint, &spec.payload))
            .flatten();
        let mut guard = OutcomeGuard::new(&spec.endpoint, logged, id.clone());
        let mut sent = false;
        let result = self.attempts(&mut spec, &mut guard, &mut sent).await;
        guard.finish();
        if logged {
            let ack = match (&result, spec.ack_id) {
                (Ok(value), Some(ack_id)) => ack_id(value),
                _ => None,
            };
            log_outcome(&spec.endpoint, &result, ack, id.as_deref(), sent, started);
        }
        result
    }

    /// The attempts of one call (the logged block). `sent` tells, at the end, whether the last attempt's request may
    /// have reached the server.
    async fn attempts<T>(
        &self,
        spec: &mut CallSpec<'_, T>,
        guard: &mut OutcomeGuard,
        sent: &mut bool,
    ) -> Result<T, Error> {
        let inner = &self.inner;
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(Error::configuration(&format!(
                "{}: no tokio runtime to send the request on; call it inside a tokio runtime or use the blocking \
                 client; nothing was sent",
                spec.endpoint
            )));
        }
        if !timers_enabled() {
            return Err(Error::configuration(&format!(
                "{}: no usable tokio runtime: its timers are disabled (build it with enable_all or enable_time); \
                 nothing was sent",
                spec.endpoint
            )));
        }
        let url: Uri = format!("{}/{}", inner.base_url, spec.endpoint)
            .parse()
            .map_err(|_| {
                TransportFailure::build("invalid URL").to_error(spec.state_changing, &spec.endpoint)
            })?;
        let mut body: Option<Bytes> = None;
        let mut attempt: u32 = 0;
        loop {
            let mut headers = self.checked_headers(&spec.endpoint, spec.authenticated)?;
            if let Some(group) = spec.rate_group {
                inner.limiter.acquire(group, &spec.endpoint).await?;
                // Closed, or the token expired or was replaced, during the wait: checked again, so nothing is sent
                // with a stale token or on a closed client (an order then logs `not_sent`, as Python's).
                headers = self.checked_headers(&spec.endpoint, spec.authenticated)?;
            }
            // Built once, before anything counts as sent (contract §5.2).
            let body = match &body {
                Some(b) => b.clone(),
                None => {
                    let b = request_body(&spec.payload)?;
                    self.log_payload(&spec.endpoint, &b);
                    body.insert(b).clone()
                }
            };
            let request = PreparedRequest {
                url: url.clone(),
                headers,
                body,
            };
            let opts = SendOptions {
                state_changing: spec.state_changing,
                on_handed_off: Some(guard.hand_off_hook()),
            };
            let send_started = Instant::now();
            // The live-order driver's build tells its response tap of the hand-off and the response (observes only).
            #[cfg(all(tradesmart_livedriver, feature = "blocking"))]
            let outcome = crate::livedriver_tap::send(
                self.wire_tap(),
                inner.transport.as_ref(),
                &spec.endpoint,
                spec.state_changing,
                request,
                opts,
            )
            .await;
            #[cfg(not(all(tradesmart_livedriver, feature = "blocking")))]
            let outcome = inner.transport.send(request, opts).await;
            guard.disarm();
            let failed = match outcome {
                Err(failure) => {
                    *sent = failure.sent();
                    Attempt {
                        error: failure.to_error(spec.state_changing, &spec.endpoint),
                        kind: failure.kind,
                        retry_after: None,
                    }
                }
                Ok(response) => {
                    *sent = true;
                    log_response(&spec.endpoint, &response, send_started);
                    match finish(spec, &response) {
                        Ok(value) => return Ok(value),
                        Err(mut error) => {
                            // A refusal the server sent names the client's environment and host (contract §4.2).
                            if let Error::Authentication(api) = &mut error {
                                api.message.push_str(&inner.auth_note);
                            }
                            let retry_after = match &error {
                                Error::RateLimit(e) => e.retry_after,
                                _ => None,
                            };
                            Attempt {
                                kind: FailureKind::of_error(&error),
                                error,
                                retry_after,
                            }
                        }
                    }
                }
            };
            let Some(delay) = inner.retry.retry_delay(
                attempt,
                failed.retry_after,
                failed.kind,
                spec.state_changing,
            ) else {
                return Err(failed.error);
            };
            ts_debug!(
                T_TRANSPORT,
                SafeText::owned(format!(
                    "POST /{} attempt {} failed; retrying",
                    spec.endpoint,
                    attempt.saturating_add(1)
                )),
                delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            );
            tokio::time::sleep(delay).await;
            attempt = attempt.saturating_add(1);
        }
    }

    /// The cheap checks before a send (contract §6.3): `Error::Configuration` once the client is closed, else the
    /// headers of the call, with `Authorization` when `authenticated` (`Error::Authentication` for a missing or
    /// expired token).
    fn checked_headers(&self, endpoint: &str, authenticated: bool) -> Result<HeaderMap, Error> {
        self.inner.check_open()?;
        let mut headers = HeaderMap::new();
        if authenticated {
            headers.insert(AUTHORIZATION, self.inner.bearer(endpoint)?);
        }
        Ok(headers)
    }

    /// Logs the request body at DEBUG, redacted, when `log_payloads` is on (off by default: contract §12, §13).
    fn log_payload(&self, endpoint: &str, body: &[u8]) {
        if self.inner.config.log_payloads {
            ts_debug!(
                T_TRANSPORT,
                SafeText::owned(format!(
                    "POST /{endpoint} payload={}",
                    String::from_utf8_lossy(body)
                ))
            );
        }
    }
}

/// Whether the current tokio runtime has its time driver: every wait of a call (the rate limit, the pool, the response)
/// needs it, and tokio panics where a timer is created on a runtime without one, which after the hand-off would leave
/// an order's outcome unknown. Probed before anything counts as sent by creating (never polling) a zero sleep, the
/// one way tokio offers to ask; its panic, if any, is caught here (tokio's own message still reaches the panic hook).
fn timers_enabled() -> bool {
    std::panic::catch_unwind(|| drop(tokio::time::sleep(std::time::Duration::ZERO))).is_ok()
}

/// Logs one response at DEBUG: the endpoint, the HTTP status, the reply's top-level `stat` word when it has one, and
/// the time; never anything else of the body. Only a word of [`KNOWN_STAT_WORDS`] is shown (as received); any other
/// `stat` text is `stat=<other>`, since it is the server's and could hold anything. The `stat` word is looked for only
/// when a subscriber takes the event.
fn log_response(endpoint: &str, response: &RawResponse, started: Instant) {
    ts_debug!(
        T_TRANSPORT,
        SafeText::owned(match stat_word(&response.body) {
            Some(stat) if is_known_stat(&stat) => format!(
                "POST /{endpoint} -> HTTP {} stat=\"{stat}\"",
                response.status
            ),
            Some(_) => format!("POST /{endpoint} -> HTTP {} stat=<other>", response.status),
            None => format!("POST /{endpoint} -> HTTP {}", response.status),
        }),
        elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    );
}

/// The `stat` words a response line may show: the contract's success and refusal words (letter case ignored).
const KNOWN_STAT_WORDS: [&str; 10] = [
    "Ok",
    "Not_Ok",
    "Oi created",
    "Oi replaced",
    "OI created",
    "OI replaced",
    "OI deleted",
    "Invalid Oi",
    "true",
    "false",
];

/// Whether `stat` is one of [`KNOWN_STAT_WORDS`], letter case ignored (no trimming).
fn is_known_stat(stat: &str) -> bool {
    KNOWN_STAT_WORDS
        .iter()
        .any(|word| word.eq_ignore_ascii_case(stat))
}

/// The longest `stat` text read (characters): longer than any known word, so a longer one is never known.
const MAX_STAT_CHARS: usize = 32;

/// The text value of the `stat` key of a JSON object body (top level only), cut to [`MAX_STAT_CHARS`]; `None` for
/// any other body (a list, a scalar, a `stat` that is not text, text that is not JSON). Reads tokens only up to the
/// key, never builds the tree.
fn stat_word(body: &[u8]) -> Option<String> {
    use crate::core::json::{Token, Tokens};
    let mut tokens = Tokens::new(body);
    if !matches!(tokens.next_token(), Ok(Some(Token::ObjectStart))) {
        return None;
    }
    let mut depth: usize = 1;
    let mut stat_next = false;
    while let Ok(Some(token)) = tokens.next_token() {
        match token {
            Token::ObjectStart | Token::ArrayStart => depth = depth.saturating_add(1),
            Token::ObjectEnd | Token::ArrayEnd => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return None;
                }
            }
            Token::Key(key) => {
                stat_next = depth == 1 && key == "stat";
                continue;
            }
            Token::Str(text) if stat_next => {
                return Some(text.chars().take(MAX_STAT_CHARS).collect());
            }
            Token::Str(_) | Token::Number(_) | Token::Bool(_) | Token::Null => {}
        }
        if stat_next {
            return None;
        }
    }
    None
}

/// The request body of `payload` (`jData=...`), built once per call into a buffer sized for it up front
/// ([`body_capacity`]), so writing it never grows the buffer for a body without escapes. The `Bytes` keeps that
/// buffer (no copy) and adds one shared header: at once when the buffer has room left, else at its first clone (a
/// shrink to fit would cost an allocation too); every later handle (the one `call` keeps for a read's retry) only
/// counts a reference.
pub(crate) fn request_body(payload: &Payload) -> Result<Bytes, Error> {
    let mut out = Vec::with_capacity(body_capacity(payload));
    encode_jdata(payload, &mut out)?;
    Ok(Bytes::from(out))
}

/// `jData=`, its length.
const JDATA_PREFIX: usize = 6;
/// The room a decimal, price or integer value takes at most in practice: an `i64` or a `u64` is at most 20 digits
/// and a sign, a price or decimal of an order far fewer; a longer one only grows the buffer.
const NUMBER_ROOM: usize = 24;
/// Room for escapes (`%`, `&`, `+`, quotes, control characters) on top of the estimate.
const ESCAPE_ROOM: usize = 16;

/// The buffer size [`request_body`] starts with for `payload`: `jData=`, every key and text with its quotes, colon
/// and comma, [`NUMBER_ROOM`] per number, and [`ESCAPE_ROOM`]. A walk over the payload's entries, no byte of a text
/// read.
fn body_capacity(payload: &Payload) -> usize {
    JDATA_PREFIX
        .saturating_add(object_room(payload, 0))
        .saturating_add(ESCAPE_ROOM)
}

/// `{`, `}` and each entry: `"key":value,`.
fn object_room(payload: &Payload, depth: usize) -> usize {
    payload.iter().fold(2, |room, (key, value)| {
        room.saturating_add(key.len())
            .saturating_add(4)
            .saturating_add(value_room(value, depth.saturating_add(1)))
    })
}

/// The room of one value; nothing past [`MAX_ESTIMATE_DEPTH`].
fn value_room(value: &crate::payload::Value, depth: usize) -> usize {
    use crate::payload::Value;
    if depth > MAX_ESTIMATE_DEPTH {
        return 0;
    }
    match value {
        Value::Text(s) => s.len().saturating_add(2),
        Value::Decimal(_) | Value::Price(_) | Value::Int(_) | Value::UInt(_) => NUMBER_ROOM,
        Value::Bool(_) => 5,
        Value::Object(p) => object_room(p, depth),
        Value::List(items) => items.iter().fold(2, |room, item| {
            room.saturating_add(1)
                .saturating_add(value_room(item, depth.saturating_add(1)))
        }),
    }
}

/// The estimate stops descending here, so its recursion is bounded (the encoder refuses nesting deeper than 100).
const MAX_ESTIMATE_DEPTH: usize = 100;

/// Classifies one response and decodes a success.
fn finish<T>(spec: &mut CallSpec<'_, T>, response: &RawResponse) -> Result<T, Error> {
    let reply = classified_reply(
        &spec.endpoint,
        response.status,
        &response.headers,
        &response.body,
        spec.state_changing,
        spec.expect,
        spec.allow_empty,
    )?;
    // The decoder runs once: a success returns at once, so it is never needed again.
    let decode = std::mem::replace(
        &mut spec.decode,
        Box::new(|_| Err(Error::tradesmart("decoded twice"))),
    );
    decode(reply)
}

/// Classifies one response of `endpoint` (canonical name, with the call's normalised rules) and gives the [`Reply`]
/// a success's decoder reads, or the error (a server 429's `retry_after` taken from its `Retry-After` header). The
/// one composition of classification and reply, used by the engine and by the benchmark seam alike.
pub(crate) fn classified_reply<'b>(
    endpoint: &'b str,
    status: u16,
    headers: &HeaderMap,
    body: &'b [u8],
    state_changing: bool,
    expect: Expect,
    allow_empty: bool,
) -> Result<Reply<'b>, Error> {
    let value = match classify(endpoint, status, body, state_changing, expect, allow_empty) {
        Classified::Ok(value) => Some(value),
        Classified::Empty => None,
        Classified::Failed(mut error) => {
            if let Error::RateLimit(e) = &mut error {
                if e.api.http_status.is_some() {
                    let header = headers
                        .get(http::header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok());
                    e.retry_after = retry_after_header(status, header);
                }
            }
            return Err(error);
        }
    };
    Ok(Reply {
        value,
        endpoint,
        status,
        body,
        state_changing,
    })
}

/// The `Authorization` value `Bearer <token>`, marked sensitive (the token was checked to be visible ASCII when it
/// was set).
pub(crate) fn bearer_header(token: &str) -> Result<HeaderValue, Error> {
    let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| Error::configuration(crate::auth::UNSENDABLE_TOKEN))?;
    value.set_sensitive(true);
    Ok(value)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use rust_decimal::Decimal;

    use super::*;
    use crate::payload::Value;
    use crate::price::Price;

    #[test]
    fn the_body_buffer_is_sized_for_a_body_without_escapes() {
        let leg = Payload::new()
            .with("prc", Price::from(Decimal::new(-123_456_789, 4)))
            .with("qty", u64::MAX)
            .with("trantype", "B");
        let payloads = [
            Payload::new(),
            Payload::new()
                .with("uid", "SYNTH01")
                .with("tsym", "TESTCO-EQ")
                .with("qty", i64::MIN)
                .with("prc", Decimal::new(200_005, 2))
                .with("amo", true),
            Payload::new()
                .with("uid", "SYNTH01")
                .with("legs", vec![Value::from(leg.clone()), Value::from(leg)])
                .with(
                    "list",
                    vec![Value::from(1_u8), Value::from("ä€𝄞"), Value::from(false)],
                ),
        ];
        for payload in &payloads {
            let body = request_body(payload).unwrap();
            assert!(
                body.len() <= body_capacity(payload),
                "{} > {}: {}",
                body.len(),
                body_capacity(payload),
                String::from_utf8_lossy(&body)
            );
        }
    }

    #[test]
    fn the_estimate_stops_at_its_depth() {
        let mut value = Value::from("x");
        for _ in 0..1_000 {
            value = Value::List(vec![value]);
        }
        let payload = Payload::new().with("deep", value);
        let room = body_capacity(&payload);
        assert!(room < 1_000, "{room}");
        // The encoder refuses it: nothing can be sent.
        assert!(request_body(&payload).unwrap_err().is_request_validation());
    }

    #[test]
    fn a_server_429_reply_takes_its_retry_after_header() {
        let mut headers = HeaderMap::new();
        headers.insert(http::header::RETRY_AFTER, HeaderValue::from_static("3"));
        let body = br#"{"stat":"Not_Ok","emsg":"Too many requests"}"#;
        let Err(error) = classified_reply(
            "OrderBook",
            429,
            &headers,
            body,
            false,
            Expect::Object,
            false,
        ) else {
            panic!("a 429 classified as a success");
        };
        let Error::RateLimit(e) = &error else {
            panic!("{error:?}");
        };
        assert_eq!(e.retry_after, Some(std::time::Duration::from_secs(3)));
    }
}
