//! Secret redaction and server-text cleaning (contract §13; as Python 2.3.0: any key case).
//!
//! One key list serves every form. A mapping key matches in any letter case with every `_` and `-` ignored
//! (`secretKey`, `SECRET-KEY`, `secret_key`). In text a key matches in any letter case with at most one `_` or
//! `-` between two letters, as the reference's patterns do. The text patterns, applied in this order:
//! - `Bearer <token>` (any case, Unicode white space between) becomes `Bearer ***`;
//! - a quoted secret key, its colon and its value: a quoted value up to its closing quote (backslash escapes
//!   skipped; to the end of the text when it never closes) keeps its quotes around `***`, a bare value (up to
//!   `,`, `}`, `]`, a quote or white space) becomes `***`;
//! - a `key=value` pair after a word boundary, the value up to `&` or white space, becomes `key=***`.
//!
//! The patterns are scanned by hand (no regular-expression engine at run time); text without a secret comes
//! back borrowed, not copied.

use std::borrow::Cow;

use crate::core::json::parse_json;
use crate::raw::{RawObject, RawValue};

/// What replaces a secret value.
pub(crate) const MASK: &str = "***";

/// The most characters (code points) an error body keeps, after redaction.
pub(crate) const BODY_LIMIT: usize = 2000;

/// The most characters of a server `emsg` shown in a failure message (then `…`).
pub(crate) const EMSG_LIMIT: usize = 2000;

/// The secret keys of contract §13 (plus `refreshtoken`, Python 2.3.0), normalised: lower case, no `_` or `-`.
const SENSITIVE_KEYS: [&str; 9] = [
    "authorization",
    "accesstoken",
    "susertoken",
    "refreshtoken",
    "checksum",
    "code",
    "secretkey",
    "appkey",
    "password",
];

/// True when `key` names a secret: in any letter case, with every `_` and `-` ignored.
pub(crate) fn is_sensitive_key(key: &str) -> bool {
    let letters = key.chars().filter(|c| *c != '_' && *c != '-');
    SENSITIVE_KEYS.iter().any(|name| {
        let mut it = letters.clone();
        name.bytes()
            .all(|letter| it.next().is_some_and(|c| letter_matches(c, letter)))
            && it.next().is_none()
    })
}

/// `text` with every secret replaced by `***` (the patterns of the module documentation). Text without a
/// secret is returned borrowed.
pub(crate) fn redact(text: &str) -> Cow<'_, str> {
    let out = replace_all(text, bearer_at);
    let out = then_replace(out, json_pair_at);
    then_replace(out, pair_at)
}

/// A copy of `o`, keys in their order, in which the value of every secret key at any depth is `"***"` and every
/// text value is redacted; numbers keep their exact text. The input is not changed.
pub(crate) fn redact_object(o: &RawObject) -> RawObject {
    let mut out = RawObject::new();
    for (key, value) in o.iter() {
        let value = if is_sensitive_key(key) {
            RawValue::String(MASK.to_owned())
        } else {
            redact_value(value)
        };
        out.insert(key.to_owned(), value);
    }
    out
}

/// [`redact_object`] for any JSON value.
pub(crate) fn redact_value(value: &RawValue) -> RawValue {
    match value {
        RawValue::String(s) => RawValue::String(redact(s).into_owned()),
        RawValue::Array(items) => RawValue::Array(items.iter().map(redact_value).collect()),
        RawValue::Object(o) => RawValue::Object(redact_object(o)),
        other => other.clone(),
    }
}

/// The text of an error body: JSON redacted by key and value (every string value also cleaned, as
/// [`redact_clean`]) and written back compact (numbers in their exact text), any other text redacted and cleaned
/// ([`redact_clean`]: control characters become spaces); then cut to its first `limit` characters (code points;
/// never inside one). The cut comes after the redaction, so it never keeps part of a secret.
pub(crate) fn redact_body(text: &str, limit: usize) -> String {
    let mut out = match parse_json(text.as_bytes()) {
        Ok(value) => redact_clean_value(&value).to_json_string(),
        Err(_) => redact_clean(text).into_owned(),
    };
    if let Some((at, _)) = out.char_indices().nth(limit) {
        out.truncate(at);
    }
    out
}

