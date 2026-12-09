//! The model engine of contract §7.1–7.2, used by the generated parsers (`models_gen.rs`, `message_gen.rs`): field
//! types, required fields, leniency, protected keys, nested records and lists, the redacted lazy `raw()` and
//! `extra()`, the typed reading of flat frames straight from their tokens, the wire-enum lookup and the
//! safe `Debug` of models.

use std::borrow::Cow;
use std::convert::Infallible;
use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use chrono::{DateTime, FixedOffset, Utc};
use rust_decimal::Decimal;

use crate::core::fields::{self, FieldParse, FieldValue, UnknownShapes, py_strip};
use crate::core::json::{JsonError, Token, Tokens, parse_json};
use crate::core::redact::{MASK, is_sensitive_key, redact_clean, redact_clean_object};
use crate::error::{Error, ResponseParseError};
use crate::log::{SafeText, ts_warn};
use crate::raw::{RawObject, RawValue};
use crate::secret::Secret;
use crate::text::Text;

/// The `models.json` flags of one field (a bit set).
pub(crate) type Flags = u8;
/// A missing key fails the record.
pub(crate) const REQUIRED: Flags = 1;
/// In a top-level record a value that fails its type becomes `None` and is reported.
pub(crate) const LENIENT: Flags = 2;
/// A value that fails its type fails the record, lenient or not.
pub(crate) const PROTECTED: Flags = 4;
/// The field has no `None` (a text field with a default): a null or failing value fails the record.
pub(crate) const NOT_NULL: Flags = 8;

/// One lenient record whose failing fields were set to `None`: the endpoint (or model) and the sorted wire keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LenientReport {
    pub(crate) subject: String,
    pub(crate) keys: Vec<String>,
}

/// The state of the parses of one client, stream or call: the endpoint named in failures and reports, the registry
/// of unknown IST timestamp shapes already reported (shared by every parse of one client or stream), and the reports
/// of these parses, which the caller logs ([`ParseContext::log_reports`]) or drains. Never a value, only names.
#[derive(Debug)]
pub(crate) struct ParseContext {
    endpoint: String,
    shapes: Arc<UnknownShapes>,
    /// Lenient records whose failing fields became `None`.
    pub(crate) lenient: Vec<LenientReport>,
    /// Unknown IST timestamp shapes reported for the first time (digits as `9`; never the value).
    pub(crate) new_shapes: Vec<String>,
    /// Set when the shape registry became full while these parses reported (logged once).
    shapes_full: bool,
}

impl Default for ParseContext {
    fn default() -> Self {
        Self::new()
    }
}

impl ParseContext {
    /// A context with its own shape registry and no endpoint (failures and reports name the model).
    pub(crate) fn new() -> Self {
        Self::for_endpoint("", Arc::new(UnknownShapes::default()))
    }

    /// A context whose failures and reports name `endpoint`, reporting shapes through the shared `shapes`.
    pub(crate) fn for_endpoint(endpoint: &str, shapes: Arc<UnknownShapes>) -> Self {
        Self {
            endpoint: endpoint.to_owned(),
            shapes,
            lenient: Vec::new(),
            new_shapes: Vec::new(),
            shapes_full: false,
        }
    }

    /// The name used in failures and reports: the endpoint, or else the model.
    fn subject(&self, model: &str) -> String {
        if self.endpoint.is_empty() {
            model.to_owned()
        } else {
            self.endpoint.clone()
        }
    }

    /// Records an unknown IST timestamp shape when the registry has not seen it.
    pub(crate) fn report_shape(&mut self, shape: &str) {
        if self.shapes.first_report(shape) {
            self.new_shapes.push(shape.to_owned());
            self.shapes_full |= self.shapes.is_full();
        }
    }

    /// Logs and clears the reports at WARNING on the `tradesmart` target, as the Python reference words them
    /// (field names and timestamp shapes only, never a value).
    pub(crate) fn log_reports(&mut self) {
        for shape in self.new_shapes.drain(..) {
            ts_warn!(
                T_ROOT,
                SafeText::owned(format!(
                    "Unrecognised timestamp format {shape:?}; value left as None"
                ))
            );
        }
        if std::mem::take(&mut self.shapes_full) {
            ts_warn!(
                T_ROOT,
                SafeText::owned(format!(
                    "{} unrecognised timestamp formats logged; further ones are not logged",
                    fields::MAX_UNKNOWN_SHAPES
                ))
            );
        }
        for report in self.lenient.drain(..) {
            ts_warn!(
                T_ROOT,
                SafeText::owned(format!(
                    "Could not parse field(s) {} of a {} record; set to None (original value kept in raw())",
                    report.keys.join(", "),
                    report.subject
                ))
            );
        }
    }
}

