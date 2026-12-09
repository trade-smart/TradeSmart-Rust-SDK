//! The value encoding of the protocol (the conformance vectors' encoding): the JSON the driver reads and writes, the
//! strict conversion of a request's arguments to the SDK's own types before any call, and the results it writes.
//! Account-id keys are removed from every value written, at any depth, and secret keys' values masked.

use std::fmt::Write as _;

use chrono::{DateTime, FixedOffset, NaiveDate, SecondsFormat, TimeZone};
use rust_decimal::Decimal;
use tradesmart::{
    Exchange, GttAlertType, GttValidity, OcoLeg, OrderType, Payload, Price, Product, RawObject,
    RawValue, TimeInput, TransactionType, Validity, Value,
};

/// The deepest nesting read or written.
pub const MAX_DEPTH: usize = 200;

/// The keys that hold an account id: removed at any depth (letter case ignored).
pub const ACCOUNT_KEYS: [&str; 5] = ["client_id", "user_id", "account_id", "uid", "actid"];

/// The keys that hold a secret: their values become `***` at any depth (letter case ignored).
pub const SECRET_KEYS: [&str; 12] = [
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
    "code",
];

/// What a masked secret becomes.
pub const MASK: &str = "***";

/// A JSON value. Numbers keep their exact text; an object keeps its keys in order (a key set again keeps its place).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Json {
    /// `null`.
    Null,
    /// `true` or `false`.
    Bool(bool),
    /// A number, as its exact text.
    Number(String),
    /// A string.
    String(String),
    /// An array.
    Array(Vec<Json>),
    /// An object, keys in order.
    Object(Vec<(String, Json)>),
}

impl Json {
    /// The value of `key` when this is an object that has it.
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Self::Object(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// The text of a string.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s),
            _ => None,
        }
    }

    /// A number that is a whole `i64` (written without a fraction or exponent).
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Number(text) if is_integer_text(text) => text.parse().ok(),
            _ => None,
        }
    }

    /// An empty object.
    pub fn object() -> Self {
        Self::Object(Vec::new())
    }

    /// Sets `key` (an object only; anything else is left as it is) and returns the object.
    #[must_use]
    pub fn with(mut self, key: &str, value: impl Into<Json>) -> Self {
        self.set(key, value);
        self
    }

    /// Sets `key` on an object: replaced in place when present, else appended.
    pub fn set(&mut self, key: &str, value: impl Into<Json>) {
        if let Self::Object(fields) = self {
            let value = value.into();
            match fields.iter_mut().find(|(k, _)| k == key) {
                Some(slot) => slot.1 = value,
                None => fields.push((key.to_owned(), value)),
            }
        }
    }
}

