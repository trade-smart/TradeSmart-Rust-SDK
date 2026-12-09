//! Response classification (contract §4.2, §4.2.1, §4.2.2 and §4.3), the sans-IO step between the transport and the
//! models. The body is parsed whatever the HTTP status; `stat` and `emsg` decide. On a state-changing call a body that
//! neither confirms nor definitely rejects the request is an [`Error::OrderStatusUnknown`], never a success or a
//! rejection. No error chains the parser's error, and every body or reply kept on an error is redacted.

use std::borrow::Cow;

use chrono::{DateTime, Utc};

use crate::core::fields::{field_ist_datetime, py_strip};
use crate::core::json::parse_json;
use crate::core::redact::{EMSG_LIMIT, redact_and_clean};
use crate::core::rejection::{RejectionKind, is_price_band_endpoint, rejection_kind};
use crate::core::success_words::{
    STAT_ICEBERG_FALSE, STAT_INVALID_OI, STAT_NOT_OK, SuccessRule, check_hint, success_rule,
};
use crate::error::{ApiError, Error, OrderStatusUnknownError, RateLimitError, ResponseParseError};
use crate::raw::{RawObject, RawValue};

/// The top-level JSON shape a call expects on success.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Expect {
    /// A success object (most endpoints).
    Object,
    /// A success list (the books, `request()` with a list expected).
    List,
}

/// The outcome of [`classify`].
#[derive(Debug)]
pub(crate) enum Classified {
    /// A success: the parsed reply as the server sent it (an object, or an array where one is accepted), not redacted.
    Ok(RawValue),
    /// The empty signal: a `Not_Ok` "no data" reply on an endpoint that allows empty (an empty list to the caller).
    Empty,
    /// A failure: the error to return.
    Failed(Error),
}

/// The words of row 11 that make a `Not_Ok` an authentication error, compared as [`auth_fold`] folds them.
const AUTH_WORDS: [&str; 5] = [
    "session expired",
    "invalid access token",
    "invalid session",
    "invalid user id",
    "invalid acct id",
];

/// Classifies one response of `endpoint` (its canonical name) at HTTP `status` (contract §4.2's rows, the success
/// words of §4.2.1 and the price-band refusals of §4.2.2).
///
/// `state_changing` marks a call that is never retried, so an ambiguous answer is an
/// [`Error::OrderStatusUnknown`]; `expect` is the shape asked for; `allow_empty` makes a `Not_Ok` "no data" reply
/// the empty signal and a bare `[]` a success where an object is expected (§4.3; it never applies to the GTT, OCO and
/// iceberg writes, and `request()` never sets it). A 3xx status is classified like a 2xx. On a 429 the
/// [`Error::RateLimit`] has no `retry_after`: the caller sets it from the response headers.
pub(crate) fn classify(
    endpoint: &str,
    status: u16,
    body: &[u8],
    state_changing: bool,
    expect: Expect,
    allow_empty: bool,
) -> Classified {
    let c = Classification {
        endpoint,
        status,
        body,
        state_changing,
    };
    // Rows 1-3: a body that is not JSON, not UTF-8 or nested too deeply to parse.
    let Ok(tree) = parse_json(body) else {
        return c.unexpected("response is not valid JSON", None);
    };
    let rule = success_rule(endpoint);
    match tree {
        RawValue::Array(items) => c.list(items, rule, expect, allow_empty),
        RawValue::Object(data) => c.object(data, rule, expect, allow_empty),
        // Rows 17-18: a JSON scalar.
        _ => c.unexpected("unexpected response shape", None),
    }
}

/// One response being classified.
struct Classification<'a> {
    endpoint: &'a str,
    status: u16,
    body: &'a [u8],
    state_changing: bool,
}

/// The API error classes a response maps to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApiClass {
    Plain,
    Authentication,
    RateLimit,
    NotFound,
    Server,
    Rejected,
    /// [`ApiClass::Rejected`] for a price-band refusal of an order call.
    PriceBand,
}