/// A record that failed (contract §7.2): the endpoint or model, the sorted failing wire keys or dotted paths (empty
/// when the value is not a JSON object), and whether a protected key failed. It never holds a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelError {
    subject: String,
    fields: Vec<String>,
    protected: bool,
}

impl ModelError {
    /// The failing wire keys or dotted paths (`prarr.0.exch`), sorted; empty when the value is not an object.
    #[cfg(test)]
    pub(crate) fn fields(&self) -> &[String] {
        &self.fields
    }

    /// Whether a protected key (`norenordno`, `status`; `al_id` on `Gtt` / `TriggeredGtt`) failed.
    #[cfg(test)]
    pub(crate) fn is_protected(&self) -> bool {
        self.protected
    }
}

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.fields.is_empty() {
            write!(
                f,
                "Could not parse {} response (expected a JSON object)",
                self.subject
            )
        } else {
            write!(
                f,
                "Could not parse {} response (fields: {})",
                self.subject,
                self.fields.join(", ")
            )
        }
    }
}

impl std::error::Error for ModelError {}

/// The failures of one record being read.
pub(crate) struct Failures {
    model: &'static str,
    nested: bool,
    failed: Vec<String>,
    nulled: Vec<String>,
    protected: bool,
}

impl Failures {
    /// No failure yet for `model` (a nested record is never lenient).
    pub(crate) fn new(model: &'static str, nested: bool) -> Self {
        Self {
            model,
            nested,
            failed: Vec::new(),
            nulled: Vec::new(),
            protected: false,
        }
    }

    /// An absent key: a failure only when the field is required.
    fn missing(&mut self, key: &str, flags: Flags) {
        if flags & REQUIRED != 0 {
            self.failed.push(key.to_owned());
        }
    }

    /// A value that fails its type: a protected key fails the record, a lenient field of a top-level record that
    /// can be `None` becomes `None`, any other field fails the record (`paths` name the failure).
    fn fail(&mut self, key: &str, flags: Flags, paths: Vec<String>) {
        if flags & PROTECTED != 0 {
            self.protected = true;
            self.failed.extend(paths);
        } else if flags & LENIENT != 0 && flags & NOT_NULL == 0 && !self.nested {
            self.nulled.push(key.to_owned());
        } else {
            self.failed.extend(paths);
        }
    }

    /// The record's failure, or else its lenient fields reported once through `pc`.
    pub(crate) fn finish(mut self, pc: &mut ParseContext) -> Result<(), ModelError> {
        if !self.failed.is_empty() {
            self.failed.sort();
            self.failed.dedup();
            return Err(ModelError {
                subject: pc.subject(self.model),
                fields: self.failed,
                protected: self.protected,
            });
        }
        if !self.nulled.is_empty() {
            self.nulled.sort();
            self.nulled.dedup();
            pc.lenient.push(LenientReport {
                subject: pc.subject(self.model),
                keys: self.nulled,
            });
        }
        Ok(())
    }
}

/// The dotted paths below `prefix` that a nested failure names (`inner`), or `prefix` itself.
fn sub_paths(prefix: String, inner: Vec<String>) -> Vec<String> {
    if inner.is_empty() {
        vec![prefix]
    } else {
        inner.into_iter().map(|p| format!("{prefix}.{p}")).collect()
    }
}

/// Reads the fields of one wire object from the JSON tree and collects the failures.
pub(crate) struct Record<'v, 'p> {
    obj: &'v RawObject,
    pc: &'p mut ParseContext,
    fails: Failures,
}

impl<'v, 'p> Record<'v, 'p> {
    /// Starts reading `value` as `model`; a value that is not a JSON object fails at once.
    pub(crate) fn begin(
        model: &'static str,
        value: &'v RawValue,
        pc: &'p mut ParseContext,
        nested: bool,
    ) -> Result<Self, ModelError> {
        match value {
            RawValue::Object(obj) => Ok(Self {
                obj,
                pc,
                fails: Failures::new(model, nested),
            }),
            _ => Err(ModelError {
                subject: pc.subject(model),
                fields: Vec::new(),
                protected: false,
            }),
        }
    }