impl From<&str> for Json {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl From<String> for Json {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<bool> for Json {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i64> for Json {
    fn from(value: i64) -> Self {
        Self::Number(value.to_string())
    }
}

impl From<u16> for Json {
    fn from(value: u16) -> Self {
        Self::Number(value.to_string())
    }
}

impl From<Vec<Json>> for Json {
    fn from(value: Vec<Json>) -> Self {
        Self::Array(value)
    }
}

impl<T: Into<Json>> From<Option<T>> for Json {
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Null, Into::into)
    }
}

// ---- reading JSON ----

/// Why a text is not one JSON value (no value from the text is named).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonError(pub &'static str);

/// Reads exactly one JSON value (white space around it allowed): strict RFC 8259, numbers kept as text, nesting
/// at most [`MAX_DEPTH`], a duplicate key keeps the last value in the first one's place.
///
/// # Errors
///
/// [`JsonError`] for anything else, including a second value and invalid UTF-8.
pub fn parse_json(data: &[u8]) -> Result<Json, JsonError> {
    let text = std::str::from_utf8(data).map_err(|_| JsonError("text that is not UTF-8"))?;
    let mut p = Parser {
        bytes: text.as_bytes(),
        at: 0,
    };
    p.space();
    let value = p.value(0)?;
    p.space();
    if p.at != p.bytes.len() {
        return Err(JsonError("more than one JSON value"));
    }
    Ok(value)
}

struct Parser<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, word: &str) -> Result<(), JsonError> {
        let end = self.at + word.len();
        if self.bytes.get(self.at..end) == Some(word.as_bytes()) {
            self.at = end;
            Ok(())
        } else {
            Err(JsonError("not a JSON value"))
        }
    }

    fn value(&mut self, depth: usize) -> Result<Json, JsonError> {
        match self.peek() {
            Some(b'{') => self.object(depth),
            Some(b'[') => self.array(depth),
            Some(b'"') => self.string().map(Json::String),
            Some(b't') => self.eat("true").map(|()| Json::Bool(true)),
            Some(b'f') => self.eat("false").map(|()| Json::Bool(false)),
            Some(b'n') => self.eat("null").map(|()| Json::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => Err(JsonError("not a JSON value")),
        }
    }

    fn object(&mut self, depth: usize) -> Result<Json, JsonError> {
        if depth >= MAX_DEPTH {
            return Err(JsonError("JSON nested too deeply"));
        }
        self.at += 1;
        let mut object = Json::object();
        self.space();
        if self.peek() == Some(b'}') {
            self.at += 1;
            return Ok(object);
        }
        loop {
            self.space();
            if self.peek() != Some(b'"') {
                return Err(JsonError("an object key that is not a string"));
            }
            let key = self.string()?;
            self.space();
            self.eat(":")?;
            self.space();
            let value = self.value(depth + 1)?;
            object.set(&key, value);
            self.space();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b'}') => {
                    self.at += 1;
                    return Ok(object);
                }
                _ => return Err(JsonError("an object that does not end")),
            }
        }
    }

    fn array(&mut self, depth: usize) -> Result<Json, JsonError> {
        if depth >= MAX_DEPTH {
            return Err(JsonError("JSON nested too deeply"));
        }
        self.at += 1;
        let mut items = Vec::new();
        self.space();
        if self.peek() == Some(b']') {
            self.at += 1;
            return Ok(Json::Array(items));
        }
        loop {
            self.space();
            items.push(self.value(depth + 1)?);
            self.space();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b']') => {
                    self.at += 1;
                    return Ok(Json::Array(items));
                }
                _ => return Err(JsonError("an array that does not end")),
            }
        }
    }

    fn number(&mut self) -> Result<Json, JsonError> {
        let start = self.at;
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        match self.peek() {
            Some(b'0') => self.at += 1,
            Some(b'1'..=b'9') => self.digits(),
            _ => return Err(JsonError("a malformed number")),
        }
        if self.peek() == Some(b'.') {
            self.at += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(JsonError("a malformed number"));
            }
            self.digits();
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.at += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(JsonError("a malformed number"));
            }
            self.digits();
        }
        let text = self
            .bytes
            .get(start..self.at)
            .and_then(|b| std::str::from_utf8(b).ok())
            .ok_or(JsonError("a malformed number"))?;
        Ok(Json::Number(text.to_owned()))
    }

    fn digits(&mut self) {
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.at += 1;
        }
    }

    fn hex4(&mut self) -> Result<u32, JsonError> {
        let digits = self
            .bytes
            .get(self.at..self.at + 4)
            .and_then(|b| std::str::from_utf8(b).ok())
            .ok_or(JsonError("a malformed escape"))?;
        if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(JsonError("a malformed escape"));
        }
        self.at += 4;
        u32::from_str_radix(digits, 16).map_err(|_| JsonError("a malformed escape"))
    }

    fn string(&mut self) -> Result<String, JsonError> {
        self.at += 1;
        let mut out = String::new();
        loop {
            let start = self.at;
            while let Some(b) = self.peek() {
                if b == b'"' || b == b'\\' || b < 0x20 {
                    break;
                }
                self.at += 1;
            }
            let plain = self
                .bytes
                .get(start..self.at)
                .and_then(|b| std::str::from_utf8(b).ok())
                .ok_or(JsonError("a malformed string"))?;
            out.push_str(plain);
            match self.peek() {
                Some(b'"') => {
                    self.at += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.at += 1;
                    let escape = self.peek().ok_or(JsonError("a malformed escape"))?;
                    self.at += 1;
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let first = self.hex4()?;
                            let code = if (0xd800..0xdc00).contains(&first) {
                                // A high surrogate needs its low half; a lone one becomes U+FFFD.
                                if self.bytes.get(self.at..self.at + 2) == Some(b"\\u".as_slice()) {
                                    let save = self.at;
                                    self.at += 2;
                                    let second = self.hex4()?;
                                    if (0xdc00..0xe000).contains(&second) {
                                        0x10000 + ((first - 0xd800) << 10) + (second - 0xdc00)
                                    } else {
                                        self.at = save;
                                        0xfffd
                                    }
                                } else {
                                    0xfffd
                                }
                            } else {
                                first
                            };
                            out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                        }
                        _ => return Err(JsonError("a malformed escape")),
                    }
                }
                _ => return Err(JsonError("a string that does not end")),
            }
        }
    }
}

