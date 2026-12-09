//! The SDK's own JSON reader: a strict RFC 8259 pull tokenizer over bytes, [`Tokens`], whose keys,
//! strings and numbers borrow the input where they can, and [`parse_json`], which builds a [`RawValue`] tree from
//! it. Numbers keep their exact source text; objects keep their key order; text inside strings is read as Python
//! reads server data (invalid UTF-8 and lone surrogate escapes become U+FFFD); a parse error names a byte offset and
//! a fixed reason, never any text of the input (a body may hold tokens or prices).

use std::borrow::Cow;
use std::fmt;

use crate::raw::{NumberText, RawObject, RawValue};

/// The deepest nesting of arrays and objects the reader accepts.
pub(crate) const MAX_DEPTH: usize = 512;

/// Input that is not valid JSON: the byte offset and a fixed reason, never any text of the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct JsonError {
    offset: usize,
    reason: &'static str,
}

impl JsonError {
    /// The byte offset in the input where the reader stopped.
    #[cfg(test)]
    pub(crate) fn offset(&self) -> usize {
        self.offset
    }

    /// The fixed reason.
    #[cfg(test)]
    pub(crate) fn reason(&self) -> &'static str {
        self.reason
    }
}

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid JSON at byte {}: {}", self.offset, self.reason)
    }
}

impl std::error::Error for JsonError {}

/// One token of the input. Keys and strings borrow the input unless they hold an escape; numbers always borrow it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Token<'a> {
    /// `{`
    ObjectStart,
    /// `}`
    ObjectEnd,
    /// `[`
    ArrayStart,
    /// `]`
    ArrayEnd,
    /// An object key (its `:` already read).
    Key(Cow<'a, str>),
    /// A string value.
    Str(Cow<'a, str>),
    /// A number value: its exact source text.
    Number(&'a str),
    /// `true` or `false`.
    Bool(bool),
    /// `null`.
    Null,
}

/// What the tokenizer expects next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// A value: the top-level one, after a `:` or after a `,` in an array.
    Value,
    /// A value or `]` (just after `[`).
    ArrayFirst,
    /// A key or `}` (just after `{`).
    ObjectFirst,
    /// A key (after a `,` in an object).
    Key,
    /// A `,` or the closing bracket of the open container; at the top level, the end of the value.
    AfterValue,
    /// The value is complete: only whitespace may follow.
    Done,
    /// An error was returned; it is returned again.
    Failed(JsonError),
}

/// Words of the open-container bit set (one bit per level: object or array), enough for [`MAX_DEPTH`] levels.
const KIND_WORDS: usize = MAX_DEPTH.div_ceil(64);

/// A strict pull tokenizer: one JSON value, then only whitespace. It never allocates except to unescape a key or
/// string that holds an escape.
pub(crate) struct Tokens<'a> {
    input: &'a [u8],
    pos: usize,
    state: State,
    depth: usize,
    /// Bit `d` set: the container at level `d` (0 is the outermost) is an object.
    objects: [u64; KIND_WORDS],
}

impl<'a> Tokens<'a> {
    /// A tokenizer over `input`.
    pub(crate) fn new(input: &'a [u8]) -> Self {
        Self {
            input,
            pos: 0,
            state: State::Value,
            depth: 0,
            objects: [0; KIND_WORDS],
        }
    }

