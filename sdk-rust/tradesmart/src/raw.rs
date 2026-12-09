//! Raw JSON values as the server sent them: [`RawObject`] (wire keys in their order) and [`RawValue`] (numbers as
//! their exact source text, never a binary float).

use std::collections::HashMap;
use std::fmt;

/// A JSON number kept as its exact source text (`26111500000123456`, `1.10`, `1E+2`), so no digit and no scale is
/// lost; a model's field type converts it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NumberText(String);

impl NumberText {
    /// Wraps the source text of a JSON number (the reader checked its grammar).
    pub(crate) fn new(text: &str) -> Self {
        Self(text.to_owned())
    }

    /// The exact source text of the number.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A JSON value as the SDK read it.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawValue {
    /// JSON `null`.
    Null,
    /// JSON `true` or `false`.
    Bool(bool),
    /// A JSON number, as its exact source text.
    Number(NumberText),
    /// A JSON string.
    String(String),
    /// A JSON array.
    Array(Vec<RawValue>),
    /// A JSON object, wire keys in their order.
    Object(RawObject),
}

impl RawValue {
    /// The value as compact JSON text, written as [`RawObject::to_json_string`] writes an object (error bodies).
    pub(crate) fn to_json_string(&self) -> String {
        let mut out = String::new();
        write_value(&mut out, self);
        out
    }
}

/// From this many keys on, an object keeps a hash index next to its entries, so lookups and the reader's duplicate
/// check stay constant-time on a large object (a small object is searched in order, which is faster there).
const INDEX_FROM: usize = 16;

/// A JSON object as the server sent it: wire keys in their order, values as [`RawValue`]. A key sent twice keeps
/// the last value at the first key's position (as Python's `json.loads`). Models carry one as `raw()`, with secret
/// values already replaced by `***`. `Debug` prints the object as compact JSON.
#[derive(Clone, Default)]
pub struct RawObject {
    entries: Vec<(String, RawValue)>,
    index: Option<HashMap<String, usize>>,
}

impl RawObject {
    /// An empty object.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Adds `key` with `value` at the end, or replaces the value of an existing key in its place.
    pub(crate) fn insert(&mut self, key: String, value: RawValue) {
        if let Some(slot) = self.position(&key).and_then(|i| self.entries.get_mut(i)) {
            slot.1 = value;
            return;
        }
        let at = self.entries.len();
        if let Some(index) = &mut self.index {
            index.insert(key.clone(), at);
        }
        self.entries.push((key, value));
        if self.index.is_none() && self.entries.len() >= INDEX_FROM {
            self.index = Some(
                self.entries
                    .iter()
                    .enumerate()
                    .map(|(i, (k, _))| (k.clone(), i))
                    .collect(),
            );
        }
    }

    /// Where `key` sits in the entries.
    fn position(&self, key: &str) -> Option<usize> {
        match &self.index {
            Some(index) => index.get(key).copied(),
            None => self.entries.iter().position(|(k, _)| k == key),
        }
    }

    /// The entries in order, values changeable in place (the models mask secret values this way). Keys stay as they are.
    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = (&str, &mut RawValue)> + '_ {
        self.entries.iter_mut().map(|(k, v)| (k.as_str(), v))
    }

    /// The entries in order (crate-internal: redaction and the model parsers walk them).
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&str, &RawValue)> + '_ {
        self.entries.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// The wire keys in order.
    pub fn keys(&self) -> impl Iterator<Item = &str> + '_ {
        self.entries.iter().map(|(k, _)| k.as_str())
    }

    /// The value of `key`; `None` when the key is absent (a present key may hold [`RawValue::Null`]).
    pub fn get(&self, key: &str) -> Option<&RawValue> {
        self.position(key)
            .and_then(|i| self.entries.get(i))
            .map(|(_, v)| v)
    }

    /// The number of keys.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the object has no keys.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The object as compact JSON text: numbers in their exact wire text, strings escaped as Python's `json.dumps`
    /// with `ensure_ascii=False` does (only `"`, `\` and control characters below U+0020).
    pub fn to_json_string(&self) -> String {
        let mut out = String::new();
        write_object(&mut out, self);
        out
    }
}

fn write_object(out: &mut String, o: &RawObject) {
    out.push('{');
    for (i, (key, value)) in o.entries.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_string(out, key);
        out.push(':');
        write_value(out, value);
    }
    out.push('}');
}

fn write_value(out: &mut String, value: &RawValue) {
    match value {
        RawValue::Null => out.push_str("null"),
        RawValue::Bool(true) => out.push_str("true"),
        RawValue::Bool(false) => out.push_str("false"),
        RawValue::Number(n) => out.push_str(n.as_str()),
        RawValue::String(s) => write_string(out, s),
        RawValue::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(out, item);
            }
            out.push(']');
        }
        RawValue::Object(o) => write_object(out, o),
    }
}