// ---- writing JSON ----

/// `value` as compact JSON, ASCII only (every other character a `\u` escape), so a line means the same in any
/// encoding.
///
/// # Errors
///
/// [`JsonError`] for a value nested deeper than [`MAX_DEPTH`] or a number whose text is not a JSON number.
pub fn write_json(value: &Json) -> Result<String, JsonError> {
    let mut out = String::new();
    write_value(&mut out, value, 0)?;
    Ok(out)
}

fn write_value(out: &mut String, value: &Json, depth: usize) -> Result<(), JsonError> {
    if depth > MAX_DEPTH {
        return Err(JsonError("a value nested too deeply to write"));
    }
    match value {
        Json::Null => out.push_str("null"),
        Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Json::Number(text) => {
            if !is_number_text(text) {
                return Err(JsonError("a number whose text is not a JSON number"));
            }
            out.push_str(text);
        }
        Json::String(s) => write_string(out, s),
        Json::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(out, item, depth + 1)?;
            }
            out.push(']');
        }
        Json::Object(fields) => {
            out.push('{');
            for (i, (key, item)) in fields.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_string(out, key);
                out.push(':');
                write_value(out, item, depth + 1)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

fn write_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ' '..='~' => out.push(c),
            _ => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
}

/// Whether `text` is a JSON number.
fn is_number_text(text: &str) -> bool {
    matches!(parse_json(text.as_bytes()), Ok(Json::Number(n)) if n == text)
}

/// Whether `text` is a whole number: an optional `-`, then `0` or digits without a leading zero.
fn is_integer_text(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && (digits == "0" || !digits.starts_with('0'))
}

// ---- scrubbing ----

/// `value` with the account-id keys removed and the secret keys' values masked, at any depth.
pub fn scrub(value: Json) -> Json {
    match value {
        Json::Object(fields) => Json::Object(
            fields
                .into_iter()
                .filter(|(key, _)| !ACCOUNT_KEYS.contains(&key.to_ascii_lowercase().as_str()))
                .map(|(key, item)| {
                    if SECRET_KEYS.contains(&key.to_ascii_lowercase().as_str()) {
                        (key, Json::String(MASK.to_owned()))
                    } else {
                        (key, scrub(item))
                    }
                })
                .collect(),
        ),
        Json::Array(items) => Json::Array(items.into_iter().map(scrub).collect()),
        other => other,
    }
}

/// A response body as the protocol's `raw`: parsed (numbers exact), scrubbed.
///
/// # Errors
///
/// A message when the body is not JSON (the reply cannot carry it).
pub fn wire_body(body: &[u8]) -> Result<Json, String> {
    parse_json(body)
        .map(scrub)
        .map_err(|_| "the response body is not JSON".to_owned())
}

// ---- results ----

/// A value in the protocol's encoding: a model is an object of its contract field names plus `raw`, decimals are
/// strings with their own scale, instants ISO 8601 at the IST offset, enums their wire value.
pub trait Encode {
    /// The encoded value (not yet scrubbed).
    fn encode(&self) -> Json;
}

impl<T: Encode> Encode for Option<T> {
    fn encode(&self) -> Json {
        self.as_ref().map_or(Json::Null, Encode::encode)
    }
}

impl<T: Encode> Encode for Vec<T> {
    fn encode(&self) -> Json {
        Json::Array(self.iter().map(Encode::encode).collect())
    }
}

impl Encode for String {
    fn encode(&self) -> Json {
        Json::String(self.clone())
    }
}

impl Encode for tradesmart::Text {
    fn encode(&self) -> Json {
        Json::String(self.as_str().to_owned())
    }
}

