//! The error replies of the protocol and the masking of every text the driver writes to stderr or puts in a reply.

use std::io::{self, Write};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use tradesmart::{Error, SlicedOrderResult};

use crate::values::{Encode, Json, MASK, parse_json, scrub};

/// The contract name of an ambiguous outcome.
pub const UNKNOWN: &str = "OrderStatusUnknownError";
/// The contract name of a read whose outcome cannot be reported.
pub const NETWORK: &str = "NetworkError";
/// The contract name of a refused argument or a helper's invalid input.
pub const VALUE: &str = "ValueError";

/// The contract error names a reply may carry (`live-driver.md`, "Reply").
pub const CONTRACT_NAMES: [&str; 13] = [
    "APIError",
    "AuthenticationError",
    "RateLimitError",
    "NotFoundError",
    "ServerError",
    "OrderRejectedError",
    "ResponseParseError",
    "OrderStatusUnknownError",
    "NetworkError",
    "RequestTimeoutError",
    "RequestValidationError",
    "ConfigurationError",
    "ValueError",
];

/// The errors that say nothing was sent; after a state-changing request was handed over they are not believed.
const PRE_SEND: [&str; 3] = ["ValueError", "RequestValidationError", "ConfigurationError"];

/// Why one request did not return a result.
#[derive(Debug)]
pub enum Fault {
    /// The SDK's own error.
    Sdk(Error),
    /// An argument the driver could not convert: the contract's `ValueError`; nothing was called.
    Argument(String),
    /// An outcome the SDK gave that the driver cannot put in a reply: never a success, never a guess.
    Unreplyable(String),
    /// The call ended in a panic (its text is for the masked log only).
    Panicked(String),
}

/// Builds the partial result of a sliced order with its wire bodies, or says why it cannot.
pub type PartialResult<'a> = &'a dyn Fn(&SlicedOrderResult) -> Result<Json, String>;

/// What an error reply needs to know about its call.
pub struct ErrorContext<'a> {
    /// The protocol method.
    pub method: &'a str,
    /// The call is state-changing.
    pub write: bool,
    /// A state-changing request was handed over during the call.
    pub write_sent: bool,
    /// The partial result of a sliced order with its wire bodies (`place_sliced_order` only).
    pub partial: Option<PartialResult<'a>>,
}

/// The name for an outcome the driver cannot report: unknown for a write, a network error for a read.
pub fn other_type(write: bool) -> &'static str {
    if write { UNKNOWN } else { NETWORK }
}

/// The contract name of an SDK error, as the protocol knows it: a price-band refusal is an `OrderRejectedError`;
/// `None` for a name the protocol does not list.
pub fn contract_type(error: &Error) -> Option<&'static str> {
    let name = match error.contract_name() {
        "PriceBandError" => "OrderRejectedError",
        name => name,
    };
    CONTRACT_NAMES.contains(&name).then_some(name)
}