/// Server text made safe to show (it does not mask secrets: [`redact`] does). Every C0 and C1 control
/// character, DEL and bidi control (U+0000–U+001F, U+007F–U+009F, U+202A–U+202E, U+2066–U+2069) becomes a
/// space; then text longer than `limit` characters (code points) becomes its first `limit` characters plus
/// `…`. Nothing is trimmed or collapsed.
pub(crate) fn clean_server_text(text: &str, limit: Option<usize>) -> Cow<'_, str> {
    let clean = if text.chars().any(is_control) {
        Cow::Owned(
            text.chars()
                .map(|c| if is_control(c) { ' ' } else { c })
                .collect(),
        )
    } else {
        Cow::Borrowed(text)
    };
    let cut_at = limit.and_then(|n| clean.char_indices().nth(n).map(|(at, _)| at));
    match cut_at {
        Some(at) => {
            let mut out = clean.get(..at).unwrap_or_default().to_owned();
            out.push('…');
            Cow::Owned(out)
        }
        None => clean,
    }
}

/// Redact, clean, redact again, then clean and cut to `limit` (Python's `redact_and_clean`). The second pass
/// catches a secret that only reads as one once a control character became a space (`Bearer<ESC>token`); the
/// cut comes last, so it never keeps part of a secret.
pub(crate) fn redact_and_clean(text: &str, limit: Option<usize>) -> String {
    let once = redact(text);
    let cleaned = clean_server_text(&once, None);
    let twice = redact(&cleaned);
    clean_server_text(&twice, limit).into_owned()
}

/// Text made safe to show anywhere: [`redact_and_clean`] without a cut. Text without a control character is only
/// redacted (cleaning would change nothing and redaction is idempotent), so it stays borrowed when it also holds no
/// secret.
pub(crate) fn redact_clean(text: &str) -> Cow<'_, str> {
    if text.chars().any(is_control) {
        Cow::Owned(redact_and_clean(text, None))
    } else {
        redact(text)
    }
}

/// A copy of `o` for display: secret keys masked as [`redact_object`] does, and every string value and key passed
/// through [`redact_clean`], so no control character, bidi control or control-split secret survives.
pub(crate) fn redact_clean_object(o: &RawObject) -> RawObject {
    let mut out = RawObject::new();
    for (key, value) in o.iter() {
        let value = if is_sensitive_key(key) {
            RawValue::String(MASK.to_owned())
        } else {
            redact_clean_value(value)
        };
        out.insert(redact_clean(key).into_owned(), value);
    }
    out
}

/// [`redact_clean_object`] for any JSON value.
fn redact_clean_value(value: &RawValue) -> RawValue {
    match value {
        RawValue::String(s) => RawValue::String(redact_clean(s).into_owned()),
        RawValue::Array(items) => RawValue::Array(items.iter().map(redact_clean_value).collect()),
        RawValue::Object(o) => RawValue::Object(redact_clean_object(o)),
        other => other.clone(),
    }
}