fn write_string(out: &mut String, s: &str) {
    use fmt::Write as _;
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            // Writing to a String cannot fail.
            c if u32::from(c) < 0x20 => _ = write!(out, "\\u{:04x}", u32::from(c)),
            c => out.push(c),
        }
    }
    out.push('"');
}

impl PartialEq for RawObject {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}

impl Eq for RawObject {}

impl fmt::Debug for RawObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_json_string())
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

    fn n(text: &str) -> RawValue {
        RawValue::Number(NumberText::new(text))
    }

    fn s(text: &str) -> RawValue {
        RawValue::String(text.to_owned())
    }

    #[test]
    fn keys_keep_insertion_order_and_a_repeated_key_its_first_position() {
        let mut o = RawObject::new();
        o.insert("b".into(), n("1"));
        o.insert("a".into(), n("2"));
        o.insert("b".into(), n("3"));
        assert_eq!(o.keys().collect::<Vec<_>>(), ["b", "a"]);
        assert_eq!(o.get("b"), Some(&n("3")));
        assert_eq!(o.get("a"), Some(&n("2")));
        assert_eq!(o.get("c"), None);
        assert_eq!(o.len(), 2);
        assert!(!o.is_empty());
        assert!(RawObject::new().is_empty());
        assert_eq!(RawObject::new().len(), 0);
    }

    #[test]
    fn a_large_object_keeps_order_and_replaces_in_place() {
        let mut o = RawObject::new();
        for i in 0..100 {
            o.insert(format!("k{i}"), n(&i.to_string()));
        }
        o.insert("k3".into(), s("x"));
        o.insert("k99".into(), s("y"));
        assert_eq!(o.len(), 100);
        assert_eq!(o.keys().nth(3), Some("k3"));
        assert_eq!(o.get("k3"), Some(&s("x")));
        assert_eq!(o.get("k99"), Some(&s("y")));
        assert_eq!(o.get("k50"), Some(&n("50")));
        assert_eq!(o.get("k100"), None);
        let keys: Vec<String> = (0..100).map(|i| format!("k{i}")).collect();
        assert_eq!(o.keys().collect::<Vec<_>>(), keys);
    }

    #[test]
    fn json_text_keeps_number_text_and_escapes_as_python() {
        let mut inner = RawObject::new();
        inner.insert("k".into(), RawValue::Null);
        let mut o = RawObject::new();
        o.insert("lp".into(), n("101.10"));
        o.insert("big".into(), n("1E+2"));
        o.insert(
            "s".into(),
            s("a\"b\\c\n\r\t\u{8}\u{c}\u{1}\u{1f}\u{7f}é😀/"),
        );
        o.insert("t".into(), RawValue::Bool(true));
        o.insert("f".into(), RawValue::Bool(false));
        o.insert(
            "arr".into(),
            RawValue::Array(vec![n("1"), s("2"), RawValue::Array(vec![])]),
        );
        o.insert("obj".into(), RawValue::Object(inner));
        o.insert("e".into(), RawValue::Object(RawObject::new()));
        o.insert("q\"".into(), RawValue::Null);
        let want = concat!(
            r#"{"lp":101.10,"big":1E+2,"s":"a\"b\\c\n\r\t\b\f\u0001\u001f"#,
            "\u{7f}é😀/",
            r#"","t":true,"f":false,"arr":[1,"2",[]],"obj":{"k":null},"e":{},"q\"":null}"#
        );
        assert_eq!(o.to_json_string(), want);
        assert_eq!(format!("{o:?}"), want);
    }

    #[test]
    fn equality_follows_entries_in_order() {
        let mut a = RawObject::new();
        a.insert("x".into(), n("1"));
        a.insert("y".into(), n("2"));
        let mut b = RawObject::new();
        b.insert("x".into(), n("1"));
        b.insert("y".into(), n("2"));
        assert_eq!(a, b);
        let mut c = RawObject::new();
        c.insert("y".into(), n("2"));
        c.insert("x".into(), n("1"));
        assert_ne!(a, c);
        assert_eq!(a.iter().map(|(k, _)| k).collect::<Vec<_>>(), ["x", "y"]);
    }

    #[test]
    fn number_text_is_the_exact_source_text() {
        assert_eq!(
            NumberText::new("26111500000123456").as_str(),
            "26111500000123456"
        );
        assert_eq!(NumberText::new("1.10").as_str(), "1.10");
    }
}