impl Encode for bool {
    fn encode(&self) -> Json {
        Json::Bool(*self)
    }
}

impl Encode for i64 {
    fn encode(&self) -> Json {
        Json::Number(self.to_string())
    }
}

impl Encode for Decimal {
    fn encode(&self) -> Json {
        // Display keeps the scale: 101.10 stays "101.10".
        Json::String(self.to_string())
    }
}

impl<Tz: TimeZone> Encode for DateTime<Tz> {
    /// ISO 8601 at India Standard Time, the offset of every instant written.
    fn encode(&self) -> Json {
        Json::String(
            self.with_timezone(&tradesmart::IST)
                .to_rfc3339_opts(SecondsFormat::AutoSi, false),
        )
    }
}

impl Encode for RawObject {
    fn encode(&self) -> Json {
        Json::Object(
            self.keys()
                .filter_map(|key| self.get(key).map(|v| (key.to_owned(), v.encode())))
                .collect(),
        )
    }
}

impl Encode for RawValue {
    fn encode(&self) -> Json {
        match self {
            Self::Null => Json::Null,
            Self::Bool(b) => Json::Bool(*b),
            Self::Number(n) => Json::Number(n.as_str().to_owned()),
            Self::String(s) => Json::String(s.clone()),
            Self::Array(items) => Json::Array(items.iter().map(Encode::encode).collect()),
            Self::Object(o) => o.encode(),
            // A later kind of raw value the driver does not know: not encoded.
            _ => Json::Null,
        }
    }
}

macro_rules! encode_by_wire_value {
    ($($name:ident),*) => {
        $(impl Encode for $name {
            fn encode(&self) -> Json {
                Json::String(self.as_str().to_owned())
            }
        })*
    };
}

encode_by_wire_value!(
    Exchange,
    TransactionType,
    OrderType,
    Validity,
    Product,
    GttAlertType,
    GttValidity
);

impl Encode for tradesmart::OrderStatus {
    fn encode(&self) -> Json {
        Json::String(self.as_str().to_owned())
    }
}

impl Encode for tradesmart::InstrumentRow {
    fn encode(&self) -> Json {
        Json::Object(
            self.iter()
                .map(|(key, value)| (key.to_owned(), Json::String(value.to_owned())))
                .collect(),
        )
    }
}

// ---- arguments ----

/// The arguments of one request, converted strictly before the SDK call: a value of the wrong JSON type, a price that
/// is a JSON fraction (never a binary float) and an argument the method does not take are refused. The first problem
/// is kept; [`Args::finish`] reports it, or the arguments that were never taken. A `null` argument is an absent one.
#[derive(Debug)]
pub struct Args {
    values: Vec<(String, Json)>,
    used: Vec<String>,
    problem: Option<String>,
}

impl Args {
    /// The arguments of `args` (an object; anything else is no arguments).
    pub fn new(args: Option<Json>) -> Self {
        let values = match args {
            Some(Json::Object(fields)) => fields,
            _ => Vec::new(),
        };
        Self {
            values,
            used: Vec::new(),
            problem: None,
        }
    }

    fn fail(&mut self, message: String) {
        if self.problem.is_none() {
            self.problem = Some(message);
        }
    }

    fn take(&mut self, name: &str) -> Option<Json> {
        self.used.push(name.to_owned());
        match self.values.iter().find(|(k, _)| k == name) {
            Some((_, Json::Null)) | None => None,
            Some((_, value)) => Some(value.clone()),
        }
    }

    /// The first conversion problem, else one naming every argument not taken (sorted); `Ok` when there is none.
    ///
    /// # Errors
    ///
    /// The problem's message (the contract's `ValueError`; nothing is called).
    pub fn finish(&self) -> Result<(), String> {
        if let Some(problem) = &self.problem {
            return Err(problem.clone());
        }
        let mut unknown: Vec<&str> = self
            .values
            .iter()
            .filter(|(k, v)| *v != Json::Null && !self.used.contains(k))
            .map(|(k, _)| k.as_str())
            .collect();
        if unknown.is_empty() {
            return Ok(());
        }
        unknown.sort_unstable();
        Err(format!(
            "arguments this method does not take: {}",
            unknown.join(", ")
        ))
    }