impl Classification<'_> {
    /// Rows 4-7: a JSON array. An endpoint with its own success words acknowledges with an object, whatever
    /// `expect` says.
    fn list(
        &self,
        items: Vec<RawValue>,
        rule: SuccessRule,
        expect: Expect,
        allow_empty: bool,
    ) -> Classified {
        if rule.own_words()
            || (self.state_changing && (self.status >= 400 || expect == Expect::Object))
        {
            return self.unknown("expected a JSON object but received a list");
        }
        if self.status >= 400 {
            let class = status_class(self.status).unwrap_or(if self.status == 404 {
                ApiClass::NotFound
            } else {
                ApiClass::Plain
            });
            return self.failed(class, &self.http_message(), None, None, None);
        }
        if expect == Expect::List || (allow_empty && items.is_empty()) {
            return Classified::Ok(RawValue::Array(items));
        }
        self.parse_failure("expected a JSON object but received a list")
    }

    /// Rows 8-18: a JSON object, with the success words of §4.2.1.
    fn object(
        &self,
        data: RawObject,
        rule: SuccessRule,
        expect: Expect,
        allow_empty: bool,
    ) -> Classified {
        let stat = data.get("stat");
        if rule.is_invalid_oi(stat) {
            // A definite failure decided by the stat alone (al_id, emsg and the HTTP status do not matter), before
            // the success check; emsg is the stat as received, the message exactly "Invalid Oi".
            let emsg = match stat {
                Some(RawValue::String(text)) => Some(text.as_str()),
                _ => None,
            };
            return self.failed(
                ApiClass::Rejected,
                STAT_INVALID_OI,
                emsg,
                request_time_of(&data),
                Some(&data),
            );
        }
        let mut what = Cow::Borrowed("unexpected response shape");
        let mut success = rule.is_success(stat);
        if let (true, Some(field)) = (success, rule.ack_field) {
            if let Some(problem) = ack_problem(&data, field) {
                success = false;
                what = Cow::Owned(format!("success word {problem}"));
            }
        }
        if success {
            // Rows 8-9.
            if expect == Expect::Object {
                return Classified::Ok(RawValue::Object(data));
            }
            const WRONG: &str = "expected a JSON list but received an object";
            return if self.state_changing {
                self.unknown(WRONG)
            } else {
                self.parse_failure(WRONG)
            };
        }
        match stat {
            Some(RawValue::String(s)) if s == STAT_NOT_OK => {
                self.not_ok(&data, &["emsg"], allow_empty && !rule.own_words())
            }
            Some(RawValue::String(s)) if rule.iceberg && s == STAT_ICEBERG_FALSE => {
                self.not_ok(&data, &["rejreason", "emsg"], false)
            }
            // Rows 17-18: an object without a valid stat (or a success word without its acknowledgement).
            _ => self.unexpected(&what, Some(&data)),
        }
    }

    /// Rows 10-16: a definite failure; its text is the first non-blank string among `keys`.
    fn not_ok(&self, data: &RawObject, keys: &[&str], allow_empty: bool) -> Classified {
        let emsg = reason_of(data, keys);
        if allow_empty && emsg.is_some_and(|e| e.to_ascii_lowercase().contains("no data")) {
            return Classified::Empty;
        }
        let class = if matches!(self.status, 401 | 403) || emsg.is_some_and(is_authentication_text)
        {
            ApiClass::Authentication
        } else if self.status == 429 {
            ApiClass::RateLimit
        } else if self.status >= 500 {
            // A JSON Not_Ok is a definite answer: a write was not accepted.
            if self.state_changing {
                ApiClass::Rejected
            } else {
                ApiClass::Server
            }
        } else if self.status == 404 {
            ApiClass::NotFound
        } else if self.state_changing {
            ApiClass::Rejected
        } else {
            ApiClass::Plain
        };
        let class = if class == ApiClass::Rejected
            && is_price_band_endpoint(self.endpoint)
            && rejection_kind(emsg) == Some(RejectionKind::PriceBand)
        {
            ApiClass::PriceBand
        } else {
            class
        };
        let message = match emsg {
            Some(text) if !py_strip(text).is_empty() => format!(
                "{} failed: {}",
                self.endpoint,
                redact_and_clean(text, Some(EMSG_LIMIT))
            ),
            _ => format!(
                "{} failed (no error message from the server)",
                self.endpoint
            ),
        };
        self.failed(class, &message, emsg, request_time_of(data), Some(data))
    }

    /// Rows 1-3 and 17-18: unknown on a write; on a read the status class, else a parse error. `reply` is the object
    /// kept as `raw` on a status-class error.
    fn unexpected(&self, what: &str, reply: Option<&RawObject>) -> Classified {
        if self.state_changing {
            return self.unknown(what);
        }
        match status_class(self.status) {
            Some(class) => self.failed(class, &self.http_message(), None, None, reply),
            None => self.parse_failure(what),
        }
    }

    /// An [`Error::OrderStatusUnknown`]: the request may have been executed.
    fn unknown(&self, what: &str) -> Classified {
        let message = format!(
            "{what} (HTTP {}); the request may have been executed, check {} before retrying",
            self.status,
            check_hint(self.endpoint)
        );
        Classified::Failed(Error::order_status_unknown(OrderStatusUnknownError::new(
            self.endpoint,
            &message,
            Some(self.status),
            Some(&self.text()),
        )))
    }

    /// An [`Error::ResponseParse`] on a read.
    fn parse_failure(&self, what: &str) -> Classified {
        Classified::Failed(Error::response_parse(ResponseParseError::new(
            &format!("{}: {what}", self.endpoint),
            self.endpoint,
            Some(self.status),
            &self.text(),
        )))
    }

    /// An API error of `class`.
    fn failed(
        &self,
        class: ApiClass,
        message: &str,
        emsg: Option<&str>,
        request_time: Option<DateTime<Utc>>,
        raw: Option<&RawObject>,
    ) -> Classified {
        let api = ApiError::new(
            message,
            self.endpoint,
            Some(self.status),
            emsg,
            request_time,
            raw,
        );
        Classified::Failed(match class {
            ApiClass::Plain => Error::api(api),
            ApiClass::Authentication => Error::authentication(api),
            ApiClass::RateLimit => Error::rate_limit(RateLimitError::new(api, None)),
            ApiClass::NotFound => Error::not_found(api),
            ApiClass::Server => Error::server(api),
            ApiClass::Rejected => Error::order_rejected(api),
            ApiClass::PriceBand => Error::price_band(api),
        })
    }

    /// `<Endpoint> failed: HTTP <status>`: the message of a status-class error on a body without `stat`.
    fn http_message(&self) -> String {
        format!("{} failed: HTTP {}", self.endpoint, self.status)
    }

    /// The body as text for an error (invalid UTF-8 replaced); the error constructors redact and cut it.
    fn text(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(self.body)
    }
}