/// The error object of a reply (`live-driver.md`, "Reply").
pub fn error_object(fault: &Fault, context: &ErrorContext<'_>, masker: &Masker) -> Json {
    let (mut kind, mut message, sdk) = match fault {
        Fault::Sdk(error) => match contract_type(error) {
            Some(name) => (name, error.to_string(), Some(error)),
            None => (
                other_type(context.write),
                format!("{}: {error}", error.contract_name()),
                None,
            ),
        },
        Fault::Argument(message) => (VALUE, message.clone(), None),
        Fault::Unreplyable(message) => (other_type(context.write), message.clone(), None),
        Fault::Panicked(_) => (
            other_type(context.write),
            "the SDK call ended in a panic; its outcome is unknown".to_owned(),
            None,
        ),
    };
    let mut sdk = sdk;
    if context.write && context.write_sent && PRE_SEND.contains(&kind) {
        message = format!(
            "{kind} after the request was handed over, so the outcome is unknown: {message}"
        );
        kind = UNKNOWN;
        sdk = None;
    }
    let mut message = masker.mask(&message);
    if message.is_empty() {
        message = kind.to_owned();
    }

    let mut raw = Json::Null;
    let mut emsg = Json::Null;
    let mut status = Json::Null;
    if let Some(error) = sdk {
        if let Some(api) = error.as_api() {
            if let Some(object) = &api.raw {
                raw = scrub(object.encode());
            }
            if let Some(text) = &api.emsg {
                emsg = Json::String(masker.mask(text));
            }
            status = api.http_status.into();
        } else if let Error::OrderStatusUnknown(unknown) = error {
            raw = body_value(unknown.body.as_deref(), masker);
            status = unknown.http_status.into();
        } else if let Error::ResponseParse(parse) = error {
            raw = body_value(Some(&parse.body), masker);
            status = parse.http_status.into();
        }
    }
    let stat = match raw.get("stat") {
        Some(Json::String(word)) => Json::String(word.clone()),
        _ => Json::Null,
    };
    let mut object = Json::object()
        .with("type", kind)
        .with("message", message)
        .with("stat", stat)
        .with("emsg", emsg)
        .with("http_status", status.clone())
        .with("raw", raw)
        .with("sliced_result", Json::Null)
        .with("fields", Json::Array(fields_of(sdk, kind)));
    if kind == "RateLimitError" {
        // `false` only when the SDK's own limiter refused before anything went out (no status).
        object.set("sent", status != Json::Null);
    }
    if context.method == "place_sliced_order" && kind == UNKNOWN {
        if let (Some(Error::OrderStatusUnknown(unknown)), Some(partial)) = (sdk, context.partial) {
            if let Some(result) = &unknown.sliced_result {
                match partial(result) {
                    Ok(value) => object.set("sliced_result", value),
                    Err(_) => object.set(
                        "message",
                        format!(
                            "the partial sliced result could not be backed by its wire bodies: {}",
                            masker.mask(&error_text(sdk))
                        ),
                    ),
                }
            }
        }
    }
    object
}

fn error_text(error: Option<&Error>) -> String {
    error.map(ToString::to_string).unwrap_or_default()
}

/// A kept body as the reply's `raw`: the JSON value it parses to (scrubbed), else the text itself (masked); `null`
/// when there is none.
fn body_value(body: Option<&str>, masker: &Masker) -> Json {
    match body {
        None | Some("") => Json::Null,
        Some(text) => match parse_json(text.as_bytes()) {
            Ok(value) => scrub(value),
            Err(_) => Json::String(masker.mask(text)),
        },
    }
}

/// The sorted wire keys a `RequestValidationError` names (the top-level key of each location).
fn fields_of(error: Option<&Error>, kind: &str) -> Vec<Json> {
    let Some(Error::RequestValidation(validation)) = error else {
        return Vec::new();
    };
    if kind != "RequestValidationError" {
        return Vec::new();
    }
    let mut keys: Vec<&str> = validation
        .errors
        .iter()
        .filter_map(|field| field.loc.first().map(String::as_str))
        .collect();
    keys.sort_unstable();
    keys.dedup();
    keys.into_iter().map(Json::from).collect()
}

/// The reply when even an error reply cannot be built: never a success.
pub fn fallback_reply(id: i64, write: bool) -> String {
    format!(
        "{{\"id\":{id},\"error\":{{\"type\":\"{}\",\"message\":\"the driver could not write its reply\",\"stat\":null,\
         \"emsg\":null,\"http_status\":null,\"raw\":null,\"sliced_result\":null,\"fields\":[]}}}}",
        other_type(write)
    )
}

// ---- masking ----

/// The key names whose values are masked in text (`key=value`, `"key": "value"`, `key: value`).
const SECRET_NAMES: [&str; 12] = [
    "susertoken",
    "access_token",
    "accesstoken",
    "refresh_token",
    "secret_key",
    "app_key",
    "api_secret",
    "checksum",
    "jkey",
    "password",
    "authorization",
    "auth_code",
];

/// The shortest known secret masked: a shorter value could match ordinary text.
const MIN_SECRET: usize = 4;