    /// Text; absent is empty.
    pub fn text(&mut self, name: &str) -> String {
        self.optional_text(name).unwrap_or_default()
    }

    /// Text, or `None` when absent.
    pub fn optional_text(&mut self, name: &str) -> Option<String> {
        match self.take(name) {
            None => None,
            Some(Json::String(s)) => Some(s),
            Some(_) => {
                self.fail(format!("{name} must be a string"));
                None
            }
        }
    }

    /// Non-empty text.
    pub fn required(&mut self, name: &str) -> String {
        match self.take(name) {
            Some(Json::String(s)) if !s.is_empty() => s,
            _ => {
                self.fail(format!("{name} must be a non-empty string"));
                String::new()
            }
        }
    }

    /// A whole number; absent is 0.
    pub fn whole(&mut self, name: &str) -> i64 {
        self.optional_whole(name).unwrap_or(0)
    }

    /// A whole number, or `None` when absent.
    pub fn optional_whole(&mut self, name: &str) -> Option<i64> {
        let value = self.take(name)?;
        match value.as_i64() {
            Some(n) => Some(n),
            None => {
                self.fail(format!("{name} must be a whole number"));
                None
            }
        }
    }

    /// A count (a whole number from 0 to `u32::MAX`), or `None` when absent; `required` refuses an absent one.
    pub fn count(&mut self, name: &str, required: bool) -> Option<u32> {
        match self.optional_whole(name) {
            None => {
                if required {
                    self.fail(format!("{name} is required"));
                }
                None
            }
            Some(n) => match u32::try_from(n) {
                Ok(n) => Some(n),
                Err(_) => {
                    self.fail(format!("{name} must be a whole number from 0"));
                    None
                }
            },
        }
    }

    /// `true` or `false`; absent is `false`.
    pub fn flag(&mut self, name: &str) -> bool {
        self.optional_flag(name).unwrap_or(false)
    }

    /// `true` or `false`, or `None` when absent.
    pub fn optional_flag(&mut self, name: &str) -> Option<bool> {
        match self.take(name) {
            None => None,
            Some(Json::Bool(b)) => Some(b),
            Some(_) => {
                self.fail(format!("{name} must be true or false"));
                None
            }
        }
    }

    /// A price: decimal text, or a whole JSON number (a fraction must be text); `None` when absent.
    pub fn price(&mut self, name: &str) -> Option<Price> {
        match self.take(name) {
            None => None,
            Some(Json::String(text)) => {
                let trimmed = text.trim();
                if trimmed.parse::<Decimal>().is_ok() {
                    // The text that was checked, so its scale reaches the wire unchanged.
                    Some(Price::text(trimmed))
                } else if let Ok(scientific) = Decimal::from_scientific(trimmed) {
                    Some(Price::from(scientific))
                } else {
                    self.fail(format!("{name} is not a decimal number"));
                    None
                }
            }
            Some(Json::Number(text)) if is_integer_text(&text) => Some(Price::text(text)),
            Some(_) => {
                self.fail(format!("{name} must be a decimal string"));
                None
            }
        }
    }

    /// A required price.
    pub fn required_price(&mut self, name: &str) -> Price {
        match self.price(name) {
            Some(price) => price,
            None => {
                self.fail(format!("{name} is required"));
                Price::text("0")
            }
        }
    }

    /// A date (`YYYY-MM-DD`), an ISO 8601 instant with its offset, or epoch seconds; `None` when absent (`required`
    /// refuses an absent one).
    pub fn time(&mut self, name: &str, required: bool) -> Option<TimeInput> {
        match self.take(name) {
            None => {
                if required {
                    self.fail(format!("{name} is required"));
                }
                None
            }
            Some(Json::String(text)) => {
                if let Some(date) = date_of(&text) {
                    return Some(TimeInput::from(date));
                }
                if let Some(instant) = instant_of(&text) {
                    return Some(TimeInput::from(instant));
                }
                self.fail(format!(
                    "{name} is not a date or an ISO 8601 instant with an offset"
                ));
                None
            }
            Some(value) => match value.as_i64() {
                Some(seconds) => Some(TimeInput::epoch(seconds)),
                None => {
                    self.fail(format!(
                        "{name} must be a date, an instant or epoch seconds"
                    ));
                    None
                }
            },
        }
    }

