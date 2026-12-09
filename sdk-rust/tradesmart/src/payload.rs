//! [`Payload`] and [`Value`]: a request body for the low-level `request()` call, keys sent in the order given.

use rust_decimal::Decimal;

use crate::price::Price;

/// A request body whose keys are sent in the order they were added, at every depth (a nested payload keeps its
/// order too). Build one with [`Payload::new`] and [`Payload::with`]:
///
/// ```
/// use tradesmart::Payload;
///
/// let body = Payload::new().with("exch", "NSE").with("token", "22");
/// assert_eq!(body.len(), 2);
/// ```
///
/// A key may appear only once: a payload with a key added twice is refused with
/// [`Error::RequestValidation`](crate::Error::RequestValidation) when the request is made, and nothing is sent.
#[derive(Debug, Clone, Default)]
pub struct Payload {
    fields: Vec<(String, Value)>,
}

impl Payload {
    /// An empty payload.
    pub fn new() -> Self {
        Self::default()
    }

    /// The payload with `key` and `value` added at the end.
    #[must_use]
    pub fn with(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.push(key, value);
        self
    }

    /// Adds `key` and `value` at the end.
    pub fn push(&mut self, key: impl Into<String>, value: impl Into<Value>) {
        self.fields.push((key.into(), value.into()));
    }

    /// The value of `key` (the first, if it was added twice), or `None` when the payload has no such key.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.fields.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// The keys and values in order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value)> + '_ {
        self.fields.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// The number of keys.
    pub fn len(&self) -> usize {
        self.fields.len()
    }

    /// Whether the payload has no keys.
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }
}

/// One value of a [`Payload`]. Every value is sent as a JSON string, or as a nested object or list of such values:
/// text as itself, a [`Decimal`] as plain text with its scale kept (`101.10` stays `"101.10"`), a [`Price`] as its
/// wire text, an integer as its digits, a `bool` as `"Yes"` or `"No"`.
///
/// Most values are built with `into()`, from `&str`, `String`, [`Decimal`], [`Price`], every integer type up to 64 bits
/// (`i8` to `i64`, `u8` to `u64`, `isize`, `usize`; each sent as its exact decimal digits), `bool`, `Vec<Value>` and
/// [`Payload`]:
///
/// ```
/// use tradesmart::Value;
///
/// let _: Value = 5_i64.into();
/// let _: Value = "NSE".into();
/// ```
///
/// A float has no conversion, so a binary value never reaches the wire by accident; use a [`Decimal`] or
/// [`Price::from_f64`]:
///
/// ```compile_fail
/// use tradesmart::Value;
///
/// let _: Value = 1.5_f64.into();
/// ```
#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum Value {
    /// Text, sent as itself.
    Text(String),
    /// A decimal, sent as plain text with its scale kept.
    Decimal(Decimal),
    /// A price, sent as its wire text.
    Price(Price),
    /// An integer, sent as its digits.
    Int(i64),
    /// An unsigned integer (from a `u64` or `usize`), sent as its digits.
    UInt(u64),
    /// A flag, sent as `"Yes"` or `"No"`.
    Bool(bool),
    /// A list, items in order.
    List(Vec<Value>),
    /// A nested object, keys in order.
    Object(Payload),
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Self::Text(s.to_owned())
    }
}

impl From<String> for Value {
    fn from(s: String) -> Self {
        Self::Text(s)
    }
}

impl From<Decimal> for Value {
    fn from(d: Decimal) -> Self {
        Self::Decimal(d)
    }
}

impl From<Price> for Value {
    fn from(p: Price) -> Self {
        Self::Price(p)
    }
}

impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Self::Bool(b)
    }
}

impl From<Vec<Value>> for Value {
    fn from(items: Vec<Value>) -> Self {
        Self::List(items)
    }
}

impl From<Payload> for Value {
    fn from(p: Payload) -> Self {
        Self::Object(p)
    }
}