    /// The value of `key`, if present.
    fn get(&self, key: &str) -> Option<&'v RawValue> {
        let obj: &'v RawObject = self.obj;
        obj.get(key)
    }

    /// The first of `wire` and its `aliases` that is present (`wire` when none is).
    pub(crate) fn key(&self, wire: &'static str, aliases: &[&'static str]) -> &'static str {
        std::iter::once(&wire)
            .chain(aliases)
            .find(|k| self.obj.get(k).is_some())
            .copied()
            .unwrap_or(wire)
    }

    /// One scalar field through its converter.
    fn scalar<T>(
        &mut self,
        key: &str,
        flags: Flags,
        conv: impl FnOnce(FieldValue<'v>, &mut ParseContext) -> Result<Option<T>, FieldParse>,
    ) -> Option<T> {
        let Some(v) = self.get(key) else {
            self.fails.missing(key, flags);
            return None;
        };
        match conv(FieldValue::from(v), self.pc) {
            Ok(value) => value,
            Err(_) => {
                self.fails.fail(key, flags, vec![key.to_owned()]);
                None
            }
        }
    }

    /// A `str` field.
    pub(crate) fn str(&mut self, key: &str, flags: Flags) -> Option<Text> {
        self.scalar(key, flags, |v, _| {
            Ok(fields::field_str_ref(v)?.map(Text::copy_of))
        })
    }

    /// A non-nullable `str` field: absent → `default`; null or a failing value fails the record.
    pub(crate) fn text(&mut self, key: &str, flags: Flags, default: &'static str) -> Text {
        let Some(v) = self.get(key) else {
            self.fails.missing(key, flags);
            return Text::from(default);
        };
        match fields::field_str_ref(v) {
            Ok(Some(s)) => Text::copy_of(s),
            _ => {
                self.fails.fail(key, flags | NOT_NULL, vec![key.to_owned()]);
                Text::from(default)
            }
        }
    }

    /// A `secret str` field.
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "a field kind of the models.json grammar that no current model uses"
        )
    )]
    pub(crate) fn secret(&mut self, key: &str, flags: Flags) -> Option<Secret> {
        self.scalar(
            key,
            flags,
            |v, _| Ok(fields::field_str(v)?.map(Secret::new)),
        )
    }

    /// A `Price` field.
    pub(crate) fn price(&mut self, key: &str, flags: Flags) -> Option<Decimal> {
        self.scalar(key, flags, |v, _| fields::field_price(v))
    }

    /// A `StreamPrice` field.
    pub(crate) fn stream_price(&mut self, key: &str, flags: Flags) -> Option<Decimal> {
        self.scalar(key, flags, |v, _| fields::field_stream_price(v))
    }

    /// A `Volume` field.
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "a field kind of the models.json grammar that no current model uses"
        )
    )]
    pub(crate) fn volume(&mut self, key: &str, flags: Flags) -> Option<Decimal> {
        self.scalar(key, flags, |v, _| fields::field_volume(v))
    }

    /// A `Quantity` field.
    pub(crate) fn quantity(&mut self, key: &str, flags: Flags) -> Option<i64> {
        self.scalar(key, flags, |v, _| fields::field_quantity(v))
    }

    /// An `EpochTime` field.
    pub(crate) fn epoch_time(&mut self, key: &str, flags: Flags) -> Option<DateTime<Utc>> {
        self.scalar(key, flags, |v, _| fields::field_epoch_time(v))
    }

    /// An `ISTDateTime` field (an unknown shape is `None` and reported through the context).
    pub(crate) fn ist_datetime(
        &mut self,
        key: &str,
        flags: Flags,
    ) -> Option<DateTime<FixedOffset>> {
        self.scalar(key, flags, |v, pc| {
            fields::field_ist_datetime(v, &mut |shape: &str| pc.report_shape(shape))
        })
    }

    /// An `enum X` field.
    pub(crate) fn enumeration<E: FromStr<Err = Infallible>>(
        &mut self,
        key: &str,
        flags: Flags,
    ) -> Option<E> {
        self.scalar(key, flags, |v, _| field_enum(v))
    }

    /// A list field: JSON null and an absent key give an empty list; one failing item fails the whole field.
    fn list<T>(
        &mut self,
        key: &str,
        flags: Flags,
        mut item: impl FnMut(&'v RawValue, &mut ParseContext) -> Result<T, Vec<String>>,
    ) -> Vec<T> {
        let items = match self.get(key) {
            None => {
                self.fails.missing(key, flags);
                return Vec::new();
            }
            Some(RawValue::Null) => return Vec::new(),
            Some(RawValue::Array(items)) => items,
            Some(_) => {
                self.fails.fail(key, flags, vec![key.to_owned()]);
                return Vec::new();
            }
        };
        let mut out = Vec::with_capacity(items.len());
        for (i, x) in items.iter().enumerate() {
            match item(x, self.pc) {
                Ok(t) => out.push(t),
                Err(inner) => {
                    self.fails
                        .fail(key, flags, sub_paths(format!("{key}.{i}"), inner));
                    return Vec::new();
                }
            }
        }
        out
    }

    /// A `list[str]` field: each item a string or a number's text.
    pub(crate) fn str_list(&mut self, key: &str, flags: Flags) -> Vec<Text> {
        self.list(key, flags, |item, _| match fields::field_str_ref(item) {
            Ok(Some(s)) => Ok(Text::copy_of(s)),
            _ => Err(Vec::new()),
        })
    }

    /// A `list[object]` field: each item a JSON object kept as parsed.
    pub(crate) fn object_list(&mut self, key: &str, flags: Flags) -> Vec<RawObject> {
        self.list(key, flags, |item, _| match item {
            RawValue::Object(o) => Ok(o.clone()),
            _ => Err(Vec::new()),
        })
    }

    /// A `list[Model]` field, each item read by the nested model's `parse`.
    pub(crate) fn model_list<M>(
        &mut self,
        key: &str,
        flags: Flags,
        parse: fn(&RawValue, &mut ParseContext) -> Result<M, ModelError>,
    ) -> Vec<M> {
        self.list(key, flags, |item, pc| parse(item, pc).map_err(|e| e.fields))
    }

    /// A nested model field (never lenient inside: a failing nested record fails as a whole).
    pub(crate) fn model<M>(
        &mut self,
        key: &str,
        flags: Flags,
        parse: fn(&RawValue, &mut ParseContext) -> Result<M, ModelError>,
    ) -> Option<M> {
        let v = match self.get(key) {
            None => {
                self.fails.missing(key, flags);
                return None;
            }
            Some(RawValue::Null) => return None,
            Some(v) => v,
        };
        match parse(v, self.pc) {
            Ok(m) => Some(m),
            Err(e) => {
                self.fails
                    .fail(key, flags, sub_paths(key.to_owned(), e.fields));
                None
            }
        }
    }

    /// The record's `raw()`: built lazily from `src` (the JSON text of exactly this object) when given, else from
    /// the tree now. A `src` that is not exactly this object (a whole list body for one row, say) is a bug in the
    /// caller: debug builds (the tests) stop on it.
    pub(crate) fn wire(&self, src: &Bytes) -> Wire {
        if src.is_empty() {
            Wire::built(self.obj)
        } else {
            debug_assert!(
                matches!(parse_json(src), Ok(RawValue::Object(ref o)) if o == self.obj),
                "src must be the JSON text of exactly the object parsed"
            );
            Wire::lazy(src.clone())
        }
    }

    /// The record's failure, or else its lenient fields reported once.
    pub(crate) fn finish(self) -> Result<(), ModelError> {
        self.fails.finish(self.pc)
    }
}

