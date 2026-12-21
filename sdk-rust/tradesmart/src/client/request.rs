//! `request()` (contract §2.5) and `generate_session()` (§6.1, §6.3).

use super::engine::{CallSpec, Reply};
use super::{AsyncTradeSmart, RequestOptions, utc_now};
use crate::auth::{AccessToken, compute_checksum};
use crate::core::classify::Expect;
use crate::core::fields::py_strip;
use crate::core::request_names::canonical_request_name;
use crate::error::{ApiError, Error, ResponseParseError};
use crate::payload::Payload;
use crate::raw::RawValue;

/// The login endpoint.
pub(crate) const GEN_ACS_TOK: &str = "GenAcsTok";

/// The acknowledged id of a `request()` result for the outcome line: its `al_id` for the GTT and OCO writes, else
/// its `norenordno`, when that is text.
fn request_ack(endpoint_is_alert: bool) -> fn(&RawValue) -> Option<String> {
    fn field(value: &RawValue, key: &str) -> Option<String> {
        match value {
            RawValue::Object(o) => match o.get(key) {
                Some(RawValue::String(s)) => Some(s.clone()),
                _ => None,
            },
            _ => None,
        }
    }
    if endpoint_is_alert {
        |v| field(v, "al_id")
    } else {
        |v| field(v, "norenordno")
    }
}

impl AsyncTradeSmart {
    /// Calls any endpoint (contract §2.5): the escape hatch for endpoints without a method of their own. Returns the
    /// parsed body as it came (an object with its keys in order, or a list; numbers as their exact text), with no
    /// endpoint-specific decoding.
    ///
    /// `endpoint` is trimmed of whitespace and slashes and must then be ASCII letters only. The names the safety and
    /// rate-limit rules know (`PlaceOrder`, `ModifyOrder`, `CancelOrder`, `ExitSNOOrder`, `PlaceMultiOrder`,
    /// `GenAcsTok`, the GTT, OCO and iceberg writes, `GetQuotes`, `GetQuotesMultiple`, `TPSeries`, `GetOptionChain`)
    /// match ignoring letter case and take their documented spelling, so `"placeorder"` is `PlaceOrder`:
    /// state-changing (sent at most once, never retried, logged in the order outcome log) and in the orders rate
    /// group. Every other name is sent as given. `uid` (the client id) is added last when the payload has none.
    ///
    /// `options` says whether the call is a read ([`RequestOptions::read`]) or a write ([`RequestOptions::write`]):
    /// a name the SDK does not know is protected only by that choice, so build a write's options with `write()` or it
    /// may be retried and executed more than once.
    ///
    /// The call is always authenticated (use [`AsyncTradeSmart::generate_session`] to log in), and a `Not_Ok`
    /// "no data" reply is an `Error::Api`, never an empty list. A state-changing call expecting a list that gets an
    /// `Ok` object is `Error::OrderStatusUnknown`; the GTT, OCO and iceberg writes succeed only on their own `stat`
    /// words (contract §4.2.1).
    ///
    /// # Errors
    ///
    /// `Error::Configuration` for a name that is not ASCII letters (nothing sent), and every error of a call
    /// (contract §4.1).
    pub async fn request(
        &self,
        endpoint: &str,
        payload: Payload,
        options: RequestOptions,
    ) -> Result<RawValue, Error> {
        let name = canonical_request_name(endpoint)?;
        let mut payload = payload;
        if payload.get("uid").is_none() {
            payload.push("uid", self.client_id());
        }
        let alert = crate::core::success_words::success_rule(name.endpoint)
            .ack_field
            .is_some();
        let spec = CallSpec::new(name.endpoint, payload, |reply: Reply<'_>| {
            reply
                .value
                .ok_or_else(|| Error::tradesmart("request() never takes the empty signal"))
        })
        .state_changing(options.state_changing)
        .expect(if options.expect_list {
            Expect::List
        } else {
            Expect::Object
        })
        .ack_id(request_ack(alert));
        self.call(spec).await
    }

    /// Exchanges the single-use authorisation code of the login redirect for an access token (contract §6.1), stores
    /// it on the client and returns it. Sent once, without an `Authorization` header, never retried.
    ///
    /// # Errors
    ///
    /// `Error::Configuration` without the app and secret keys or with an empty code (nothing sent). A refusal is
    /// `Error::Authentication` (`GenAcsTok failed: <emsg>`), as is an unknown outcome or an unreadable answer (the code
    /// may be used up: restart the login); a failure that provably sent nothing keeps its type.
    pub async fn generate_session(&self, code: &str) -> Result<AccessToken, Error> {
        let (Some(app_key), Some(secret_key)) = (&self.inner.app_key, &self.inner.secret_key)
        else {
            return Err(Error::configuration(
                "app_key and secret_key are required to generate an access token",
            ));
        };
        let checksum = compute_checksum(app_key.expose(), secret_key.expose(), code)?;
        let payload = Payload::new().with("code", code).with("checksum", checksum);
        let spec = CallSpec::new(GEN_ACS_TOK, payload, |reply: Reply<'_>| {
            let token = match &reply.value {
                Some(RawValue::Object(o)) => AccessToken::from_response(o, utc_now()),
                _ => Err("access_token"),
            };
            // An unreadable success is a parse error naming the field, never a token-bearing message (contract §6.3).
            token.map_err(|field| {
                Error::response_parse(ResponseParseError::new(
                    &format!("{GEN_ACS_TOK}: could not parse the access token (field {field})"),
                    GEN_ACS_TOK,
                    Some(reply.status),
                    &String::from_utf8_lossy(reply.body),
                ))
            })
        })
        .state_changing(true)
        .unauthenticated();
        let token = self
            .call(spec)
            .await
            .map_err(|err| session_error(err, &self.inner.auth_note))?;
        self.set_token(token.clone());
        Ok(token)
    }
}

/// The error of a failed `generate_session` (contract §6.3): any API error is `GenAcsTok failed: <emsg>` followed by
/// `note`, the client's environment note (contract §4.2); an unknown outcome or an unreadable answer gets no note.
pub(crate) fn session_error(err: Error, note: &str) -> Error {
    let single_use = |message: &str, http_status: Option<u16>| {
        Error::authentication(ApiError::new(
            message,
            GEN_ACS_TOK,
            http_status,
            None,
            None,
            None,
        ))
    };
    if let Some(api) = err.as_api() {
        let message = match api.emsg.as_deref().map(py_strip) {
            Some(emsg) if !emsg.is_empty() => format!("{GEN_ACS_TOK} failed: {emsg}"),
            _ => format!("{GEN_ACS_TOK} failed (no error message from the server)"),
        } + note;
        return Error::authentication(ApiError::new(
            &message,
            &api.endpoint,
            api.http_status,
            api.emsg.as_deref(),
            api.request_time,
            api.raw.as_ref(),
        ));
    }
    match &err {
        Error::OrderStatusUnknown(unknown) => single_use(
            &format!(
                "{GEN_ACS_TOK} outcome unknown: the authorisation code is single-use; restart the login"
            ),
            unknown.http_status,
        ),
        Error::ResponseParse(_) => single_use(
            &format!(
                "{GEN_ACS_TOK} response could not be parsed; the authorisation code is single-use; restart the login"
            ),
            None,
        ),
        _ => err,
    }
}