    /// The next token; `Ok(None)` once the value is complete and only whitespace follows. After an error every
    /// call returns the same error.
    pub(crate) fn next_token(&mut self) -> Result<Option<Token<'a>>, JsonError> {
        loop {
            match self.state {
                State::Failed(err) => return Err(err),
                State::Done => {
                    self.skip_whitespace();
                    return match self.peek() {
                        None => Ok(None),
                        Some(_) => Err(self.fail(self.pos, "data after the JSON value")),
                    };
                }
                State::Value => return self.value().map(Some),
                State::ArrayFirst => {
                    self.skip_whitespace();
                    if self.peek() == Some(b']') {
                        return Ok(Some(self.close(Token::ArrayEnd)));
                    }
                    return self.value().map(Some);
                }
                State::ObjectFirst | State::Key => {
                    self.skip_whitespace();
                    return match self.peek() {
                        Some(b'"') => self.key().map(Some),
                        Some(b'}') if self.state == State::ObjectFirst => {
                            Ok(Some(self.close(Token::ObjectEnd)))
                        }
                        None => Err(self.fail(self.pos, "unexpected end of input")),
                        Some(_) => Err(self.fail(self.pos, "expected an object key")),
                    };
                }
                State::AfterValue => {
                    if self.depth == 0 {
                        self.state = State::Done;
                        continue;
                    }
                    self.skip_whitespace();
                    let in_object = self.in_object();
                    match self.peek() {
                        Some(b',') => {
                            self.pos += 1;
                            self.state = if in_object { State::Key } else { State::Value };
                        }
                        Some(b'}') if in_object => return Ok(Some(self.close(Token::ObjectEnd))),
                        Some(b']') if !in_object => return Ok(Some(self.close(Token::ArrayEnd))),
                        None => return Err(self.fail(self.pos, "unexpected end of input")),
                        Some(_) => {
                            return Err(
                                self.fail(self.pos, "expected a comma or a closing bracket")
                            );
                        }
                    }
                }
            }
        }
    }

    /// Records `reason` at `offset` as the error every later call returns.
    fn fail(&mut self, offset: usize, reason: &'static str) -> JsonError {
        let err = JsonError { offset, reason };
        self.state = State::Failed(err);
        err
    }

    fn peek(&self) -> Option<u8> {
        self.input.get(self.pos).copied()
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    /// Whether the innermost open container is an object.
    fn in_object(&self) -> bool {
        let Some(level) = self.depth.checked_sub(1) else {
            return false;
        };
        self.objects
            .get(level / 64)
            .is_some_and(|word| word & (1 << (level % 64)) != 0)
    }

    /// Opens a container at the current position, or fails past [`MAX_DEPTH`].
    fn open(&mut self, object: bool) -> Result<(), JsonError> {
        if self.depth >= MAX_DEPTH {
            return Err(self.fail(self.pos, "nesting deeper than 512 levels"));
        }
        let level = self.depth;
        if let Some(word) = self.objects.get_mut(level / 64) {
            let bit = 1 << (level % 64);
            if object {
                *word |= bit;
            } else {
                *word &= !bit;
            }
        }
        self.depth += 1;
        self.pos += 1;
        Ok(())
    }

    /// Consumes the closing bracket of the innermost container.
    fn close(&mut self, token: Token<'a>) -> Token<'a> {
        self.pos += 1;
        self.depth = self.depth.saturating_sub(1);
        self.state = State::AfterValue;
        token
    }

    /// Reads a value (or the start of a container).
    fn value(&mut self) -> Result<Token<'a>, JsonError> {
        self.skip_whitespace();
        match self.peek() {
            Some(b'{') => {
                self.open(true)?;
                self.state = State::ObjectFirst;
                Ok(Token::ObjectStart)
            }
            Some(b'[') => {
                self.open(false)?;
                self.state = State::ArrayFirst;
                Ok(Token::ArrayStart)
            }
            Some(b'"') => {
                let s = self.string()?;
                self.state = State::AfterValue;
                Ok(Token::Str(s))
            }
            Some(b't') => self.literal(b"true", Token::Bool(true)),
            Some(b'f') => self.literal(b"false", Token::Bool(false)),
            Some(b'n') => self.literal(b"null", Token::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            None => Err(self.fail(self.pos, "unexpected end of input")),
            Some(_) => Err(self.fail(self.pos, "unexpected character")),
        }
    }

    /// Reads a key and the `:` after it.
    fn key(&mut self) -> Result<Token<'a>, JsonError> {
        let key = self.string()?;
        self.skip_whitespace();
        match self.peek() {
            Some(b':') => self.pos += 1,
            None => return Err(self.fail(self.pos, "unexpected end of input")),
            Some(_) => return Err(self.fail(self.pos, "expected a colon")),
        }
        self.state = State::Value;
        Ok(Token::Key(key))
    }

    fn literal(&mut self, word: &'static [u8], token: Token<'a>) -> Result<Token<'a>, JsonError> {
        let end = self.pos.saturating_add(word.len());
        if self.input.get(self.pos..end) != Some(word) {
            return Err(self.fail(self.pos, "invalid literal"));
        }
        self.pos = end;
        self.state = State::AfterValue;
        Ok(token)
    }

    fn skip_digits(&mut self) -> usize {
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        self.pos - start
    }

    /// Reads a number: `-? (0 | [1-9][0-9]*) (. [0-9]+)? ([eE] [+-]? [0-9]+)?`, kept as its source text.
    fn number(&mut self) -> Result<Token<'a>, JsonError> {
        let input = self.input;
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.skip_digits();
            }
            _ => return Err(self.fail(self.pos, "invalid number")),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if self.skip_digits() == 0 {
                return Err(self.fail(self.pos, "invalid number"));
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if self.skip_digits() == 0 {
                return Err(self.fail(self.pos, "invalid number"));
            }
        }
        let text = input
            .get(start..self.pos)
            .and_then(|bytes| std::str::from_utf8(bytes).ok());
        let Some(text) = text else {
            return Err(self.fail(start, "invalid number"));
        };
        self.state = State::AfterValue;
        Ok(Token::Number(text))
    }

    /// Reads a string (the position is at its opening quote): borrowed from the input unless it holds an escape or
    /// invalid UTF-8. Each invalid UTF-8 sequence becomes U+FFFD, per maximal subpart, exactly as Python's
    /// `bytes.decode("utf-8", errors="replace")` (the reference decodes every body and frame that way); a run never
    /// splits a sequence, since it ends only at an ASCII byte.
    fn string(&mut self) -> Result<Cow<'a, str>, JsonError> {
        let input = self.input;
        self.pos += 1;
        let mut owned: Option<String> = None;
        loop {
            let run_start = self.pos;
            while let Some(&b) = input.get(self.pos) {
                if b == b'"' || b == b'\\' || b < 0x20 {
                    break;
                }
                self.pos += 1;
            }
            let text = String::from_utf8_lossy(input.get(run_start..self.pos).unwrap_or_default());
            match self.peek() {
                Some(b'"') => {
                    self.pos += 1;
                    return Ok(match (owned, text) {
                        (None, text) => text,
                        (Some(mut s), text) => {
                            s.push_str(&text);
                            Cow::Owned(s)
                        }
                    });
                }
                Some(b'\\') => {
                    let c = self.escape()?;
                    let s = owned.get_or_insert_with(String::new);
                    s.push_str(&text);
                    s.push(c);
                }
                None => return Err(self.fail(self.pos, "unterminated string")),
                Some(_) => return Err(self.fail(self.pos, "control character in a string")),
            }
        }
    }

    /// Reads the escape at the position (its backslash) and returns its character. A high surrogate followed by a
    /// `\u` escape of a low one is that pair's character; a lone or mismatched surrogate is U+FFFD (Python keeps it
    /// as a lone code unit, which a Rust string cannot hold), and a following escape is read on its own.
    fn escape(&mut self) -> Result<char, JsonError> {
        let at = self.pos;
        let c = match self.input.get(at + 1) {
            Some(b'"') => '"',
            Some(b'\\') => '\\',
            Some(b'/') => '/',
            Some(b'b') => '\u{8}',
            Some(b'f') => '\u{c}',
            Some(b'n') => '\n',
            Some(b'r') => '\r',
            Some(b't') => '\t',
            Some(b'u') => {
                let high = self.hex4(at)?;
                self.pos = at + 6;
                let code = match high {
                    0xD800..=0xDBFF => {
                        let next = self.pos;
                        let low = (self.input.get(next..next + 2) == Some(b"\\u".as_slice()))
                            .then(|| hex4_at(self.input, next))
                            .flatten()
                            .filter(|low| (0xDC00..=0xDFFF).contains(low));
                        match low {
                            Some(low) => {
                                self.pos = next + 6;
                                0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00)
                            }
                            None => 0xFFFD,
                        }
                    }
                    0xDC00..=0xDFFF => 0xFFFD,
                    code => code,
                };
                return Ok(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER));
            }
            None => return Err(self.fail(self.input.len(), "unterminated string")),
            Some(_) => return Err(self.fail(at, "invalid escape")),
        };
        self.pos = at + 2;
        Ok(c)
    }

    /// The four hexadecimal digits after the `\u` at `at`.
    fn hex4(&mut self, at: usize) -> Result<u32, JsonError> {
        hex4_at(self.input, at).ok_or_else(|| self.fail(at, "invalid escape"))
    }
}