/// An `enum X` value: a string (or a number's text) looked up as [`FromStr`] does, an unknown text kept; blank and
/// null are `None`; a bool, an array or an object fails.
pub(crate) fn field_enum<'v, E: FromStr<Err = Infallible>>(
    v: impl Into<FieldValue<'v>>,
) -> Result<Option<E>, FieldParse> {
    Ok(fields::field_enum_text(v)?.and_then(|s| E::from_str(s).ok()))
}

/// The member index of `s` in a wire enum's lookup `table` (upper-case wire codes, then accepted words): `s` trimmed
/// as Python's `str.strip()` and compared ignoring letter case (Unicode upper case, as Python's `str.upper()`).
pub(crate) fn enum_lookup(s: &str, table: &[(&str, u8)]) -> Option<u8> {
    let key = py_strip(s);
    let found = if key.is_ascii() {
        table.iter().find(|(k, _)| k.eq_ignore_ascii_case(key))
    } else {
        let upper = key.to_uppercase();
        table.iter().find(|(k, _)| *k == upper)
    };
    found.map(|(_, i)| *i)
}

/// A model's `raw()` and `extra()`: the redacted wire object, built on first use from the record's source text (a
/// frame or body; shared, never copied) or built at parse time from the tree.
#[derive(Clone)]
pub(crate) struct Wire {
    src: Bytes,
    raw: OnceLock<RawObject>,
    extra: OnceLock<RawObject>,
}