fn is_control(c: char) -> bool {
    matches!(c, '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// The white space of the reference's patterns (Python's `\s`: Unicode white space plus U+001C–U+001F).
fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// A word character for a word boundary (Python's `\w`).
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whether `c` matches the lower-case ASCII `letter` ignoring case, with the non-ASCII letters Python's
/// case-insensitive matching also takes for an ASCII one (Kelvin sign, long s, dotted and dotless i).
fn letter_matches(c: char, letter: u8) -> bool {
    if c.is_ascii() {
        return c.eq_ignore_ascii_case(&char::from(letter));
    }
    match c {
        '\u{212a}' => letter == b'k',
        '\u{17f}' => letter == b's',
        '\u{130}' | '\u{131}' => letter == b'i',
        _ => false,
    }
}

fn char_at(text: &str, at: usize) -> Option<char> {
    text.get(at..)?.chars().next()
}

/// The first position at or after `from` whose character fails `keep` (or the end of the text).
fn skip(text: &str, from: usize, keep: impl Fn(char) -> bool) -> usize {
    text.get(from..)
        .and_then(|rest| rest.char_indices().find(|&(_, c)| !keep(c)))
        .map_or(text.len(), |(i, _)| from + i)
}

/// The end of the secret key that starts at `at`, if one does: its letters in any case, at most one `_` or `-`
/// between two of them.
fn match_key(text: &str, at: usize) -> Option<usize> {
    SENSITIVE_KEYS
        .iter()
        .find_map(|name| match_one_key(text, at, name))
}

fn match_one_key(text: &str, at: usize, name: &str) -> Option<usize> {
    let mut pos = at;
    for (n, letter) in name.bytes().enumerate() {
        let mut c = char_at(text, pos)?;
        if n > 0 && (c == '_' || c == '-') {
            pos += 1;
            c = char_at(text, pos)?;
        }
        if !letter_matches(c, letter) {
            return None;
        }
        pos += c.len_utf8();
    }
    Some(pos)
}

/// A pattern tried at one position: the end of its match and the replacement text.
type Matcher = fn(&str, usize) -> Option<(usize, String)>;

/// `text` with every match of `try_at`, scanned left to right without overlaps, replaced.
fn replace_all(text: &str, try_at: Matcher) -> Cow<'_, str> {
    let mut out: Option<String> = None;
    let (mut copied, mut at) = (0, 0);
    while at < text.len() {
        if let Some((end, replacement)) = try_at(text, at) {
            let o = out.get_or_insert_with(|| String::with_capacity(text.len()));
            o.push_str(text.get(copied..at).unwrap_or_default());
            o.push_str(&replacement);
            copied = end;
            at = end.max(at + 1);
            continue;
        }
        at += char_at(text, at).map_or(1, char::len_utf8);
    }
    match out {
        None => Cow::Borrowed(text),
        Some(mut o) => {
            o.push_str(text.get(copied..).unwrap_or_default());
            Cow::Owned(o)
        }
    }
}

/// [`replace_all`] on the result of an earlier pass, keeping it borrowed while nothing changes.
fn then_replace(text: Cow<'_, str>, try_at: Matcher) -> Cow<'_, str> {
    match text {
        Cow::Borrowed(t) => replace_all(t, try_at),
        Cow::Owned(s) => {
            let changed = match replace_all(&s, try_at) {
                Cow::Owned(n) => Some(n),
                Cow::Borrowed(_) => None,
            };
            Cow::Owned(changed.unwrap_or(s))
        }
    }
}

/// `Bearer`, white space, then a token.
fn bearer_at(text: &str, at: usize) -> Option<(usize, String)> {
    const WORD: &str = "bearer";
    if !text.get(at..at + WORD.len())?.eq_ignore_ascii_case(WORD) {
        return None;
    }
    let token = skip(text, at + WORD.len(), is_space);
    if token == at + WORD.len() {
        return None;
    }
    let end = skip(text, token, |c| !is_space(c));
    (end > token).then(|| (end, format!("Bearer {MASK}")))
}

/// A quoted secret key, its colon and its value.
fn json_pair_at(text: &str, at: usize) -> Option<(usize, String)> {
    let quote = char_at(text, at).filter(|c| matches!(c, '"' | '\''))?;
    let key_end = match_key(text, at + 1)?;
    if char_at(text, key_end)? != quote {
        return None;
    }
    let colon = skip(text, key_end + 1, is_space);
    if char_at(text, colon)? != ':' {
        return None;
    }
    let value = skip(text, colon + 1, is_space);
    let pre = text.get(at..value)?;
    let first = char_at(text, value)?;
    if matches!(first, '"' | '\'') {
        return Some(match closing_quote(text, value, first) {
            Some(close) => (close + 1, format!("{pre}{first}{MASK}{first}")),
            None => (text.len(), format!("{pre}{first}{MASK}")),
        });
    }
    let end = skip(text, value, |c| {
        !matches!(c, ',' | '}' | ']' | '"' | '\'') && !is_space(c)
    });
    (end > value).then(|| (end, format!("{pre}{MASK}")))
}

/// The position of the quote that closes the one at `open`, backslash escapes skipped.
fn closing_quote(text: &str, open: usize, quote: char) -> Option<usize> {
    let start = open + quote.len_utf8();
    let mut chars = text.get(start..)?.char_indices();
    while let Some((i, c)) = chars.next() {
        if c == '\\' {
            chars.next();
        } else if c == quote {
            return Some(start + i);
        }
    }
    None
}

/// A secret `key=value` pair after a word boundary.
fn pair_at(text: &str, at: usize) -> Option<(usize, String)> {
    let key_end = match_key(text, at)?;
    if char_at(text, key_end)? != '=' {
        return None;
    }
    if text.get(..at)?.chars().next_back().is_some_and(is_word) {
        return None;
    }
    let end = skip(text, key_end + 1, |c| c != '&' && !is_space(c));
    Some((end, format!("{}={MASK}", text.get(at..key_end)?)))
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
    use crate::core::json::parse_json;

    /// Synthetic values only.
    const CASES: &[(&str, &str, &str)] = &[
        // (name, input, expected)
        (
            "authorization_header",
            "Authorization: Bearer eyJhbGciOi.payload.sig",
            "Authorization: Bearer ***",
        ),
        (
            "bearer_any_case_after_a_tab",
            "header bearer\tabc123 end",
            "header Bearer *** end",
        ),
        (
            "bearer_after_a_no_break_space",
            "Bearer\u{a0}abc123",
            "Bearer ***",
        ),
        (
            "bearer_after_a_unit_separator",
            "Bearer\u{1f}abc123",
            "Bearer ***",
        ),
        (
            "token_in_the_jdata_body",
            r#"jData={"uid":"AB1","susertoken":"abc123"}"#,
            r#"jData={"uid":"AB1","susertoken":"***"}"#,
        ),
        (
            "jkey_is_not_a_secret_key_but_the_token_in_jdata_is",
            r#"jKey=x&jData={"susertoken":"abc123"}"#,
            r#"jKey=x&jData={"susertoken":"***"}"#,
        ),
        (
            "key_in_upper_case_with_spaces",
            r#"{"SUSERTOKEN" : "abc123"}"#,
            r#"{"SUSERTOKEN" : "***"}"#,
        ),
        (
            "single_quoted_key",
            "{'access_token': 'abc123', 'x': 1}",
            "{'access_token': '***', 'x': 1}",
        ),
        (
            "key_value_pair",
            "susertoken=abc123&uid=AB1",
            "susertoken=***&uid=AB1",
        ),
        (
            "checksum_and_code_in_json",
            r#"{"checksum":"9f86d081884c7d65","code":"c1"}"#,
            r#"{"checksum":"***","code":"***"}"#,
        ),
        ("checksum_pair", "checksum=9f86d081884c7d65", "checksum=***"),
        (
            "auth_code_in_a_request_line",
            "GET /callback?code=AUTH123&state=s1 HTTP/1.1",
            "GET /callback?code=***&state=s1 HTTP/1.1",
        ),
        (
            "auth_code_in_upper_case",
            "https://example.test/cb?state=s1&CODE=AUTH123",
            "https://example.test/cb?state=s1&CODE=***",
        ),
        (
            "secret_key_and_app_key_pairs",
            "secret_key=S3cr3tValue app_key=K1",
            "secret_key=*** app_key=***",
        ),
        (
            "secret_key_in_json",
            r#"{"secret_key": "S3cr3tValue"}"#,
            r#"{"secret_key": "***"}"#,
        ),
        (
            "other_keys_of_the_list",
            r#"{"refresh_token":"r1","accessToken":"a1","password":"p1"}"#,
            r#"{"refresh_token":"***","accessToken":"***","password":"***"}"#,
        ),
        (
            "authorization_pair",
            "authorization=abc",
            "authorization=***",
        ),
        // As Python 2.3.0: any letter case, with or without `_` or `-`.
        (
            "camel_case_keys_in_json",
            r#"{"secretKey":"s1","appKey":"k1","refreshToken":"r1","accessToken":"a1"}"#,
            r#"{"secretKey":"***","appKey":"***","refreshToken":"***","accessToken":"***"}"#,
        ),
        (
            "kebab_and_upper_keys_in_pairs",
            "SECRET-KEY=s1 App-Key=k1 REFRESH_TOKEN=r1 Sec_Ret_Key=s2",
            "SECRET-KEY=*** App-Key=*** REFRESH_TOKEN=*** Sec_Ret_Key=***",
        ),
        (
            "number_value",
            r#"{"code": 12345, "x": 1}"#,
            r#"{"code": ***, "x": 1}"#,
        ),
        (
            "escaped_quote_in_the_value",
            r#"{"password": "it's \"quoted\"", "x": 1}"#,
            r#"{"password": "***", "x": 1}"#,
        ),
        (
            "missing_closing_quote",
            r#"{"susertoken": "abc123"#,
            r#"{"susertoken": "***"#,
        ),
        (
            "key_at_the_end_without_a_value",
            r#"{"code":"#,
            r#"{"code":"#,
        ),
        (
            "key_without_a_value_then_a_secret",
            r#"{"code": , "password":"p1"}"#,
            r#"{"code": , "password":"***"}"#,
        ),
        (
            "order_log_line_unchanged",
            "PlaceOrder accepted order_id=26113000000123 in 41 ms",
            "PlaceOrder accepted order_id=26113000000123 in 41 ms",
        ),
        (
            "gtt_log_line_unchanged",
            "PlaceGTTOrder accepted al_id=26111200000010 in 41 ms",
            "PlaceGTTOrder accepted al_id=26111200000010 in 41 ms",
        ),
        (
            "reply_without_secrets_unchanged",
            r#"{"stat":"Ok","norenordno":"26113000000123","prc":"101.10"}"#,
            r#"{"stat":"Ok","norenordno":"26113000000123","prc":"101.10"}"#,
        ),
        (
            "words_containing_code_unchanged",
            "zipcode=560001 decode=1 barcode: x codes=1",
            "zipcode=560001 decode=1 barcode: x codes=1",
        ),
        (
            "near_miss_keys_unchanged",
            r#"{"secret":"s","codes":"c","user_id":"u","token":"t","jKey":"j"} secret=s user_id=u"#,
            r#"{"secret":"s","codes":"c","user_id":"u","token":"t","jKey":"j"} secret=s user_id=u"#,
        ),
        (
            "two_separators_are_not_a_key_in_text",
            "secret__key=s1",
            "secret__key=s1",
        ),
        ("bearer_alone_unchanged", "Bearer", "Bearer"),
        ("empty_text_unchanged", "", ""),
        (
            "secret_words_in_prose_unchanged",
            "the code is in the docs; checksum mismatch",
            "the code is in the docs; checksum mismatch",
        ),
        (
            "non_ascii_text_kept",
            "क्रम अस्वीकृत: code=AUTH१२ é",
            "क्रम अस्वीकृत: code=*** é",
        ),
    ];

    #[test]
    fn every_section_13_case_is_masked_and_other_text_unchanged() {
        let mut failures = Vec::new();
        for (name, input, expected) in CASES {
            let got = redact(input);
            if got != *expected {
                failures.push(format!(
                    "{name}: redact({input:?}) = {got:?}, want {expected:?}"
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn text_without_secrets_is_borrowed_not_copied() {
        let text = "PlaceOrder accepted order_id=26113000000123 in 41 ms";
        assert!(matches!(redact(text), Cow::Borrowed(t) if t == text));
    }

    #[test]
    fn the_key_list_is_the_contract_list_in_any_case_and_spelling() {
        for key in [
            "authorization",
            "access_token",
            "accesstoken",
            "susertoken",
            "refresh_token",
            "checksum",
            "code",
            "secret_key",
            "app_key",
            "password",
            "AUTHORIZATION",
            "accessToken",
            "SuserToken",
            "refreshToken",
            "CheckSum",
            "CODE",
            "secretKey",
            "SECRET-KEY",
            "secret__key",
            "appKey",
            "Pass_Word",
        ] {
            assert!(is_sensitive_key(key), "{key} is not redacted");
        }
        for key in [
            "jKey",
            "uid",
            "token",
            "norenordno",
            "secret",
            "codes",
            "user_id",
            "",
            "_",
        ] {
            assert!(!is_sensitive_key(key), "{key} is redacted");
        }
    }

    fn object(json: &str) -> RawObject {
        match parse_json(json.as_bytes()).unwrap() {
            RawValue::Object(o) => o,
            other => panic!("not an object: {other:?}"),
        }
    }

    #[test]
    fn redact_object_masks_secret_keys_at_any_depth_and_text_values() {
        let o = object(concat!(
            r#"{"susertoken":null,"nested":{"Password":"p1","note":"Bearer abc"},"#,
            r#""list":["code=abc",{"checksum":"c1"},5],"num":101.10,"ok":true,"secretKey":{"a":1}}"#
        ));
        let before = o.to_json_string();
        let out = redact_object(&o);
        assert_eq!(
            out.to_json_string(),
            concat!(
                r#"{"susertoken":"***","nested":{"Password":"***","note":"Bearer ***"},"#,
                r#""list":["code=***",{"checksum":"***"},5],"num":101.10,"ok":true,"secretKey":"***"}"#
            )
        );
        assert_eq!(o.to_json_string(), before, "the input was changed");
        assert_eq!(out.keys().collect::<Vec<_>>(), o.keys().collect::<Vec<_>>());
    }

    #[test]
    fn redact_body_redacts_json_by_key_and_text_by_pattern_then_cuts() {
        assert_eq!(
            redact_body(
                r#"{"stat":"Not_Ok","susertoken":{"x":"y"},"n":1.10}"#,
                BODY_LIMIT
            ),
            r#"{"stat":"Not_Ok","susertoken":"***","n":1.10}"#
        );
        assert_eq!(
            redact_body(r#"[{"code":"c1"},"Bearer abc"]"#, BODY_LIMIT),
            r#"[{"code":"***"},"Bearer ***"]"#
        );
        assert_eq!(
            redact_body("<html>susertoken=abc </html>", BODY_LIMIT),
            "<html>susertoken=*** </html>"
        );
        // Cut by characters (code points), never inside one, and after the redaction.
        let long = "é".repeat(BODY_LIMIT + 10);
        let cut = redact_body(&long, BODY_LIMIT);
        assert_eq!(cut.chars().count(), BODY_LIMIT);
        assert_eq!(redact_body("susertoken=abcdefgh", 15), "susertoken=***");
        assert_eq!(redact_body("abcdef", 500), "abcdef");
        assert_eq!(redact_body("abcdef", 3), "abc");
    }

    #[test]
    fn clean_server_text_turns_controls_and_bidi_into_spaces_and_cuts_with_an_ellipsis() {
        for c in [
            '\u{0}', '\u{1f}', '\u{7f}', '\u{9f}', '\u{202a}', '\u{202e}', '\u{2066}', '\u{2069}',
            '\n', '\r', '\u{1b}',
        ] {
            let text = format!("a{c}b");
            assert_eq!(
                clean_server_text(&text, None),
                "a b",
                "U+{:04X}",
                u32::from(c)
            );
        }
        for c in [
            ' ', '\u{20}', '\u{a0}', '\u{202f}', '\u{2065}', '\u{206a}', 'é', '😀',
        ] {
            let text = format!("a{c}b");
            assert_eq!(
                clean_server_text(&text, None),
                text,
                "U+{:04X}",
                u32::from(c)
            );
        }
        assert!(matches!(
            clean_server_text("plain", None),
            Cow::Borrowed("plain")
        ));
        assert_eq!(clean_server_text("abcdef", Some(6)), "abcdef");
        assert_eq!(clean_server_text("abcdefg", Some(6)), "abcdef…");
        assert_eq!(clean_server_text("😀😀😀", Some(2)), "😀😀…");
        let long = "x".repeat(EMSG_LIMIT + 1);
        assert_eq!(
            clean_server_text(&long, Some(EMSG_LIMIT)).chars().count(),
            EMSG_LIMIT + 1
        );
        // Nothing is trimmed or collapsed.
        assert_eq!(clean_server_text("  a\n\nb  ", None), "  a  b  ");
    }

    #[test]
    fn redact_clean_is_borrowed_without_controls_or_secrets_and_cleans_then_redacts_otherwise() {
        assert!(matches!(
            redact_clean("plain text"),
            Cow::Borrowed("plain text")
        ));
        assert_eq!(redact_clean("code=abc"), "code=***");
        assert_eq!(redact_clean("Bearer\u{1b}abc123 end"), "Bearer *** end");
        assert_eq!(redact_clean("a\nb\u{202e}c\u{9b}d\u{7f}"), "a b c d ");
    }

    #[test]
    fn redact_clean_object_masks_keys_and_cleans_every_string_and_key() {
        let o = object(concat!(
            r#"{"emsg":"Bearer\u001babc123 x","nested":[{"note":"a\u202eb"}],"#,
            r#""password":"p","n":1.10,"k\u009b":"v"}"#
        ));
        let out = redact_clean_object(&o).to_json_string();
        assert_eq!(
            out,
            r#"{"emsg":"Bearer *** x","nested":[{"note":"a b"}],"password":"***","n":1.10,"k ":"v"}"#
        );
    }

    #[test]
    fn redact_body_cleans_text_and_json_string_values() {
        assert_eq!(
            redact_body(r#"{"emsg":"Bearer\u001babc123 x"}"#, BODY_LIMIT),
            r#"{"emsg":"Bearer *** x"}"#
        );
        assert_eq!(
            redact_body("<p>Bearer\u{1b}abc123</p>\n", BODY_LIMIT),
            "<p>Bearer *** "
        );
    }

    #[test]
    fn redact_and_clean_catches_a_secret_split_by_a_control_character() {
        assert_eq!(
            redact_and_clean("Bearer\u{1b}abc123 rest", None),
            "Bearer *** rest"
        );
        assert_eq!(
            redact_and_clean("bad\ntoken susertoken=abc", Some(EMSG_LIMIT)),
            "bad token susertoken=***"
        );
        // The cut comes last, so it never keeps part of a secret.
        assert_eq!(redact_and_clean("code=SECRETVALUE", Some(8)), "code=***");
        assert_eq!(redact_and_clean("code=SECRETVALUE", Some(6)), "code=*…");
    }
}