/// Masks the secrets in a text: bearer tokens, secret `key=value` / JSON pairs, and every known secret value (letter
/// case ignored). Clones share the known values. Safe for concurrent use.
#[derive(Clone, Default)]
pub struct Masker {
    values: Arc<RwLock<Vec<String>>>,
}

impl Masker {
    /// A masker of `secrets` (each at least four characters after trimming; shorter ones are ignored).
    pub fn new<I: IntoIterator<Item = S>, S: AsRef<str>>(secrets: I) -> Self {
        let masker = Self::default();
        for secret in secrets {
            masker.add(secret.as_ref());
        }
        masker
    }

    /// Masks `secret` from now on.
    pub fn add(&self, secret: &str) {
        let value = secret.trim();
        if value.chars().count() < MIN_SECRET {
            return;
        }
        let mut values = self.values.write().unwrap_or_else(PoisonError::into_inner);
        if !values.iter().any(|v| v == value) {
            values.push(value.to_owned());
            // Longest first, so a longer secret is never left half masked by a shorter one inside it.
            values.sort_by_key(|v| std::cmp::Reverse(v.len()));
        }
    }

    /// `text` masked.
    pub fn mask(&self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let mut out = mask_bearer(text);
        out = mask_pairs(&out);
        let values = self.values.read().unwrap_or_else(PoisonError::into_inner);
        for value in values.iter() {
            out = replace_ignoring_case(&out, value);
        }
        out
    }
}

/// `text` with every occurrence of `needle` (ASCII letter case ignored) replaced by the mask.
fn replace_ignoring_case(text: &str, needle: &str) -> String {
    let lower_text = text.to_ascii_lowercase();
    let lower_needle = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    while let Some(at) = lower_text
        .get(from..)
        .and_then(|rest| rest.find(&lower_needle))
    {
        let start = from + at;
        out.push_str(text.get(from..start).unwrap_or_default());
        out.push_str(MASK);
        from = start + lower_needle.len();
    }
    out.push_str(text.get(from..).unwrap_or_default());
    out
}

/// Whether `b` ends a secret value in text.
fn ends_value(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\\' | '&' | ',' | ';' | '}' | ']' | '\'')
}

/// `Bearer <token>` (any case) with the token masked.
fn mask_bearer(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    while let Some(at) = lower.get(from..).and_then(|rest| rest.find("bearer")) {
        let start = from + at;
        let after_word = start + "bearer".len();
        let rest = text.get(after_word..).unwrap_or_default();
        let spaces = rest.len() - rest.trim_start().len();
        let value_start = after_word + spaces;
        let value_len: usize = text
            .get(value_start..)
            .unwrap_or_default()
            .chars()
            .take_while(|c| !ends_value(*c))
            .map(char::len_utf8)
            .sum();
        out.push_str(text.get(from..after_word).unwrap_or_default());
        if spaces > 0 && value_len > 0 {
            out.push(' ');
            out.push_str(MASK);
            from = value_start + value_len;
        } else {
            from = after_word;
        }
    }
    out.push_str(text.get(from..).unwrap_or_default());
    out
}

/// Every secret-named key's value masked: `key=value`, `key: value`, `"key": "value"` (quotes escaped or not).
fn mask_pairs(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    loop {
        let next = SECRET_NAMES
            .iter()
            .filter_map(|name| {
                lower
                    .get(from..)
                    .and_then(|rest| rest.find(name))
                    .map(|at| (from + at, name.len()))
            })
            .min();
        let Some((start, len)) = next else {
            break;
        };
        let after_name = start + len;
        // The separator: optional closing quote (escaped or not), spaces, `=` or `:`, spaces, optional opening quote.
        let rest = text.get(after_name..).unwrap_or_default();
        let mut skip = 0;
        let mut chars = rest.char_indices().peekable();
        let mut saw_separator = false;
        while let Some(&(i, c)) = chars.peek() {
            if c == '"' || c == '\\' || c == ' ' || c == '\'' {
                skip = i + c.len_utf8();
                chars.next();
            } else if (c == '=' || c == ':') && !saw_separator {
                saw_separator = true;
                skip = i + c.len_utf8();
                chars.next();
            } else {
                break;
            }
        }
        out.push_str(text.get(from..after_name).unwrap_or_default());
        if !saw_separator {
            from = after_name;
            continue;
        }
        let value_start = after_name + skip;
        let value_len: usize = text
            .get(value_start..)
            .unwrap_or_default()
            .chars()
            .take_while(|c| !ends_value(*c))
            .map(char::len_utf8)
            .sum();
        out.push_str(text.get(after_name..value_start).unwrap_or_default());
        if value_len > 0 {
            out.push_str(MASK);
        }
        from = value_start + value_len;
    }
    out.push_str(text.get(from..).unwrap_or_default());
    out
}