impl Wire {
    /// A `raw()` built on first use from `src`, the JSON text of exactly this object.
    pub(crate) fn lazy(src: Bytes) -> Self {
        Self {
            src,
            raw: OnceLock::new(),
            extra: OnceLock::new(),
        }
    }

    /// A `raw()` built now from the tree object `obj`.
    pub(crate) fn built(obj: &RawObject) -> Self {
        Self {
            src: Bytes::new(),
            raw: OnceLock::from(masked(obj.clone())),
            extra: OnceLock::new(),
        }
    }

    /// The wire object, keys in wire order, with the value of every secret key (any depth) replaced by `***`.
    pub(crate) fn raw(&self) -> &RawObject {
        self.raw.get_or_init(|| match parse_json(&self.src) {
            Ok(RawValue::Object(o)) => masked(o),
            // The source was read as an object when the model was made, so this is never reached.
            _ => RawObject::new(),
        })
    }

    /// The keys of `raw()` that are not in `keys` (the model's wire keys), in wire order.
    pub(crate) fn extra(&self, keys: &[&str]) -> &RawObject {
        self.extra.get_or_init(|| {
            let mut out = RawObject::new();
            for (key, value) in self.raw().iter() {
                if !keys.contains(&key) {
                    out.insert(key.to_owned(), value.clone());
                }
            }
            out
        })
    }
}

/// `o` with the value of every secret key (§13 list, any letter case, `_` and `-` ignored) at any depth replaced
/// by `***`; every other value as received.
pub(crate) fn masked(mut o: RawObject) -> RawObject {
    mask_object(&mut o);
    o
}

fn mask_object(o: &mut RawObject) {
    for (key, value) in o.iter_mut() {
        if is_sensitive_key(key) {
            *value = RawValue::String(MASK.to_owned());
        } else {
            mask_value(value);
        }
    }
}

fn mask_value(value: &mut RawValue) {
    match value {
        RawValue::Object(o) => mask_object(o),
        RawValue::Array(items) => items.iter_mut().for_each(mask_value),
        _ => {}
    }
}

/// The object of a frame that is not a JSON object: `{"text": <the frame, invalid UTF-8 as U+FFFD>}`.
pub(crate) fn text_object(src: &[u8]) -> RawObject {
    let mut o = RawObject::new();
    o.insert(
        "text".to_owned(),
        RawValue::String(String::from_utf8_lossy(src).into_owned()),
    );
    o
}

/// Why a frame could not be read from its tokens: not one JSON object, or the model failed.
#[derive(Debug)]
pub(crate) enum TokenFail {
    /// Not one valid JSON object.
    Invalid,
    /// The object failed its model (the frame decoder reads it again through the tree, which names the failure).
    Model,
}

impl From<JsonError> for TokenFail {
    fn from(_: JsonError) -> Self {
        Self::Invalid
    }
}

/// A top-level value of an object read from its tokens: a scalar, or a container (skipped).
pub(crate) enum Scalar<'a> {
    Null,
    Bool,
    Num(&'a str),
    Str(Cow<'a, str>),
    Container,
}

impl Scalar<'_> {
    /// The value as the field converters see it.
    pub(crate) fn value(&self) -> FieldValue<'_> {
        match self {
            Self::Null => FieldValue::Null,
            Self::Num(n) => FieldValue::Num(n),
            Self::Str(s) => FieldValue::Str(s),
            Self::Bool | Self::Container => FieldValue::Other,
        }
    }
}

/// The top-level entries of one JSON object, read straight from the tokens (no tree): nested arrays and objects are
/// checked and skipped. The whole input must be that one object.
pub(crate) struct ObjectTokens<'a> {
    tokens: Tokens<'a>,
}

impl<'a> ObjectTokens<'a> {
    /// Starts reading `input`, which must begin with an object.
    pub(crate) fn open(input: &'a [u8]) -> Result<Self, TokenFail> {
        let mut tokens = Tokens::new(input);
        match tokens.next_token()? {
            Some(Token::ObjectStart) => Ok(Self { tokens }),
            _ => Err(TokenFail::Invalid),
        }
    }

    /// The next key and its value; `None` after the closing brace when nothing but whitespace follows.
    pub(crate) fn next_entry(&mut self) -> Result<Option<(Cow<'a, str>, Scalar<'a>)>, TokenFail> {
        match self.tokens.next_token()? {
            Some(Token::Key(key)) => {
                let value = self.value()?;
                Ok(Some((key, value)))
            }
            Some(Token::ObjectEnd) => match self.tokens.next_token()? {
                None => Ok(None),
                Some(_) => Err(TokenFail::Invalid),
            },
            _ => Err(TokenFail::Invalid),
        }
    }