/// `From` for the integer types that convert to `i64` without loss.
macro_rules! from_integer {
    ($($t:ty),*) => {$(
        impl From<$t> for Value {
            fn from(n: $t) -> Self {
                Self::Int(i64::from(n))
            }
        }
    )*};
}

from_integer!(i8, i16, i32, i64, u8, u16, u32);

impl From<u64> for Value {
    fn from(n: u64) -> Self {
        Self::UInt(n)
    }
}

impl From<usize> for Value {
    fn from(n: usize) -> Self {
        // `usize` is at most 64 bits on every target Rust supports; a wider one would still go out as its digits.
        match u64::try_from(n) {
            Ok(n) => Self::UInt(n),
            Err(_) => Self::Text(n.to_string()),
        }
    }
}

impl From<isize> for Value {
    fn from(n: isize) -> Self {
        // `isize` is at most 64 bits on every target Rust supports; a wider one would still go out as its digits.
        match i64::try_from(n) {
            Ok(n) => Self::Int(n),
            Err(_) => Self::Text(n.to_string()),
        }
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
    fn a_payload_keeps_insertion_order() {
        let mut p = Payload::new()
            .with("uid", "X")
            .with("actid", "Y")
            .with("b", 1);
        p.push("a", true);
        let keys: Vec<&str> = p.iter().map(|(k, _)| k).collect();
        assert_eq!(keys, ["uid", "actid", "b", "a"]);
        assert_eq!(p.len(), 4);
        assert!(!p.is_empty());
        assert!(Payload::new().is_empty());
    }

    #[test]
    fn get_finds_a_key() {
        let p = Payload::new().with("uid", "X").with("qty", 5_u32);
        assert!(matches!(p.get("uid"), Some(Value::Text(s)) if s == "X"));
        assert!(matches!(p.get("qty"), Some(Value::Int(5))));
        assert!(p.get("prc").is_none());
    }

    #[test]
    fn values_convert_from_the_documented_types() {
        assert!(matches!(Value::from("a"), Value::Text(s) if s == "a"));
        assert!(matches!(Value::from("a".to_owned()), Value::Text(s) if s == "a"));
        assert!(matches!(Value::from(Decimal::new(10110, 2)), Value::Decimal(d) if d.scale() == 2));
        assert!(matches!(Value::from(Price::from(5)), Value::Price(_)));
        assert!(matches!(Value::from(-3_i8), Value::Int(-3)));
        assert!(matches!(Value::from(u32::MAX), Value::Int(4_294_967_295)));
        assert!(matches!(Value::from(i64::MIN), Value::Int(i64::MIN)));
        assert!(matches!(Value::from(true), Value::Bool(true)));
        assert!(matches!(Value::from(vec![Value::from(1)]), Value::List(v) if v.len() == 1));
        assert!(matches!(Value::from(Payload::new()), Value::Object(p) if p.is_empty()));
    }

    /// The JSON of `{"v": value}` as the request body sends it.
    fn wire(value: Value) -> String {
        let mut out = Vec::new();
        crate::core::jdata::encode_jdata(&Payload::new().with("v", value), &mut out).unwrap();
        String::from_utf8(out)
            .unwrap()
            .strip_prefix("jData=")
            .unwrap()
            .to_owned()
    }

    #[test]
    fn u64_usize_and_isize_go_on_the_wire_as_their_digits() {
        assert_eq!(
            wire(Value::from(u64::MAX)),
            r#"{"v":"18446744073709551615"}"#
        );
        assert_eq!(wire(Value::from(0_u64)), r#"{"v":"0"}"#);
        assert_eq!(
            wire(Value::from(usize::MAX)),
            format!(r#"{{"v":"{}"}}"#, usize::MAX)
        );
        assert_eq!(
            wire(Value::from(isize::MIN)),
            format!(r#"{{"v":"{}"}}"#, isize::MIN)
        );
        assert_eq!(wire(Value::from(-7_isize)), r#"{"v":"-7"}"#);
        assert_eq!(
            wire(Value::from(i64::MIN)),
            r#"{"v":"-9223372036854775808"}"#
        );
    }
}