/// The names of the variables whose values are masked in every log line: those whose names say token, secret, key,
/// password, checksum, auth, code, account or client id.
pub fn is_secret_variable(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    [
        "TOKEN",
        "SECRET",
        "KEY",
        "PASSWORD",
        "CHECKSUM",
        "AUTH",
        "CODE",
        "ACCOUNT",
        "CLIENT_ID",
    ]
    .iter()
    .any(|word| upper.contains(word))
}

/// A writer that masks what it is given before it reaches the writer it wraps (the driver's stderr). Each write is
/// buffered until a newline (or a flush, or the drop) so that a secret split across two writes is still masked. As a
/// `tracing` writer each event gets its own handle (`make_writer`), so lines never interleave. Clones share the
/// writer and the known secrets.
pub struct MaskingWriter<W: Write> {
    inner: Arc<Mutex<W>>,
    masker: Masker,
    pending: Vec<u8>,
}

impl<W: Write> Clone for MaskingWriter<W> {
    /// Shares the writer and the known secrets; nothing pending is copied.
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            masker: self.masker.clone(),
            pending: Vec::new(),
        }
    }
}

impl<W: Write> MaskingWriter<W> {
    /// A masking writer on `inner` that also masks `secrets`.
    pub fn new<I: IntoIterator<Item = S>, S: AsRef<str>>(inner: W, secrets: I) -> Self {
        Self {
            inner: Arc::new(Mutex::new(inner)),
            masker: Masker::new(secrets),
            pending: Vec::new(),
        }
    }

    /// The masker (add a secret learnt later: the token once the client exists).
    pub fn masker(&self) -> &Masker {
        &self.masker
    }

    fn emit(&mut self, upto: usize) -> io::Result<()> {
        let chunk: Vec<u8> = self.pending.drain(..upto).collect();
        let text = String::from_utf8_lossy(&chunk);
        let masked = self.masker.mask(&text);
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.write_all(masked.as_bytes())?;
        inner.flush()
    }
}

impl<W: Write> Write for MaskingWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.pending.extend_from_slice(data);
        if let Some(last) = self.pending.iter().rposition(|&b| b == b'\n') {
            self.emit(last + 1)?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let all = self.pending.len();
        if all > 0 {
            self.emit(all)?;
        }
        Ok(())
    }
}

impl<W: Write> Drop for MaskingWriter<W> {
    fn drop(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let text = String::from_utf8_lossy(&self.pending).into_owned();
        let masked = self.masker.mask(&text);
        if let Ok(mut inner) = self.inner.lock() {
            let _ = inner.write_all(masked.as_bytes());
        }
    }
}

