//! The REST request body (contract §3.2): `jData=` and compact JSON in the payload's own key order, written by hand
//! so every byte is the contract's.

use crate::core::decimal::plain_decimal;
use crate::error::Error;
use crate::payload::{Payload, Value};

/// Writes the request body of `p` into `out` (cleared first): `jData=` and compact JSON with the keys in the
/// payload's order at every depth, every value a JSON string (text, plain decimal text, a price's wire text, integer
/// digits, `Yes`/`No`) or a nested object or list. Strings use exactly the contract's escapes (`\"`, `\\`, `\b`, `\t`,
/// `\n`, `\f`, `\r`, other characters below U+0020 as `\u00xx` in lower-case hex; everything else, DEL, U+2028 and
/// U+2029 included, as itself in UTF-8, no HTML escaping), then `%` → `%25`, `&` → `%26`, `+` → `%2B`; nothing else.
///
/// A refused value (an invalid [`Price`](crate::Price), a key given twice in one object, nesting deeper than 100) is
/// a [`Error::RequestValidation`] naming the key path (`params.x`, `legs[0].prc`), never the value, and leaves `out`
/// empty: nothing can be sent.
pub(crate) fn encode_jdata(p: &Payload, out: &mut Vec<u8>) -> Result<(), Error> {
    out.clear();
    out.extend_from_slice(b"jData=");
    let mut path = Vec::new();
    // On a refusal `path` still holds the key path of the refused value.
    write_object(out, p, &mut path, 0).map_err(|(kind, msg)| {
        out.clear();
        path_error(&path, kind, msg)
    })
}

/// The `jData` object of a request body, as a server reads what [`encode_jdata`] writes (the offline broker's
/// decoder): the first `jData=` form field (fields split at `&`, which the encoder always escapes inside the JSON),
/// every `%XX` escape decoded (a `%` without two hex digits stays as it is; `+` is not a space), then the JSON read by
/// the SDK's own reader. `None` when there is no such field or it is not exactly one JSON object.
#[cfg(feature = "testing")]
pub(crate) fn decode_jdata(body: &[u8]) -> Option<crate::raw::RawObject> {
    let value = body
        .split(|&b| b == b'&')
        .find_map(|part| part.strip_prefix(b"jData="))?;
    match crate::core::json::parse_json(&percent_decode(value)) {
        Ok(crate::raw::RawValue::Object(o)) => Some(o),
        _ => None,
    }
}

/// `bytes` with every `%XX` (two hex digits, either case) replaced by its byte.
#[cfg(feature = "testing")]
fn percent_decode(bytes: &[u8]) -> Vec<u8> {
    fn digit(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut rest = bytes;
    while let Some((&b, tail)) = rest.split_first() {
        if let (b'%', [hi, lo, after @ ..]) = (b, tail) {
            if let (Some(hi), Some(lo)) = (digit(*hi), digit(*lo)) {
                out.push(hi << 4 | lo);
                rest = after;
                continue;
            }
        }
        out.push(b);
        rest = tail;
    }
    out
}

/// The deepest nesting of objects and lists a request value may have (the payload itself is level 0).
const MAX_DEPTH: usize = 100;

/// One step of a key path: a wire key or a list index.
enum Step<'a> {
    Key(&'a str),
    Index(usize),
}

/// The error type and reason of a refused value (the reason never holds the value).
type Refusal = (&'static str, &'static str);

const TOO_DEEP: Refusal = ("value_error", "nested too deeply");

fn write_object<'a>(
    out: &mut Vec<u8>,
    p: &'a Payload,
    path: &mut Vec<Step<'a>>,
    depth: usize,
) -> Result<(), Refusal> {
    if depth > MAX_DEPTH {
        return Err(TOO_DEEP);
    }
    out.push(b'{');
    for (i, (key, value)) in p.iter().enumerate() {
        path.push(Step::Key(key));
        if p.iter().take(i).any(|(k, _)| k == key) {
            return Err(("value_error", "the key appears more than once"));
        }
        if i > 0 {
            out.push(b',');
        }
        write_string(out, key);
        out.push(b':');
        write_value(out, value, path, depth + 1)?;
        path.pop();
    }
    out.push(b'}');
    Ok(())
}