    fn value(&mut self) -> Result<Scalar<'a>, TokenFail> {
        Ok(match self.tokens.next_token()? {
            Some(Token::Str(s)) => Scalar::Str(s),
            Some(Token::Number(n)) => Scalar::Num(n),
            Some(Token::Bool(_)) => Scalar::Bool,
            Some(Token::Null) => Scalar::Null,
            Some(Token::ObjectStart | Token::ArrayStart) => {
                let mut depth = 1usize;
                while depth > 0 {
                    match self.tokens.next_token()? {
                        Some(Token::ObjectStart | Token::ArrayStart) => depth += 1,
                        Some(Token::ObjectEnd | Token::ArrayEnd) => depth -= 1,
                        Some(_) => {}
                        None => return Err(TokenFail::Invalid),
                    }
                }
                Scalar::Container
            }
            _ => return Err(TokenFail::Invalid),
        })
    }
}

/// The first top-level `t` of a frame when it is a string (read from the tokens, stopping there); `None` when the
/// frame is not an object or has no text `t` before an error.
pub(crate) fn first_type(src: &[u8]) -> Option<Cow<'_, str>> {
    let mut entries = ObjectTokens::open(src).ok()?;
    while let Ok(Some((key, value))) = entries.next_entry() {
        if key == "t" {
            return match value {
                Scalar::Str(t) => Some(t),
                _ => None,
            };
        }
    }
    None
}

/// A field of a record read from its tokens: absent, a converted value (`None` for null or blank), or a value that
/// failed its type. A repeated key keeps its last value (Python's rule).
pub(crate) enum Slot<T> {
    Absent,
    Value(Option<T>),
    Failed,
}

impl<T> Slot<T> {
    /// Sets the converted value of the key (replacing an earlier one).
    pub(crate) fn put(&mut self, converted: Result<Option<T>, FieldParse>) {
        *self = match converted {
            Ok(value) => Self::Value(value),
            Err(_) => Self::Failed,
        };
    }

    /// The field's value, the absence or failure recorded in `fails`.
    pub(crate) fn take(self, fails: &mut Failures, key: &str, flags: Flags) -> Option<T> {
        match self {
            Self::Absent => {
                fails.missing(key, flags);
                None
            }
            Self::Value(value) => value,
            Self::Failed => {
                fails.fail(key, flags, vec![key.to_owned()]);
                None
            }
        }
    }
}

impl Slot<Text> {
    /// A non-nullable text field: absent → `default`; null or a failing value fails the record.
    pub(crate) fn take_text(
        self,
        fails: &mut Failures,
        key: &str,
        flags: Flags,
        default: &'static str,
    ) -> Text {
        match self {
            Self::Absent => {
                fails.missing(key, flags);
                Text::from(default)
            }
            Self::Value(Some(s)) => s,
            Self::Value(None) | Self::Failed => {
                fails.fail(key, flags | NOT_NULL, vec![key.to_owned()]);
                Text::from(default)
            }
        }
    }
}

/// A `str` value read from a frame's tokens: a [`Text`] sharing `src` when the string is the frame's own bytes (no
/// escape), else a copy; null → `None`; a bool, an array or an object fails.
pub(crate) fn field_text<'v>(v: FieldValue<'v>, src: &Bytes) -> Result<Option<Text>, FieldParse> {
    Ok(fields::field_str_ref(v)?.map(|s| Text::from_frame(src, s)))
}

/// Builds a model from wire JSON text (the models' `from_wire`): the text is kept as the source of `raw()`; a parse
/// failure is a [`Error::ResponseParse`] that names fields only; lenient fields and unknown timestamp shapes are
/// logged at WARNING on `tradesmart`.
pub(crate) fn from_wire<M>(
    json: &str,
    model: &'static str,
    parse: fn(&RawValue, &Bytes, &mut ParseContext) -> Result<M, ModelError>,
) -> Result<M, Error> {
    let fail =
        |message: &str| Error::response_parse(ResponseParseError::new(message, "", None, json));
    let src = Bytes::copy_from_slice(json.as_bytes());
    let value = parse_json(&src).map_err(|e| {
        fail(&format!(
            "Could not parse {model} response (not valid JSON: {e})"
        ))
    })?;
    let mut pc = ParseContext::new();
    let parsed = parse(&value, &src, &mut pc);
    pc.log_reports();
    parsed.map_err(|e| fail(&e.to_string()))
}