    /// An OCO leg: `{"trigger_value", "price", "order_type", "trigger_price"}`, prices as strings.
    pub fn leg(&mut self, name: &str) -> OcoLeg {
        let mut leg = OcoLeg::new();
        let Some(value) = self.take(name) else {
            return leg;
        };
        if !matches!(value, Json::Object(_)) {
            self.fail(format!("{name} must be an object (an OCO leg)"));
            return leg;
        }
        let mut fields = Self::new(Some(value));
        if let Some(price) = fields.price("trigger_value") {
            leg = leg.trigger_value(price);
        }
        if let Some(price) = fields.price("price") {
            leg = leg.price(price);
        }
        if let Some(kind) = fields.optional_text("order_type") {
            leg = leg.order_type(parse_open::<OrderType>(&kind));
        }
        if let Some(price) = fields.price("trigger_price") {
            leg = leg.trigger_price(price);
        }
        if let Err(problem) = fields.finish() {
            self.fail(format!("{name}: {problem}"));
        }
        leg
    }

    /// An exchange (an open enum: any text).
    pub fn exchange(&mut self, name: &str) -> Exchange {
        parse_open(&self.text(name))
    }

    /// A required exchange.
    pub fn required_exchange(&mut self, name: &str) -> Exchange {
        parse_open(&self.required(name))
    }

    /// A product.
    pub fn product(&mut self, name: &str) -> Product {
        parse_open(&self.text(name))
    }

    /// An order type.
    pub fn order_type(&mut self, name: &str) -> OrderType {
        parse_open(&self.text(name))
    }

    /// A transaction type.
    pub fn side(&mut self, name: &str) -> TransactionType {
        parse_open(&self.text(name))
    }

    /// A GTT alert type.
    pub fn alert_type(&mut self, name: &str) -> GttAlertType {
        parse_open(&self.text(name))
    }

    /// A validity, or `None` when absent.
    pub fn validity(&mut self, name: &str) -> Option<Validity> {
        self.optional_text(name).map(|t| parse_open(&t))
    }

    /// A GTT validity, or `None` when absent.
    pub fn gtt_validity(&mut self, name: &str) -> Option<GttValidity> {
        self.optional_text(name).map(|t| parse_open(&t))
    }

    /// A product, or `None` when absent.
    pub fn optional_product(&mut self, name: &str) -> Option<Product> {
        self.optional_text(name).map(|t| parse_open(&t))
    }

    /// The candle interval in minutes: digits as text, or a whole JSON number; `None` when absent.
    pub fn interval(&mut self, name: &str) -> Option<u32> {
        match self.take(name) {
            None => None,
            Some(Json::String(text)) => match text.trim().parse::<u32>() {
                Ok(n) => Some(n),
                Err(_) => {
                    self.fail(format!("{name} must be a whole number of minutes"));
                    None
                }
            },
            Some(value) => match value.as_i64().and_then(|n| u32::try_from(n).ok()) {
                Some(n) => Some(n),
                None => {
                    self.fail(format!("{name} must be a whole number of minutes"));
                    None
                }
            },
        }
    }

    /// The request payload: an object, JSON numbers as exact SDK values, nested objects and lists kept (keys in
    /// order).
    pub fn payload(&mut self, name: &str) -> Payload {
        match self.take(name) {
            Some(Json::Object(fields)) => payload_of(fields),
            None => Payload::new(),
            Some(_) => {
                self.fail(format!("{name} must be an object"));
                Payload::new()
            }
        }
    }

    /// The `expect` argument: `"object"` (the default) or `"list"`.
    pub fn expect_list(&mut self) -> bool {
        match self.take("expect") {
            None => false,
            Some(Json::String(s)) if s == "object" => false,
            Some(Json::String(s)) if s == "list" => true,
            Some(_) => {
                self.fail("expect must be \"object\" or \"list\"".to_owned());
                false
            }
        }
    }
}

/// An open enum from its wire text (never refused: an unknown word is kept as it is, and the SDK's own validation
/// decides).
fn parse_open<T: std::str::FromStr<Err = std::convert::Infallible>>(text: &str) -> T {
    match text.parse() {
        Ok(value) => value,
        Err(never) => match never {},
    }
}