impl<'a, W: Write + 'a> tracing_subscriber::fmt::MakeWriter<'a> for MaskingWriter<W> {
    type Writer = MaskingWriter<W>;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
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

    #[test]
    fn known_secrets_are_masked_in_any_case() {
        let masker = Masker::new(["Secret-Value-9", "ab"]);
        assert_eq!(masker.mask("x SECRET-value-9 y ab"), "x *** y ab");
    }

    #[test]
    fn bearer_tokens_and_secret_pairs_are_masked() {
        let masker = Masker::default();
        let header = masker.mask("Authorization: Bearer abc.def-1 next");
        assert!(
            !header.contains("abc.def-1") && header.ends_with("*** next"),
            "{header}"
        );
        assert_eq!(masker.mask("bearer xyz"), "bearer ***");
        assert_eq!(masker.mask("app_key=K1&x=2"), "app_key=***&x=2");
        assert_eq!(
            masker.mask(r#"{"susertoken":"T1","a":1}"#),
            r#"{"susertoken":"***","a":1}"#
        );
        assert_eq!(
            masker.mask(r#"{\"jKey\": \"T2\"}"#),
            r#"{\"jKey\": \"***\"}"#
        );
        assert_eq!(masker.mask("checksum: abc"), "checksum: ***");
        assert_eq!(masker.mask("the checksum is fine"), "the checksum is fine");
        assert_eq!(masker.mask("plain text"), "plain text");
    }

    #[test]
    fn a_secret_split_across_writes_is_masked() {
        let sink = Arc::new(Mutex::new(Vec::new()));
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut writer = MaskingWriter::new(Sink(Arc::clone(&sink)), ["token-1234"]);
        writer.write_all(b"a token-").unwrap();
        writer.write_all(b"1234 b\n").unwrap();
        writer.masker().add("later-secret");
        writer.write_all(b"later-secret\n").unwrap();
        assert_eq!(
            String::from_utf8(sink.lock().unwrap().clone()).unwrap(),
            "a *** b\n***\n"
        );
    }

    #[test]
    fn secret_variables_are_named_by_their_names() {
        for name in [
            "TRADESMART_ACCESS_TOKEN",
            "TRADESMART_SECRET_KEY",
            "TRADESMART_APP_KEY",
            "TRADESMART_CLIENT_ID",
            "TRADESMART_LIVE_ORDER_ACCOUNT",
        ] {
            assert!(is_secret_variable(name), "{name}");
        }
        assert!(!is_secret_variable("TRADESMART_ENV"));
        assert!(!is_secret_variable("PATH"));
    }

    #[test]
    fn the_fallback_reply_is_never_a_success() {
        let line = fallback_reply(7, true);
        let value = parse_json(line.as_bytes()).unwrap();
        assert_eq!(value.get("id").and_then(Json::as_i64), Some(7));
        assert_eq!(
            value
                .get("error")
                .and_then(|e| e.get("type"))
                .and_then(Json::as_str),
            Some(UNKNOWN)
        );
        let read = parse_json(fallback_reply(8, false).as_bytes()).unwrap();
        assert_eq!(
            read.get("error")
                .and_then(|e| e.get("type"))
                .and_then(Json::as_str),
            Some(NETWORK)
        );
    }

    #[test]
    fn a_pre_send_error_after_a_write_was_handed_over_is_unknown() {
        let masker = Masker::default();
        let context = ErrorContext {
            method: "place_order",
            write: true,
            write_sent: true,
            partial: None,
        };
        let object = error_object(&Fault::Argument("x".to_owned()), &context, &masker);
        assert_eq!(object.get("type").and_then(Json::as_str), Some(UNKNOWN));
        let context = ErrorContext {
            write_sent: false,
            ..context
        };
        let object = error_object(&Fault::Argument("x".to_owned()), &context, &masker);
        assert_eq!(object.get("type").and_then(Json::as_str), Some(VALUE));
        assert_eq!(object.get("raw"), Some(&Json::Null));
        assert_eq!(object.get("fields"), Some(&Json::Array(Vec::new())));
    }

    #[test]
    fn an_unknown_fault_is_unknown_on_a_write_and_network_on_a_read() {
        let masker = Masker::default();
        for (write, expected) in [(true, UNKNOWN), (false, NETWORK)] {
            let context = ErrorContext {
                method: "x",
                write,
                write_sent: false,
                partial: None,
            };
            for fault in [
                Fault::Unreplyable("u".to_owned()),
                Fault::Panicked("p".to_owned()),
            ] {
                let object = error_object(&fault, &context, &masker);
                assert_eq!(object.get("type").and_then(Json::as_str), Some(expected));
            }
        }
    }
}