/// A value whose `Debug` shows no secret and no control or bidi character: server text goes through
/// [`redact_clean`], a [`RawObject`] through [`redact_clean_object`]; a type whose own `Debug` is already safe uses it.
pub(crate) trait SafeDebug: fmt::Debug {
    /// Writes the value as `Debug` does, made safe.
    fn safe_fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

/// `Debug` through [`SafeDebug`].
pub(crate) struct Safe<'a, T: ?Sized>(pub(crate) &'a T);

impl<T: SafeDebug + ?Sized> fmt::Debug for Safe<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.safe_fmt(f)
    }
}

impl SafeDebug for String {
    fn safe_fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&redact_clean(self), f)
    }
}

impl SafeDebug for RawObject {
    fn safe_fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&redact_clean_object(self), f)
    }
}

impl SafeDebug for Decimal {}
impl SafeDebug for i64 {}
impl SafeDebug for DateTime<Utc> {}
impl SafeDebug for DateTime<FixedOffset> {}
impl SafeDebug for Secret {}
impl SafeDebug for Text {}

/// Exact equality of two field values for the generated test-only `differences`: a decimal must have the same
/// value and the same scale (`1.10` is not `1.1`).
#[cfg(test)]
pub(crate) trait Same {
    /// Whether `self` and `other` are the same value.
    fn same(&self, other: &Self) -> bool;
}

#[cfg(test)]
impl Same for Decimal {
    fn same(&self, other: &Self) -> bool {
        self.serialize() == other.serialize()
    }
}

#[cfg(test)]
macro_rules! same_by_eq {
    ($($t:ty),*) => {$(
        impl Same for $t {
            fn same(&self, other: &Self) -> bool {
                self == other
            }
        }
    )*};
}
#[cfg(test)]
same_by_eq!(Text, i64, DateTime<Utc>, DateTime<FixedOffset>);

#[cfg(test)]
impl<T: Same> Same for Option<T> {
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Some(a), Some(b)) => a.same(b),
            (None, None) => true,
            _ => false,
        }
    }
}

impl<T: SafeDebug> SafeDebug for Option<T> {
    fn safe_fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            None => f.write_str("None"),
            Some(v) => f.debug_tuple("Some").field(&Safe(v)).finish(),
        }
    }
}