fn date_of(text: &str) -> Option<NaiveDate> {
    let bytes = text.as_bytes();
    if bytes.len() != 10 || bytes.get(4) != Some(&b'-') || bytes.get(7) != Some(&b'-') {
        return None;
    }
    NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()
}

fn instant_of(text: &str) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .or_else(|| DateTime::parse_from_str(text, "%Y-%m-%dT%H:%M%:z").ok())
}

fn payload_of(fields: Vec<(String, Json)>) -> Payload {
    let mut payload = Payload::new();
    for (key, value) in fields {
        if let Some(value) = payload_value(value) {
            payload.push(key, value);
        }
    }
    payload
}

/// A payload value; `null` leaves the key out.
fn payload_value(value: Json) -> Option<Value> {
    Some(match value {
        Json::Null => return None,
        Json::Bool(b) => Value::from(b),
        Json::String(s) => Value::from(s),
        Json::Number(text) => match text.parse::<i64>() {
            Ok(n) if is_integer_text(&text) => Value::from(n),
            _ => match text.parse::<Decimal>() {
                Ok(d) => Value::from(d),
                Err(_) => Value::from(Price::text(text)),
            },
        },
        Json::Array(items) => Value::from(
            items
                .into_iter()
                .filter_map(payload_value)
                .collect::<Vec<_>>(),
        ),
        Json::Object(fields) => Value::from(payload_of(fields)),
    })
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
    fn json_round_trips_with_exact_numbers_and_key_order() {
        let text = r#"{"b":1.50,"a":[true,false,null,"x\"y\\z"],"c":{"n":-0.0e+5}}"#;
        let value = parse_json(text.as_bytes()).unwrap();
        assert_eq!(write_json(&value).unwrap(), text);
    }

    #[test]
    fn json_writes_ascii_only() {
        let value = Json::String("é😀\u{1}".to_owned());
        let expected = format!("\"{b}u00e9{b}ud83d{b}ude00{b}u0001\"", b = '\\');
        assert_eq!(write_json(&value).unwrap(), expected);
        let back = parse_json(write_json(&value).unwrap().as_bytes()).unwrap();
        assert_eq!(back, value);
    }

    #[test]
    fn json_refuses_what_is_not_one_value() {
        for bad in [
            "",
            "{",
            "{}{}",
            "[1,]",
            "{\"a\":1,}",
            "01",
            "1.",
            "-",
            "\"a",
            "{a:1}",
            "tru",
            "[1] x",
            "\"\u{1}\"",
            "1e",
            "nul",
        ] {
            assert!(parse_json(bad.as_bytes()).is_err(), "{bad:?}");
        }
        assert!(parse_json(b"\xff").is_err());
        let deep = "[".repeat(MAX_DEPTH + 1) + &"]".repeat(MAX_DEPTH + 1);
        assert!(parse_json(deep.as_bytes()).is_err());
        let ok = "[".repeat(MAX_DEPTH) + &"]".repeat(MAX_DEPTH);
        assert!(parse_json(ok.as_bytes()).is_ok());
    }

    #[test]
    fn a_duplicate_key_keeps_the_last_value() {
        let value = parse_json(br#"{"a":1,"b":2,"a":3}"#).unwrap();
        assert_eq!(write_json(&value).unwrap(), r#"{"a":3,"b":2}"#);
    }

    #[test]
    fn a_lone_surrogate_becomes_the_replacement_character() {
        let value = parse_json(br#""\ud800x""#).unwrap();
        assert_eq!(value, Json::String("\u{fffd}x".to_owned()));
    }

    #[test]
    fn scrub_removes_account_ids_and_masks_secrets_at_any_depth() {
        let value = parse_json(
            br#"{"stat":"Ok","UID":"A1","x":[{"actid":"A1","susertoken":"t","y":{"client_id":"A1","ok":1}}]}"#,
        )
        .unwrap();
        assert_eq!(
            write_json(&scrub(value)).unwrap(),
            r#"{"stat":"Ok","x":[{"susertoken":"***","y":{"ok":1}}]}"#
        );
    }

    /// A wire body becomes `raw` unchanged (keys in order, numbers exact, nested values kept) except the account-id keys,
    /// removed, and the secret keys' values, masked: the same keys the Go and .NET drivers scrub (their lists, and the
    /// .NET SDK's own sensitive keys, include `code`).
    #[test]
    fn raw_keeps_the_body_except_account_ids_and_secret_values() {
        let body = br#"{"stat":"Ok","norenordno":"240101000000001","uid":"A1","request_time":"10:00:00 01-12-2026","amt":1.50,"rows":[{"actid":"A1","x":null,"code":"c1"}],"emsg":"","Client_Id":"A1","code":"auth-code"}"#;
        let raw = wire_body(body).unwrap();
        assert_eq!(
            write_json(&raw).unwrap(),
            r#"{"stat":"Ok","norenordno":"240101000000001","request_time":"10:00:00 01-12-2026","amt":1.50,"rows":[{"x":null,"code":"***"}],"emsg":"","code":"***"}"#
        );
        let mut keys: Vec<&str> = SECRET_KEYS.to_vec();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "access_token",
                "accesstoken",
                "api_secret",
                "app_key",
                "authorization",
                "checksum",
                "code",
                "jkey",
                "password",
                "refresh_token",
                "secret_key",
                "susertoken"
            ]
        );
        assert!(wire_body(b"<html>").is_err());
    }

    #[test]
    fn arguments_are_converted_strictly() {
        let args = parse_json(
            br#"{"q":1,"f":1.5,"p":"101.10","w":100,"t":"x","b":true,"n":null,"d":"2026-12-01","i":"2026-12-01T09:15:00+05:30","e":1700000000}"#,
        )
        .unwrap();
        let mut a = Args::new(Some(args));
        assert_eq!(a.whole("q"), 1);
        assert!(a.price("p").is_some());
        assert!(a.price("w").is_some());
        assert_eq!(a.text("t"), "x");
        assert!(a.flag("b"));
        assert_eq!(a.optional_text("n"), None);
        assert!(a.time("d", true).is_some());
        assert!(a.time("i", true).is_some());
        assert!(a.time("e", true).is_some());
        // `f` was never taken: refused as unknown.
        assert_eq!(
            a.finish().unwrap_err(),
            "arguments this method does not take: f"
        );
    }

    #[test]
    fn a_price_as_a_binary_float_is_refused() {
        let mut a = Args::new(Some(parse_json(br#"{"price":100.5}"#).unwrap()));
        assert!(a.price("price").is_none());
        assert_eq!(a.finish().unwrap_err(), "price must be a decimal string");
        let mut a = Args::new(Some(parse_json(br#"{"price":"abc"}"#).unwrap()));
        a.price("price");
        assert_eq!(a.finish().unwrap_err(), "price is not a decimal number");
    }

    #[test]
    fn the_first_problem_is_reported() {
        let mut a = Args::new(Some(parse_json(br#"{"a":"1","b":"x"}"#).unwrap()));
        a.whole("a");
        a.flag("b");
        assert_eq!(a.finish().unwrap_err(), "a must be a whole number");
    }

    #[test]
    fn a_leg_takes_its_four_fields_only() {
        let mut a = Args::new(Some(
            parse_json(br#"{"stop_loss":{"trigger_value":"95","price":"94.5","order_type":"LMT","extra":1}}"#)
                .unwrap(),
        ));
        a.leg("stop_loss");
        assert_eq!(
            a.finish().unwrap_err(),
            "stop_loss: arguments this method does not take: extra"
        );
    }

    #[test]
    fn decimals_keep_their_scale_and_instants_their_ist_offset() {
        assert_eq!(
            "101.10".parse::<Decimal>().unwrap().encode(),
            Json::String("101.10".to_owned())
        );
        let utc = DateTime::parse_from_rfc3339("2026-12-01T03:45:00Z").unwrap();
        assert_eq!(
            utc.encode(),
            Json::String("2026-12-01T09:15:00+05:30".to_owned())
        );
    }

    #[test]
    fn a_payload_keeps_key_order_and_exact_numbers() {
        let mut a = Args::new(Some(
            parse_json(br#"{"payload":{"z":1,"a":"1.50","m":2.25,"n":null}}"#).unwrap(),
        ));
        let payload = a.payload("payload");
        let keys: Vec<&str> = payload.iter().map(|(k, _)| k).collect();
        assert_eq!(keys, ["z", "a", "m"]);
    }
}