fn write_value<'a>(
    out: &mut Vec<u8>,
    v: &'a Value,
    path: &mut Vec<Step<'a>>,
    depth: usize,
) -> Result<(), Refusal> {
    match v {
        Value::Text(s) => write_string(out, s),
        Value::Decimal(d) => write_string(out, &plain_decimal(d)),
        Value::Price(p) => write_string(out, &p.checked_text()?),
        Value::Int(n) => write_string(out, &n.to_string()),
        Value::UInt(n) => write_string(out, &n.to_string()),
        Value::Bool(b) => write_string(out, if *b { "Yes" } else { "No" }),
        Value::Object(p) => write_object(out, p, path, depth)?,
        Value::List(items) => {
            if depth > MAX_DEPTH {
                return Err(TOO_DEEP);
            }
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                path.push(Step::Index(i));
                write_value(out, item, path, depth + 1)?;
                path.pop();
            }
            out.push(b']');
        }
    }
    Ok(())
}

/// Writes `s` as a JSON string with the contract's escapes, `%` `&` `+` already replaced: the replacements act on
/// the whole JSON text, but only strings can hold these characters, and one pass over each byte is the same as
/// replacing `%` first, then `&` and `+`.
fn write_string(out: &mut Vec<u8>, s: &str) {
    out.push(b'"');
    for &c in s.as_bytes() {
        match c {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            0x08 => out.extend_from_slice(b"\\b"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b'\n' => out.extend_from_slice(b"\\n"),
            0x0c => out.extend_from_slice(b"\\f"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'%' => out.extend_from_slice(b"%25"),
            b'&' => out.extend_from_slice(b"%26"),
            b'+' => out.extend_from_slice(b"%2B"),
            0x00..=0x1f => {
                out.extend_from_slice(&[b'\\', b'u', b'0', b'0', hex(c >> 4), hex(c & 0xf)])
            }
            // ASCII, DEL, or a byte of a UTF-8 sequence (written as itself).
            _ => out.push(c),
        }
    }
    out.push(b'"');
}

/// The lower-case hex digit of `n` (below 16).
fn hex(n: u8) -> u8 {
    if n < 10 { b'0' + n } else { b'a' + (n - 10) }
}

/// The `RequestValidation` error of a refused value at `path`: the message names the path as text (`legs[0].prc`),
/// `loc` holds its parts (`["legs", "0", "prc"]`). Never the value.
fn path_error(path: &[Step<'_>], kind: &str, msg: &str) -> Error {
    let mut display = String::new();
    let mut loc = Vec::with_capacity(path.len());
    for step in path {
        match step {
            Step::Key(key) => {
                if !display.is_empty() {
                    display.push('.');
                }
                display.push_str(key);
                loc.push((*key).to_owned());
            }
            Step::Index(i) => {
                display.push_str(&format!("[{i}]"));
                loc.push(i.to_string());
            }
        }
    }
    let mut err = Error::validation(&display, kind, msg);
    if let Error::RequestValidation(rve) = &mut err {
        for entry in &mut rve.errors {
            entry.loc.clone_from(&loc);
        }
    }
    err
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

    fn body(p: &Payload) -> String {
        let mut out = Vec::new();
        encode_jdata(p, &mut out).unwrap_or_else(|e| panic!("{e:?}"));
        String::from_utf8(out).unwrap()
    }

    fn refusal(p: &Payload) -> (Vec<String>, String, String) {
        let mut out = b"left over".to_vec();
        let err = encode_jdata(p, &mut out).unwrap_err();
        assert!(out.is_empty(), "the buffer holds {out:?} after a refusal");
        let Error::RequestValidation(rve) = &err else {
            panic!("{err:?}, want RequestValidation");
        };
        assert_eq!(rve.errors.len(), 1);
        (
            rve.errors[0].loc.clone(),
            rve.errors[0].kind.clone(),
            format!("{err} {err:?}"),
        )
    }

    #[test]
    fn every_control_character_and_special_is_escaped_exactly() {
        let mut text = String::new();
        for c in 0_u8..0x20 {
            text.push(char::from(c));
        }
        text.push_str("\"\\\u{7f}\u{2028}\u{2029}<>'%&+=?# /é😀");
        let got = body(&Payload::new().with("k", text));
        let want = concat!(
            r#"jData={"k":""#,
            r"\u0000\u0001\u0002\u0003\u0004\u0005\u0006\u0007\b\t\n\u000b\f\r\u000e\u000f",
            r"\u0010\u0011\u0012\u0013\u0014\u0015\u0016\u0017\u0018\u0019\u001a\u001b\u001c\u001d\u001e\u001f",
            "\\\"\\\\\u{7f}\u{2028}\u{2029}<>'%25%26%2B=?# /é😀",
            r#""}"#
        );
        assert_eq!(got, want);
    }

    #[test]
    fn keys_are_escaped_and_encoded_too() {
        let got = body(&Payload::new().with("a&b+\"c%\n", "v"));
        assert_eq!(got, r#"jData={"a%26b%2B\"c%25\n":"v"}"#);
    }

    #[test]
    fn values_become_wire_strings() {
        let p = Payload::new()
            .with("flag", true)
            .with("off", false)
            .with("count", 5)
            .with("neg", -7_i64)
            .with("d", Decimal::new(10110, 2))
            .with("prc", Price::from(Decimal::new(-50, 3)))
            .with("txt", Price::text("+1e2"))
            .with("f", Price::from_f64(0.5))
            .with("list", vec![Value::from(1_u8), Value::from("x")])
            .with("obj", Payload::new().with("z", "1").with("a", "2"));
        assert_eq!(
            body(&p),
            r#"jData={"flag":"Yes","off":"No","count":"5","neg":"-7","d":"101.10","prc":"-0.050","txt":"100","f":"0.5","list":["1","x"],"obj":{"z":"1","a":"2"}}"#
        );
    }

    #[test]
    fn the_buffer_is_cleared_before_writing() {
        let mut out = b"jData={old}".to_vec();
        encode_jdata(&Payload::new().with("a", "1"), &mut out).unwrap();
        assert_eq!(out, br#"jData={"a":"1"}"#);
    }

    #[test]
    fn an_invalid_price_is_refused_on_its_key_path() {
        let (loc, kind, shown) = refusal(&Payload::new().with("prc", Price::text("abc")));
        assert_eq!(
            (loc, kind.as_str()),
            (vec!["prc".to_owned()], "decimal_parsing")
        );
        assert!(!shown.contains("abc"), "{shown}");

        let legs = vec![Value::from(
            Payload::new()
                .with("qty", 1)
                .with("prc", Price::from_f64(f64::NAN)),
        )];
        let (loc, kind, shown) =
            refusal(&Payload::new().with("uid", "SECRETUID").with("legs", legs));
        assert_eq!(loc, ["legs", "0", "prc"]);
        assert_eq!(kind, "finite_number");
        assert!(shown.contains("legs[0].prc"), "{shown}");
        assert!(!shown.contains("SECRETUID"), "{shown}");

        let nested = Payload::new().with("params", Payload::new().with("x", Price::text("1_0")));
        let (loc, _, shown) = refusal(&nested);
        assert_eq!(loc, ["params", "x"]);
        assert!(shown.contains("params.x"), "{shown}");
    }

    #[test]
    fn a_key_given_twice_is_refused() {
        let (loc, kind, shown) =
            refusal(&Payload::new().with("uid", "A1B2C3").with("uid", "D4E5F6"));
        assert_eq!(
            (loc, kind.as_str()),
            (vec!["uid".to_owned()], "value_error")
        );
        assert!(
            !shown.contains("A1B2C3") && !shown.contains("D4E5F6"),
            "{shown}"
        );

        let nested = Payload::new().with("o", Payload::new().with("k", "1").with("k", "2"));
        assert_eq!(refusal(&nested).0, ["o", "k"]);
        // The same key in different objects is fine.
        assert_eq!(
            body(
                &Payload::new()
                    .with("k", "1")
                    .with("o", Payload::new().with("k", "2"))
            ),
            r#"jData={"k":"1","o":{"k":"2"}}"#
        );
    }

    fn nested_lists(depth: usize) -> Value {
        let mut v = Value::from("x");
        for _ in 0..depth {
            v = Value::from(vec![v]);
        }
        v
    }

    #[test]
    fn nesting_is_limited_to_one_hundred_levels() {
        // The payload is level 0; a value nested in 100 lists is at level 100 and still written.
        let ok = body(&Payload::new().with("deep", nested_lists(100)));
        assert_eq!(ok.matches('[').count(), 100);
        let (loc, kind, _) = refusal(&Payload::new().with("deep", nested_lists(101)));
        assert_eq!(kind, "value_error");
        assert_eq!(loc.len(), 101, "{loc:?}");
        assert_eq!(loc[0], "deep");
    }

    #[test]
    fn an_empty_payload_is_an_empty_object() {
        assert_eq!(body(&Payload::new()), "jData={}");
    }
}