/// The four hexadecimal digits after the `\u` at `at` in `input`.
fn hex4_at(input: &[u8], at: usize) -> Option<u32> {
    input.get(at + 2..at + 6)?.iter().try_fold(0u32, |acc, &b| {
        let d = char::from(b).to_digit(16)?;
        Some((acc << 4) | d)
    })
}

/// A container being built by [`parse_json`].
enum Frame {
    Array(Vec<RawValue>),
    /// The object and the key whose value comes next.
    Object(RawObject, Option<String>),
}

/// Reads one JSON value (RFC 8259, strict) into a tree: a duplicate key keeps the last value at the first key's
/// position (as Python's `json.loads` into a `dict`). Inside a string (key or value), invalid UTF-8 and a lone or
/// mismatched surrogate escape become U+FFFD, as the Python reference reads server data; trailing data, `NaN` and
/// `Infinity`, invalid UTF-8 outside a string, a control character or bad escape in a string, an unterminated
/// string and nesting deeper than [`MAX_DEPTH`] are refused.
pub(crate) fn parse_json(bytes: &[u8]) -> Result<RawValue, JsonError> {
    let mut tokens = Tokens::new(bytes);
    let mut stack: Vec<Frame> = Vec::new();
    let mut root = None;
    // The tokenizer checks the structure, so a mismatch below cannot happen; it is an error, never a panic.
    let mismatch = |tokens: &Tokens<'_>| JsonError {
        offset: tokens.pos,
        reason: "internal reader error",
    };
    while let Some(token) = tokens.next_token()? {
        let value = match token {
            Token::ObjectStart => {
                stack.push(Frame::Object(RawObject::new(), None));
                continue;
            }
            Token::ArrayStart => {
                stack.push(Frame::Array(Vec::new()));
                continue;
            }
            Token::Key(key) => {
                match stack.last_mut() {
                    Some(Frame::Object(_, next)) => *next = Some(key.into_owned()),
                    _ => return Err(mismatch(&tokens)),
                }
                continue;
            }
            Token::ObjectEnd => match stack.pop() {
                Some(Frame::Object(o, _)) => RawValue::Object(o),
                _ => return Err(mismatch(&tokens)),
            },
            Token::ArrayEnd => match stack.pop() {
                Some(Frame::Array(items)) => RawValue::Array(items),
                _ => return Err(mismatch(&tokens)),
            },
            Token::Str(s) => RawValue::String(s.into_owned()),
            Token::Number(n) => RawValue::Number(NumberText::new(n)),
            Token::Bool(b) => RawValue::Bool(b),
            Token::Null => RawValue::Null,
        };
        match stack.last_mut() {
            None => root = Some(value),
            Some(Frame::Array(items)) => items.push(value),
            Some(Frame::Object(o, next)) => match next.take() {
                Some(key) => o.insert(key, value),
                None => return Err(mismatch(&tokens)),
            },
        }
    }
    root.ok_or(JsonError {
        offset: bytes.len(),
        reason: "unexpected end of input",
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
    use std::time::{Duration, Instant};

    use proptest::prelude::*;

    fn parse(text: &str) -> RawValue {
        parse_json(text.as_bytes()).unwrap_or_else(|e| panic!("parse_json({text:?}): {e}"))
    }

    fn obj(v: &RawValue) -> &RawObject {
        match v {
            RawValue::Object(o) => o,
            other => panic!("not an object: {other:?}"),
        }
    }

    fn arr(v: &RawValue) -> &[RawValue] {
        match v {
            RawValue::Array(a) => a,
            other => panic!("not an array: {other:?}"),
        }
    }

    fn num(v: Option<&RawValue>) -> &str {
        match v {
            Some(RawValue::Number(n)) => n.as_str(),
            other => panic!("not a number: {other:?}"),
        }
    }

    fn s(text: &str) -> RawValue {
        RawValue::String(text.to_owned())
    }

    /// The JSON escape backslash-u and four hex digits.
    fn esc(hex: &str) -> String {
        format!("\\u{hex}")
    }

    #[test]
    fn numbers_keep_their_exact_text() {
        let v = parse(
            r#"{"a":26111500000123456,"b":1.10,"c":1E+2,"d":-0,"e":0.000000000000000000001}"#,
        );
        let o = obj(&v);
        assert_eq!(num(o.get("a")), "26111500000123456");
        assert_eq!(num(o.get("b")), "1.10");
        assert_eq!(num(o.get("c")), "1E+2");
        assert_eq!(num(o.get("d")), "-0");
        assert_eq!(num(o.get("e")), "0.000000000000000000001");
    }

    #[test]
    fn every_value_type_is_read() {
        let text = format!(
            r#" {{"s":"x{}\n","t":true,"f":false,"n":null,"arr":[1,"2",[],{{}}],"obj":{{"k":"v"}}}} "#,
            esc("00e9")
        );
        let v = parse(&text);
        let o = obj(&v);
        assert_eq!(
            o.keys().collect::<Vec<_>>(),
            ["s", "t", "f", "n", "arr", "obj"]
        );
        assert_eq!(o.get("s"), Some(&s("xé\n")));
        assert_eq!(o.get("t"), Some(&RawValue::Bool(true)));
        assert_eq!(o.get("f"), Some(&RawValue::Bool(false)));
        assert_eq!(o.get("n"), Some(&RawValue::Null));
        let a = arr(o.get("arr").unwrap());
        assert_eq!(a.len(), 4);
        assert_eq!(num(a.first()), "1");
        assert_eq!(a.get(1), Some(&s("2")));
        assert_eq!(a.get(2), Some(&RawValue::Array(vec![])));
        assert!(obj(&a[3]).is_empty());
        assert_eq!(obj(o.get("obj").unwrap()).get("k"), Some(&s("v")));
    }

    #[test]
    fn top_level_scalars_and_arrays_are_read() {
        assert_eq!(parse(r#""abc""#), s("abc"));
        assert_eq!(parse("12.50"), RawValue::Number(NumberText::new("12.50")));
        assert_eq!(parse("null\r\n\t "), RawValue::Null);
        assert_eq!(parse("true"), RawValue::Bool(true));
        assert_eq!(arr(&parse(r#"[{"a":1},{"a":2}]"#)).len(), 2);
    }

    // Python's json.loads builds a dict: a repeated key replaces the value and keeps the first position. Confirmed
    // with Python 3.15.2 (python:3.15-slim, in Docker): json.loads('{"a":1,"b":2,"a":3}') -> [('a', 3), ('b', 2)];
    // json.loads('{"x":{"a":1,"a":2},"y":0,"x":5}') -> [('x', 5), ('y', 0)].
    #[test]
    fn a_duplicate_key_keeps_the_last_value_at_the_first_position() {
        let v = parse(r#"{"a":1,"a":2}"#);
        assert_eq!(obj(&v).len(), 1);
        assert_eq!(num(obj(&v).get("a")), "2");
        let v = parse(r#"{"a":1,"b":2,"a":3}"#);
        assert_eq!(obj(&v).keys().collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(num(obj(&v).get("a")), "3");
        let v = parse(r#"{"x":{"a":1,"a":2},"y":0,"x":5}"#);
        assert_eq!(obj(&v).keys().collect::<Vec<_>>(), ["x", "y"]);
        assert_eq!(num(obj(&v).get("x")), "5");
    }

    #[test]
    fn invalid_text_is_refused_and_the_error_quotes_none_of_it() {
        const SECRET: &str = "SYNTHETICSECRET";
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("NaN", format!(r#"[NaN,"{SECRET}"]"#).into_bytes()),
            (
                "Infinity",
                format!(r#"{{"{SECRET}":Infinity}}"#).into_bytes(),
            ),
            (
                "minus Infinity",
                format!(r#"["{SECRET}",-Infinity]"#).into_bytes(),
            ),
            (
                "trailing comma array",
                format!(r#"["{SECRET}",]"#).into_bytes(),
            ),
            (
                "trailing comma object",
                format!(r#"{{"{SECRET}":1,}}"#).into_bytes(),
            ),
            (
                "high surrogate then the end",
                format!(r#"["{SECRET}{}"#, esc("d800")).into_bytes(),
            ),
            (
                "high surrogate then a bad escape",
                format!(r#"["{SECRET}{}{}"]"#, esc("d800"), esc("zzzz")).into_bytes(),
            ),
            (
                "truncated UTF-8 then the end",
                [format!(r#"["{SECRET}"#).as_bytes(), b"\xc3"].concat(),
            ),
            (
                "invalid UTF-8 outside a string",
                [format!(r#"["{SECRET}","#).as_bytes(), b"\xff]"].concat(),
            ),
            (
                "invalid UTF-8 after a value",
                [format!(r#"["{SECRET}""#).as_bytes(), b"\xc3\xa9]"].concat(),
            ),
            (
                "trailing data",
                format!(r#"{{"a":"{SECRET}"}} x"#).into_bytes(),
            ),
            ("two values", format!(r#""{SECRET}" "b""#).into_bytes()),
            ("unclosed", format!(r#"["{SECRET}""#).into_bytes()),
            ("unclosed object", format!(r#"{{"{SECRET}":1"#).into_bytes()),
            ("empty", Vec::new()),
            ("blank", b"  \n".to_vec()),
            ("bad literal", format!(r#"[tru, "{SECRET}"]"#).into_bytes()),
            ("leading zero", format!(r#"[01, "{SECRET}"]"#).into_bytes()),
            ("bare fraction", format!(r#"[.5, "{SECRET}"]"#).into_bytes()),
            (
                "no fraction digits",
                format!(r#"[1., "{SECRET}"]"#).into_bytes(),
            ),
            (
                "no exponent digits",
                format!(r#"[1e+, "{SECRET}"]"#).into_bytes(),
            ),
            ("plus sign", format!(r#"[+1, "{SECRET}"]"#).into_bytes()),
            ("hex number", format!(r#"[0x10, "{SECRET}"]"#).into_bytes()),
            (
                "control character",
                [format!(r#"["{SECRET}"#).as_bytes(), b"\x01\"]"].concat(),
            ),
            (
                "raw newline in string",
                [format!(r#"["{SECRET}"#).as_bytes(), b"\n\"]"].concat(),
            ),
            ("single quotes", format!("['{SECRET}']").into_bytes()),
            ("missing colon", format!(r#"{{"{SECRET}" 1}}"#).into_bytes()),
            (
                "key not a string",
                format!(r#"{{1:"{SECRET}"}}"#).into_bytes(),
            ),
            ("mismatched close", format!(r#"["{SECRET}"}}"#).into_bytes()),
            ("bad escape", format!(r#"["{SECRET}\x"]"#).into_bytes()),
            (
                "UTF-8 BOM",
                [
                    b"\xef\xbb\xbf".as_slice(),
                    format!(r#"["{SECRET}"]"#).as_bytes(),
                ]
                .concat(),
            ),
        ];
        for (name, text) in cases {
            let err = match parse_json(&text) {
                Ok(v) => panic!("{name}: accepted as {v:?}"),
                Err(e) => e,
            };
            let msg = err.to_string();
            assert!(
                !msg.contains("SYNTH"),
                "{name}: error {msg:?} holds input text"
            );
            assert!(msg.starts_with("invalid JSON at byte "), "{name}: {msg:?}");
            assert!(
                !msg.contains('\''),
                "{name}: {msg:?} quotes an input character"
            );
            assert!(
                err.offset() <= text.len(),
                "{name}: offset {} past the end",
                err.offset()
            );
        }
    }

    #[test]
    fn the_error_names_the_byte_offset() {
        let err = parse_json(b"[1,2,\xff]").unwrap_err();
        assert_eq!(err.offset(), 5);
        let err = parse_json(br#"{"a":1} ["#).unwrap_err();
        assert_eq!(err.offset(), 8);
        assert_eq!(err.reason(), "data after the JSON value");
        assert_eq!(
            err.to_string(),
            "invalid JSON at byte 8: data after the JSON value"
        );
        let err = parse_json(b"[\"ab\x01c\"]").unwrap_err();
        assert_eq!(
            (err.offset(), err.reason()),
            (4, "control character in a string")
        );
    }

    // Python decodes every REST body and stream frame with errors="replace" before json.loads, so an invalid UTF-8
    // sequence inside a string becomes U+FFFD per maximal subpart. Expected values from Python 3.15.2 in Docker:
    // json.loads(b'["' + seq + b'"]'.decode("utf-8", "replace")).
    #[test]
    fn invalid_utf8_in_a_string_becomes_u_fffd_as_python_replaces_it() {
        let cases: [(&[u8], &str); 13] = [
            (b"\xff", "\u{fffd}"),
            (b"\xed\xa0\x80", "\u{fffd}\u{fffd}\u{fffd}"),
            (b"\xe2\x82x", "\u{fffd}x"),
            (b"\xf0\x9f\x98x", "\u{fffd}x"),
            (b"\xc0\xaf", "\u{fffd}\u{fffd}"),
            (b"\xf4\x90\x80\x80", "\u{fffd}\u{fffd}\u{fffd}\u{fffd}"),
            (b"\x80\x80", "\u{fffd}\u{fffd}"),
            (b"a\xe2\x82\xacb\xe2\x28\xa1", "a\u{20ac}b\u{fffd}(\u{fffd}"),
            (
                b"\xf8\x88\x80\x80\x80",
                "\u{fffd}\u{fffd}\u{fffd}\u{fffd}\u{fffd}",
            ),
            (b"\xc3", "\u{fffd}"),
            (b"\xe0\x80\xaf", "\u{fffd}\u{fffd}\u{fffd}"),
            (b"\xf0\x80\x80\xaf", "\u{fffd}\u{fffd}\u{fffd}\u{fffd}"),
            (b"\xef\xbf\xbe", "\u{fffe}"),
        ];
        for (seq, want) in cases {
            let body = [b"[\"".as_slice(), seq, b"\"]"].concat();
            assert_eq!(arr(&parse_json(&body).unwrap()), [s(want)], "{seq:x?}");
        }
    }

    #[test]
    fn a_body_with_one_bad_byte_in_a_remark_keeps_everything_else() {
        let body =
            b"{\"stat\":\"Ok\",\"remarks\":\"buy \xff now\",\"k\xfe\":\"x\\n\xc3\",\"prc\":101.10}";
        let v = parse_json(body).unwrap();
        let o = obj(&v);
        assert_eq!(
            o.keys().collect::<Vec<_>>(),
            ["stat", "remarks", "k\u{fffd}", "prc"]
        );
        assert_eq!(o.get("remarks"), Some(&s("buy \u{fffd} now")));
        assert_eq!(o.get("k\u{fffd}"), Some(&s("x\n\u{fffd}")));
        assert_eq!(num(o.get("prc")), "101.10");
        // The tokenizer copies only the strings it had to repair.
        let got = collect_bytes(body);
        assert!(matches!(&got[1], Token::Key(Cow::Borrowed("stat"))));
        assert!(matches!(&got[2], Token::Str(Cow::Borrowed("Ok"))));
        assert!(matches!(&got[4], Token::Str(Cow::Owned(v)) if v == "buy \u{fffd} now"));
        assert!(matches!(&got[5], Token::Key(Cow::Owned(k)) if k == "k\u{fffd}"));
    }

    // Python's json.loads keeps a lone surrogate as a lone code unit, which a Rust string cannot hold: each lone
    // or mismatched surrogate escape becomes U+FFFD. Python 3.15.2: "\ud800" -> [d800]; "\ud800A" ->
    // [d800, 41]; "\udc00x" -> [dc00, 78]; "\ud800􏰀" -> [d800, 10fc00]; "\ud800\n" -> [d800, a].
    #[test]
    fn a_lone_or_mismatched_surrogate_escape_becomes_u_fffd() {
        for (escapes, want) in [
            (esc("d800"), "\u{fffd}"),
            (esc("D800"), "\u{fffd}"),
            (format!("{}{}", esc("d800"), esc("0041")), "\u{fffd}A"),
            (format!("{}x", esc("dc00")), "\u{fffd}x"),
            (
                format!("{}{}", esc("d800"), esc("dbff")),
                "\u{fffd}\u{fffd}",
            ),
            (
                format!("{}{}{}", esc("d800"), esc("dbff"), esc("dc00")),
                "\u{fffd}\u{10fc00}",
            ),
            (format!("{}\\n", esc("d800")), "\u{fffd}\n"),
            (format!("{}\\\"", esc("d800")), "\u{fffd}\""),
            (format!("a{}b", esc("dfff")), "a\u{fffd}b"),
        ] {
            let text = format!(r#"["{escapes}"]"#);
            assert_eq!(arr(&parse(&text)), [s(want)], "{text}");
            let key = format!(r#"{{"{escapes}":1}}"#);
            assert_eq!(
                obj(&parse(&key)).keys().collect::<Vec<_>>(),
                [want],
                "{key}"
            );
        }
    }

    #[test]
    fn surrogate_pairs_and_escaped_backslashes_are_read() {
        let pair = format!("{}{}", esc("d83d"), esc("de00"));
        // "<pair>", "\\" + "ud800" (an escaped backslash, then plain text), "\\<pair>", "\"\\", every short escape.
        let text = format!(r#"["{pair}","\\ud800","\\{pair}","\"\\","\/\b\f\n\r\t"]"#);
        let v = parse(&text);
        assert_eq!(
            arr(&v),
            [
                s("😀"),
                s("\\ud800"),
                s("\\😀"),
                s("\"\\"),
                s("/\u{8}\u{c}\n\r\t")
            ]
        );
    }

    #[test]
    fn unicode_escapes_are_read_and_malformed_ones_refused() {
        let text = format!(
            r#"["{}{}","{}{}","{}"]"#,
            esc("00e9"),
            esc("00E9"),
            esc("D83D"),
            esc("DE00"),
            esc("abcd")
        );
        assert_eq!(arr(&parse(&text)), [s("éé"), s("😀"), s("\u{abcd}")]);
        for bad in [
            format!(r#"["{}"]"#, esc("d8")),
            format!(r#"["{}"#, esc("d800")),
            format!(r#"["{}\"]"#, esc("d800")),
            format!(r#"["{}{}"]"#, esc("d800"), esc("zzzz")),
            format!(r#"["{}{}"]"#, esc("d800"), esc("dc0")),
            format!(r#"["{}"]"#, esc("zzzz")),
            r#""\"#.to_owned(),
        ] {
            assert!(parse_json(bad.as_bytes()).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn nesting_up_to_512_levels_is_read_and_513_refused() {
        let ok = format!("{}{}", "[".repeat(512), "]".repeat(512));
        parse(&ok);
        let ok_objects = format!("{}[]{}", r#"{"a":"#.repeat(511), "}".repeat(511));
        parse(&ok_objects);
        for text in [
            format!("{}{}", "[".repeat(513), "]".repeat(513)),
            format!("{}1{}", r#"{"a":"#.repeat(513), "}".repeat(513)),
            "[".repeat(100_000),
        ] {
            let err = parse_json(text.as_bytes()).unwrap_err();
            assert!(err.to_string().contains("512"), "{err}");
            assert_eq!(
                err.offset(),
                512 * if text.starts_with('{') { 5 } else { 1 }
            );
        }
    }

    fn collect(text: &str) -> Vec<Token<'_>> {
        collect_bytes(text.as_bytes())
    }

    fn collect_bytes(bytes: &[u8]) -> Vec<Token<'_>> {
        let mut tokens = Tokens::new(bytes);
        let mut out = Vec::new();
        while let Some(t) = tokens.next_token().unwrap() {
            out.push(t);
        }
        out
    }

    #[test]
    fn tokens_come_in_document_order() {
        use Token::*;
        let got = collect(r#" {"a":[1,-2.5e3,"x",true,false,null],"b":{},"c":[]} "#);
        assert_eq!(
            got,
            [
                ObjectStart,
                Key("a".into()),
                ArrayStart,
                Number("1"),
                Number("-2.5e3"),
                Str("x".into()),
                Bool(true),
                Bool(false),
                Null,
                ArrayEnd,
                Key("b".into()),
                ObjectStart,
                ObjectEnd,
                Key("c".into()),
                ArrayStart,
                ArrayEnd,
                ObjectEnd,
            ]
        );
    }

    #[test]
    fn tokens_over_a_touchline_frame_borrow_every_key_and_plain_string() {
        let frame = r#"{"t":"tf","e":"NSE","tk":"26000","lp":"24350.55","pc":"0.45","v":"1234567","o":"24300.00","h":"24400.10","l":"24250.00","c":"24241.45","ap":"24330.12","oi":"0","poi":"0","toi":"0","bq1":"75","bp1":"24350.50","sq1":"150","sp1":"24350.60","ft":"1794282300"}"#;
        let mut tokens = Tokens::new(frame.as_bytes());
        let (mut keys, mut strings) = (0, 0);
        while let Some(t) = tokens.next_token().unwrap() {
            match t {
                Token::Key(k) => {
                    assert!(matches!(k, Cow::Borrowed(_)), "key {k} was copied");
                    keys += 1;
                }
                Token::Str(v) => {
                    assert!(matches!(v, Cow::Borrowed(_)), "string {v} was copied");
                    strings += 1;
                }
                _ => {}
            }
        }
        assert_eq!((keys, strings), (19, 19));
        // A string with an escape is the only one that is copied.
        let got = collect(r#"{"k\"":"a\nb"}"#);
        assert!(matches!(&got[1], Token::Key(Cow::Owned(k)) if k == "k\""));
        assert!(matches!(&got[2], Token::Str(Cow::Owned(v)) if v == "a\nb"));
    }

    #[test]
    fn after_an_error_every_call_returns_the_same_error() {
        let mut tokens = Tokens::new(b"[1,]");
        assert_eq!(tokens.next_token(), Ok(Some(Token::ArrayStart)));
        assert_eq!(tokens.next_token(), Ok(Some(Token::Number("1"))));
        let err = tokens.next_token().unwrap_err();
        assert_eq!(err.offset(), 3);
        assert_eq!(tokens.next_token(), Err(err));
        assert_eq!(tokens.next_token(), Err(err));
    }

    #[test]
    fn after_the_value_only_none_is_returned() {
        let mut tokens = Tokens::new(b" 7 \n");
        assert_eq!(tokens.next_token(), Ok(Some(Token::Number("7"))));
        assert_eq!(tokens.next_token(), Ok(None));
        assert_eq!(tokens.next_token(), Ok(None));
    }

    /// The best of three timings of `parse_json(input)` is within 10 ms per KiB (at least 10 ms).
    fn assert_within_budget(input: &[u8]) {
        let kib = u32::try_from(input.len().div_ceil(1024).max(1)).unwrap();
        let budget = Duration::from_millis(10) * kib;
        let best = (0..3)
            .map(|_| {
                let start = Instant::now();
                let _ = parse_json(input);
                start.elapsed()
            })
            .min()
            .unwrap();
        assert!(
            best <= budget,
            "{} bytes took {best:?} (budget {budget:?})",
            input.len()
        );
    }

    #[test]
    fn large_and_adversarial_inputs_parse_in_linear_time() {
        let many_keys = format!(
            "{{{}}}",
            (0..20_000)
                .map(|i| format!(r#""k{i}":{i}"#))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert_eq!(obj(&parse(&many_keys)).len(), 20_000);
        assert_within_budget(many_keys.as_bytes());
        let same_key = format!("{{{}}}", vec![r#""k":1"#; 20_000].join(","));
        assert_eq!(obj(&parse(&same_key)).len(), 1);
        assert_within_budget(same_key.as_bytes());
        let escapes = format!(r#"["{}"]"#, esc("00e9").repeat(50_000));
        assert_within_budget(escapes.as_bytes());
        let deep = format!(
            "[{}]",
            vec![format!("{}{}", "[".repeat(511), "]".repeat(511)); 50].join(",")
        );
        assert_within_budget(deep.as_bytes());
        let too_deep = "[".repeat(1 << 20);
        assert_within_budget(too_deep.as_bytes());
        let long_number = format!("[{}]", "9".repeat(1 << 20));
        assert_within_budget(long_number.as_bytes());
    }

    const SAMPLES: &[&str] = &[
        r#"{"t":"tf","e":"NSE","tk":"26000","lp":"24350.55","v":1234567,"ft":"1794282300"}"#,
        r#"{"stat":"Ok","values":[{"a":1.10,"b":[true,false,null],"c":{"d":"\u00e9\ud83d\ude00\n"}}]}"#,
        r#"[[[{"x":-0.5e-3}]],"\"\\\/",{"":""},[],{}]"#,
    ];

    proptest! {
        #[test]
        fn random_bytes_never_panic_or_stall(input in proptest::collection::vec(any::<u8>(), 0..2048)) {
            let _ = parse_json(&input);
            assert_within_budget(&input);
        }

        #[test]
        fn json_like_bytes_never_panic_or_stall(
            input in proptest::collection::vec(
                proptest::sample::select(b"{}[]\":,0123456789.eE+-truefalsnl\\u \n\xc3\xa9\xff".to_vec()),
                0..2048,
            )
        ) {
            let _ = parse_json(&input);
            assert_within_budget(&input);
        }

        #[test]
        fn truncated_and_mutated_samples_never_panic_or_stall(
            sample in proptest::sample::select(SAMPLES.to_vec()),
            cut in any::<proptest::sample::Index>(),
            at in any::<proptest::sample::Index>(),
            byte in any::<u8>(),
        ) {
            let bytes = sample.as_bytes();
            let truncated = &bytes[..cut.index(bytes.len() + 1)];
            let _ = parse_json(truncated);
            assert_within_budget(truncated);
            let mut mutated = bytes.to_vec();
            let i = at.index(mutated.len());
            mutated[i] = byte;
            let _ = parse_json(&mutated);
            assert_within_budget(&mutated);
        }
    }

    #[test]
    fn every_sample_parses() {
        for sample in SAMPLES {
            parse(sample);
        }
    }
}