/// The status class of §4.2: 429, 401/403 and 5xx; `None` for any other status (404 and 3xx included).
fn status_class(status: u16) -> Option<ApiClass> {
    match status {
        429 => Some(ApiClass::RateLimit),
        401 | 403 => Some(ApiClass::Authentication),
        500.. => Some(ApiClass::Server),
        _ => None,
    }
}

/// Why a success word is not a success, or `None` when it is: the acknowledgement `field` must be a non-blank string
/// and `emsg` missing, `null` or a blank string.
fn ack_problem(data: &RawObject, field: &str) -> Option<String> {
    match data.get(field) {
        Some(RawValue::String(id)) if !py_strip(id).is_empty() => {}
        _ => return Some(format!("without a non-blank {field}")),
    }
    match data.get("emsg") {
        None | Some(RawValue::Null) => None,
        Some(RawValue::String(text)) if py_strip(text).is_empty() => None,
        Some(_) => Some("with an error message".to_owned()),
    }
}

/// The first non-blank string among `keys`, else the first string; `None` when none is a string (a missing, `null`
/// or non-string `emsg`).
fn reason_of<'a>(data: &'a RawObject, keys: &[&str]) -> Option<&'a str> {
    let mut texts = keys.iter().filter_map(|key| match data.get(key) {
        Some(RawValue::String(text)) => Some(text.as_str()),
        _ => None,
    });
    let first = texts.next()?;
    if !py_strip(first).is_empty() {
        return Some(first);
    }
    Some(
        texts
            .find(|text| !py_strip(text).is_empty())
            .unwrap_or(first),
    )
}

/// The reply's `request_time` (IST text), or `None` when it is missing or not a known form.
fn request_time_of(data: &RawObject) -> Option<DateTime<Utc>> {
    let value = data.get("request_time")?;
    field_ist_datetime(value, &mut |_| {})
        .ok()
        .flatten()
        .map(|t| t.with_timezone(&Utc))
}

/// Whether `emsg` holds an authentication word of row 11, ignoring case as Python's `re.IGNORECASE` does for these
/// ASCII words.
fn is_authentication_text(emsg: &str) -> bool {
    let folded = auth_fold(emsg);
    AUTH_WORDS.iter().any(|word| folded.contains(word))
}