impl<T: SafeDebug> SafeDebug for Vec<T> {
    fn safe_fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter().map(Safe)).finish()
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

    fn obj(text: &str) -> RawValue {
        parse_json(text.as_bytes()).unwrap()
    }

    #[test]
    fn a_secret_field_is_a_secret_and_debug_hides_it() {
        let value = obj(r#"{"access_token":"tok-1","n":null,"bad":true}"#);
        let mut pc = ParseContext::new();
        let mut r = Record::begin("M", &value, &mut pc, false).unwrap();
        let token = r.secret("access_token", 0).unwrap();
        assert_eq!(token.expose(), "tok-1");
        assert!(r.secret("n", 0).is_none());
        assert!(r.secret("absent", 0).is_none());
        assert!(r.secret("bad", 0).is_none());
        assert_eq!(r.finish().unwrap_err().fields(), ["bad".to_owned()]);
        assert_eq!(format!("{:?}", Safe(&Some(token))), "Some(***)");
    }

    #[test]
    fn a_required_field_that_is_absent_fails_and_text_has_a_default() {
        let value = obj(r#"{"t":null}"#);
        let mut pc = ParseContext::new();
        let mut r = Record::begin("M", &value, &mut pc, false).unwrap();
        assert_eq!(r.str("x", REQUIRED), None);
        assert_eq!(r.text("y", 0, "d"), "d");
        assert_eq!(r.text("t", LENIENT, ""), "");
        let err = r.finish().unwrap_err();
        assert_eq!(err.fields(), ["t".to_owned(), "x".to_owned()]);
        assert!(!err.is_protected());
    }

    #[test]
    fn every_scalar_reader_converts_its_type() {
        let value = obj(
            r#"{"v":"12345678901234567890","q":"65.0","e":"1730966400","i":"10-11-2026","s":7,"p":"1.10","sp":"42949672.95","en":"nse"}"#,
        );
        let mut pc = ParseContext::new();
        let mut r = Record::begin("M", &value, &mut pc, false).unwrap();
        assert_eq!(
            r.volume("v", 0).unwrap().to_string(),
            "12345678901234567890"
        );
        assert_eq!(r.quantity("q", 0), Some(65));
        assert_eq!(r.epoch_time("e", 0).unwrap().timestamp(), 1_730_966_400);
        assert_eq!(
            r.ist_datetime("i", 0).unwrap().to_rfc3339(),
            "2026-11-10T00:00:00+05:30"
        );
        assert_eq!(r.str("s", 0).as_deref(), Some("7"));
        assert_eq!(r.price("p", 0).unwrap().to_string(), "1.10");
        assert_eq!(r.stream_price("sp", 0), None);
        assert_eq!(
            r.enumeration::<crate::models::Exchange>("en", 0),
            Some(crate::models::Exchange::Nse)
        );
        r.finish().unwrap();
    }

    #[test]
    fn a_nested_record_is_never_lenient() {
        let value = obj(r#"{"prc":"x"}"#);
        let mut pc = ParseContext::new();
        let mut r = Record::begin("M", &value, &mut pc, true).unwrap();
        assert_eq!(r.price("prc", LENIENT), None);
        assert_eq!(r.finish().unwrap_err().fields(), ["prc".to_owned()]);
        assert!(pc.lenient.is_empty());
    }

    #[test]
    fn enum_lookup_trims_and_ignores_case_as_python() {
        let table = [("MIS", 0), ("I", 0), ("CNC", 1)];
        assert_eq!(enum_lookup(" mis\u{a0}", &table), Some(0));
        assert_eq!(enum_lookup("i", &table), Some(0));
        // Python's str.upper() maps the dotless i to I.
        assert_eq!(enum_lookup("m\u{131}s", &table), Some(0));
        assert_eq!(enum_lookup("cnç", &table), None);
        assert_eq!(enum_lookup("", &table), None);
    }

    #[test]
    fn object_tokens_skip_containers_and_refuse_trailing_data() {
        let mut entries =
            ObjectTokens::open(br#" {"a":[1,{"b":[]}],"c":{"d":{}},"e":"x\"y","f":true} "#)
                .unwrap();
        let mut seen = Vec::new();
        while let Some((key, value)) = entries.next_entry().ok().unwrap() {
            seen.push((key.into_owned(), value.value() == FieldValue::Other));
        }
        assert_eq!(
            seen,
            [
                ("a".to_owned(), true),
                ("c".to_owned(), true),
                ("e".to_owned(), false),
                ("f".to_owned(), true)
            ]
        );
        let mut entries = ObjectTokens::open(br#"{"a":1} x"#).unwrap();
        assert!(matches!(entries.next_entry(), Ok(Some(_))));
        assert!(matches!(entries.next_entry(), Err(TokenFail::Invalid)));
        assert!(matches!(
            ObjectTokens::open(b"[1]"),
            Err(TokenFail::Invalid)
        ));
    }

    #[test]
    fn first_type_reads_the_first_text_t() {
        assert_eq!(
            first_type(br#"{"a":{"t":"x"},"t":"tk"}"#).as_deref(),
            Some("tk")
        );
        assert_eq!(first_type(br#"{"t":5}"#), None);
        assert_eq!(first_type(br#"{"a":1}"#), None);
        assert_eq!(first_type(b"nope"), None);
        assert_eq!(first_type(br#"{"t":"tk","x":"#).as_deref(), Some("tk"));
    }

    #[test]
    fn masking_reaches_every_depth_and_keeps_other_values() {
        let RawValue::Object(o) =
            obj(r#"{"a":[{"Secret-Key":"s","b":[{"code":1}]}],"susertoken":{"x":1},"n":1.10}"#)
        else {
            panic!()
        };
        assert_eq!(
            masked(o).to_json_string(),
            r#"{"a":[{"Secret-Key":"***","b":[{"code":"***"}]}],"susertoken":"***","n":1.10}"#
        );
    }

    #[test]
    fn reports_are_logged_and_cleared() {
        let mut pc = ParseContext::new();
        pc.report_shape("99");
        pc.report_shape("99");
        pc.lenient.push(LenientReport {
            subject: "Order".into(),
            keys: vec!["prc".into()],
        });
        assert_eq!(pc.new_shapes, ["99"]);
        pc.log_reports();
        assert!(pc.new_shapes.is_empty() && pc.lenient.is_empty());
        let mut full = ParseContext::new();
        for i in 0..fields::MAX_UNKNOWN_SHAPES + 5 {
            full.report_shape(&i.to_string());
        }
        assert_eq!(full.new_shapes.len(), fields::MAX_UNKNOWN_SHAPES);
        assert!(full.shapes_full);
        full.log_reports();
        assert!(!full.shapes_full);
    }
}