/// The case equivalence of Python's `re.IGNORECASE` on a `str` pattern, for the ASCII words of row 11: ASCII letters
/// lower-cased, and the non-ASCII characters that match an ASCII letter there (the dotted capital I and the dotless i
/// match `i`, the long s matches `s`, the Kelvin sign matches `k`). Any other character is kept and so never matches.
fn auth_fold(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            'A'..='Z' => c.to_ascii_lowercase(),
            '\u{130}' | '\u{131}' => 'i',
            '\u{17f}' => 's',
            '\u{212a}' => 'k',
            _ => c,
        })
        .collect()
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use chrono::{TimeZone, Utc};

    use super::*;

    fn failed(c: Classified) -> Error {
        match c {
            Classified::Failed(e) => e,
            other => panic!("got {other:?}, want an error"),
        }
    }

    fn read(endpoint: &str, status: u16, body: &str) -> Classified {
        classify(
            endpoint,
            status,
            body.as_bytes(),
            false,
            Expect::Object,
            false,
        )
    }

    fn write(endpoint: &str, status: u16, body: &str) -> Classified {
        classify(
            endpoint,
            status,
            body.as_bytes(),
            true,
            Expect::Object,
            false,
        )
    }

    #[test]
    fn a_success_object_is_returned_unredacted_in_wire_order() {
        let body = r#"{"stat":"Ok","susertoken":"synthetic-token-1","b":1.10}"#;
        let Classified::Ok(RawValue::Object(o)) = write("GenAcsTok", 200, body) else {
            panic!("want an Ok object");
        };
        assert_eq!(o.keys().collect::<Vec<_>>(), ["stat", "susertoken", "b"]);
        assert_eq!(
            o.get("susertoken"),
            Some(&RawValue::String("synthetic-token-1".to_owned()))
        );
        assert_eq!(o.to_json_string(), body);
    }

    #[test]
    fn another_spelling_of_a_gtt_write_never_succeeds_on_ok() {
        // The GTT write's own word applies whatever the letter case of its name, so `Ok` is never its success,
        // whether or not the caller marked the call state-changing.
        let body = r#"{"stat":"Ok","al_id":"1"}"#;
        for endpoint in ["placegttorder", "PLACEGTTORDER", "PlaceGttOrder"] {
            for got in [write(endpoint, 200, body), read(endpoint, 200, body)] {
                assert!(matches!(got, Classified::Failed(_)), "{endpoint}: {got:?}");
            }
        }
        assert!(matches!(
            write("placegttorder", 200, body),
            Classified::Failed(Error::OrderStatusUnknown(_))
        ));
    }

    #[test]
    fn request_time_is_read_as_ist() {
        let e = failed(read(
            "Limits",
            200,
            r#"{"stat":"Not_Ok","emsg":"x","request_time":"10:00:00 01-01-2026"}"#,
        ));
        let want = Utc.with_ymd_and_hms(2026, 1, 1, 4, 30, 0).unwrap();
        assert_eq!(e.as_api().unwrap().request_time, Some(want));
        let e = failed(read(
            "Limits",
            200,
            r#"{"stat":"Not_Ok","emsg":"x","request_time":"not a time"}"#,
        ));
        assert_eq!(e.as_api().unwrap().request_time, None);
        let e = failed(read(
            "Limits",
            200,
            r#"{"stat":"Not_Ok","emsg":"x","request_time":5}"#,
        ));
        assert_eq!(e.as_api().unwrap().request_time, None);
    }

    #[test]
    fn the_raw_reply_of_an_api_error_is_redacted() {
        let e = failed(write(
            "PlaceOrder",
            200,
            r#"{"stat":"Not_Ok","emsg":"RMS","susertoken":"synthetic-secret"}"#,
        ));
        let raw = e.as_api().unwrap().raw.as_ref().unwrap();
        assert_eq!(
            raw.get("susertoken"),
            Some(&RawValue::String("***".to_owned()))
        );
        assert!(!format!("{e:?}").contains("synthetic-secret"));
    }

    #[test]
    fn an_unknown_outcome_keeps_the_body_redacted_and_cut() {
        let body = format!("Bearer synthetic-bearer-token {}", "x".repeat(3000));
        let e = failed(write("PlaceOrder", 502, &body));
        let Error::OrderStatusUnknown(u) = &e else {
            panic!("want unknown, got {e:?}");
        };
        let kept = u.body.as_deref().unwrap();
        assert!(!kept.contains("synthetic-bearer-token"));
        assert_eq!(kept.chars().count(), 2000);
        assert_eq!(
            u.message,
            "response is not valid JSON (HTTP 502); the request may have been executed, check orders() before retrying"
        );
        let e = failed(write("CancelOCOOrder", 200, "<html>"));
        let Error::OrderStatusUnknown(u) = &e else {
            panic!("want unknown, got {e:?}");
        };
        assert!(u.message.ends_with("check pending_gtts() before retrying"));
    }

    #[test]
    fn a_body_too_deep_to_parse_is_not_json() {
        let deep = format!("{}{}", "[".repeat(600), "]".repeat(600));
        assert!(failed(write("PlaceOrder", 200, &deep)).is_order_status_unknown());
        assert!(failed(read("Limits", 200, &deep)).is_response_parse());
        assert!(failed(read("Limits", 500, &deep)).is_server());
    }

    #[test]
    fn a_body_that_is_not_utf8_is_not_json() {
        let c = classify("PlaceOrder", 200, b"\xff\xfe{", true, Expect::Object, false);
        assert!(failed(c).is_order_status_unknown());
        let c = classify("Limits", 200, b"\xff\xfe{", false, Expect::Object, false);
        assert!(failed(c).is_response_parse());
    }

    #[test]
    fn a_long_emsg_is_cut_in_the_message_only() {
        let emsg = "x".repeat(2500);
        let body = format!(r#"{{"stat":"Not_Ok","emsg":"{emsg}"}}"#);
        let e = failed(read("Limits", 200, &body));
        let api = e.as_api().unwrap();
        assert_eq!(
            api.message,
            format!("Limits failed: {}\u{2026}", "x".repeat(2000))
        );
        assert_eq!(api.emsg.as_deref(), Some(emsg.as_str()));
    }

    #[test]
    fn authentication_words_match_as_python_ignorecase_does() {
        for emsg in [
            "\u{131}nvalid session",
            "se\u{17f}\u{17f}ion expired",
            "\u{130}NVALID USER ID",
            "Error: Invalid Acct Id",
        ] {
            let body = format!(r#"{{"stat":"Not_Ok","emsg":"{emsg}"}}"#);
            let e = failed(read("Limits", 200, &body));
            assert!(e.is_authentication(), "{emsg}: {e:?}");
        }
        // Other characters match only themselves.
        let e = failed(read(
            "Limits",
            200,
            r#"{"stat":"Not_Ok","emsg":"invalid seßion"}"#,
        ));
        assert_eq!(e.contract_name(), "APIError");
    }

    #[test]
    fn a_write_with_its_own_words_never_gives_the_empty_signal() {
        let body = r#"{"stat":"Not_Ok","emsg":"no data"}"#;
        let c = classify(
            "PlaceGTTOrder",
            200,
            body.as_bytes(),
            true,
            Expect::Object,
            true,
        );
        assert_eq!(failed(c).contract_name(), "OrderRejectedError");
        let c = classify("Positions", 200, body.as_bytes(), false, Expect::List, true);
        assert!(matches!(c, Classified::Empty), "{c:?}");
    }

    #[test]
    fn invalid_oi_keeps_the_reply_and_its_request_time() {
        let e = failed(write(
            "CancelGTTOrder",
            200,
            r#"{"stat":"INVALID OI","al_id":"1","request_time":"10:00:00 01-01-2026"}"#,
        ));
        assert!(matches!(e, Error::OrderRejected(_)), "{e:?}");
        let api = e.as_api().unwrap();
        assert_eq!(api.message, "Invalid Oi");
        assert_eq!(api.emsg.as_deref(), Some("INVALID OI"));
        assert!(api.request_time.is_some());
        assert!(api.raw.is_some());
    }

    #[test]
    fn a_price_band_refusal_is_also_an_order_rejection() {
        let e = failed(write(
            "ModifyOrder",
            200,
            r#"{"stat":"Not_Ok","emsg":"17070: The Price is out of the current LPP range."}"#,
        ));
        assert!(e.is_price_band() && e.is_order_rejected() && e.is_api());
    }

    #[test]
    fn a_server_429_has_no_retry_after_until_the_caller_sets_it() {
        let e = failed(read(
            "Limits",
            429,
            r#"{"stat":"Not_Ok","emsg":"slow down"}"#,
        ));
        let Error::RateLimit(r) = e else {
            panic!("want a rate limit");
        };
        assert_eq!(r.retry_after, None);
        assert_eq!(r.api.http_status, Some(429));
    }
}
