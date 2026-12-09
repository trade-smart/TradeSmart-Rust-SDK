//! The response field types of contract §7.1. Each converter takes a [`RawValue`] and returns the typed value,
//! `None` for an absent or blank value, or a [`FieldParse`] that never holds the value. No wire number passes
//! through binary floating point.

use std::collections::HashSet;
use std::fmt;
use std::sync::{Mutex, PoisonError};

use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use rust_decimal::Decimal;

use crate::core::decimal::parse_decimal_text;
use crate::raw::RawValue;
use crate::time_input::IST;

/// A wire value that does not fit its field type. The reason names the type, never the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FieldParse {
    reason: &'static str,
}

impl fmt::Display for FieldParse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid {}", self.reason)
    }
}

impl std::error::Error for FieldParse {}

/// Epoch seconds of 0001-01-01T00:00:00Z and 9999-12-31T23:59:59Z (the range of Python's `datetime`).
const MIN_EPOCH_SECONDS: i64 = -62_135_596_800;
const MAX_EPOCH_SECONDS: i64 = 253_402_300_799;

/// Whitespace as Python's `str.strip()` sees it: Unicode white space plus U+001C-U+001F.
fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `s` without leading and trailing whitespace, as Python's `str.strip()`.
pub(crate) fn py_strip(s: &str) -> &str {
    s.trim_matches(is_py_space)
}

/// A scalar wire value as the field converters see it: a tree value ([`RawValue`]) or a value read straight from
/// a frame's tokens. Booleans, arrays and objects are `Other`: no field type accepts them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FieldValue<'v> {
    /// JSON `null`.
    Null,
    /// A JSON string.
    Str(&'v str),
    /// A JSON number, as its exact source text.
    Num(&'v str),
    /// A boolean, an array or an object.
    Other,
}

impl<'v> From<&'v RawValue> for FieldValue<'v> {
    fn from(v: &'v RawValue) -> Self {
        match v {
            RawValue::Null => Self::Null,
            RawValue::String(s) => Self::Str(s),
            RawValue::Number(n) => Self::Num(n.as_str()),
            _ => Self::Other,
        }
    }
}

/// The decimal text of a number-like value (a string, stripped, or a number); `None` when absent or blank; any other
/// type fails as `reason`.
fn number_text<'v>(v: FieldValue<'v>, reason: &'static str) -> Result<Option<&'v str>, FieldParse> {
    match v {
        FieldValue::Null => Ok(None),
        FieldValue::Str(s) => {
            let text = py_strip(s);
            Ok((!text.is_empty()).then_some(text))
        }
        FieldValue::Num(n) => Ok(Some(n)),
        FieldValue::Other => Err(FieldParse { reason }),
    }
}

/// A number-like value as a decimal: blank → `None`; text outside the grammar, a bool or any other type fails as
/// `reason`.
fn decimal_field(v: FieldValue<'_>, reason: &'static str) -> Result<Option<Decimal>, FieldParse> {
    match number_text(v, reason)? {
        None => Ok(None),
        Some(text) => parse_decimal_text(text)
            .map(Some)
            .ok_or(FieldParse { reason }),
    }
}

/// A price or money amount: a string or number in the price grammar; blank → `None`; non-finite, a bool or other
/// text fails. The decimal keeps the scale of the wire text.
pub(crate) fn field_price<'v>(v: impl Into<FieldValue<'v>>) -> Result<Option<Decimal>, FieldParse> {
    decimal_field(v.into(), "price")
}

/// The stream "price not set" sentinel: an unsigned 32-bit value / 100.
const ATO_PRICE: Decimal = Decimal::from_parts(4_294_967_295, 0, 0, false, 2);

/// A stream quote/depth or order-update price: as [`field_price`], and the ATO sentinel `42949672.95` (an unsigned
/// 32-bit value / 100, "price not set") is `None`.
pub(crate) fn field_stream_price<'v>(
    v: impl Into<FieldValue<'v>>,
) -> Result<Option<Decimal>, FieldParse> {
    Ok(field_price(v)?.filter(|d| *d != ATO_PRICE))
}

/// A volume or open interest: as [`field_price`].
pub(crate) fn field_volume<'v>(
    v: impl Into<FieldValue<'v>>,
) -> Result<Option<Decimal>, FieldParse> {
    decimal_field(v.into(), "volume")
}

/// A quantity: an integral value (`"65.0"` is 65; `"65.5"`, a bool or a value outside `i64` fails); blank → `None`.
pub(crate) fn field_quantity<'v>(v: impl Into<FieldValue<'v>>) -> Result<Option<i64>, FieldParse> {
    const REASON: &str = "quantity";
    let Some(d) = decimal_field(v.into(), REASON)? else {
        return Ok(None);
    };
    if !d.fract().is_zero() {
        return Err(FieldParse { reason: REASON });
    }
    i64::try_from(d.trunc())
        .map(Some)
        .map_err(|_| FieldParse { reason: REASON })
}

/// An id or text: a string as it is (blank included), a JSON number as its exact text (an id such as `00022` keeps
/// its zeros); null → `None`; a bool, an array or an object fails.
pub(crate) fn field_str<'v>(v: impl Into<FieldValue<'v>>) -> Result<Option<String>, FieldParse> {
    Ok(field_str_ref(v)?.map(str::to_owned))
}

/// [`field_str`] without the copy: the text borrowed from the value.
pub(crate) fn field_str_ref<'v>(
    v: impl Into<FieldValue<'v>>,
) -> Result<Option<&'v str>, FieldParse> {
    match v.into() {
        FieldValue::Null => Ok(None),
        FieldValue::Str(s) | FieldValue::Num(s) => Ok(Some(s)),
        FieldValue::Other => Err(FieldParse { reason: "string" }),
    }
}

/// The text of an `enum X` value (the caller looks it up): a string or a JSON number's text, as it is; null and blank
/// → `None`; a bool, an array or an object fails.
pub(crate) fn field_enum_text<'v>(
    v: impl Into<FieldValue<'v>>,
) -> Result<Option<&'v str>, FieldParse> {
    match v.into() {
        FieldValue::Null => Ok(None),
        FieldValue::Str(s) | FieldValue::Num(s) => Ok((!py_strip(s).is_empty()).then_some(s)),
        FieldValue::Other => Err(FieldParse { reason: "enum" }),
    }
}

/// Epoch seconds (text or number; a fraction truncated toward zero) as a UTC instant; `0` and blank → `None`;
/// non-numeric text or a time outside the years 1-9999 fails.
pub(crate) fn field_epoch_time<'v>(
    v: impl Into<FieldValue<'v>>,
) -> Result<Option<DateTime<Utc>>, FieldParse> {
    const REASON: &str = "epoch time";
    let Some(d) = decimal_field(v.into(), REASON)? else {
        return Ok(None);
    };
    let seconds = i64::try_from(d.trunc()).map_err(|_| FieldParse { reason: REASON })?;
    if seconds == 0 {
        return Ok(None);
    }
    if !(MIN_EPOCH_SECONDS..=MAX_EPOCH_SECONDS).contains(&seconds) {
        return Err(FieldParse { reason: REASON });
    }
    DateTime::from_timestamp(seconds, 0)
        .map(Some)
        .ok_or(FieldParse { reason: REASON })
}

/// The longest shape reported, in characters (as the Python reference's `[:40]`).
const MAX_SHAPE_CHARS: usize = 40;

/// IST text in one of the documented formats (`HH:MM:SS DD-MM-YYYY`, `DD-MM-YYYY HH:MM:SS`, `DD/MM/YYYY HH:MM:SS`,
/// `DD-MM-YYYY`, `DD-Mon-YYYY`; ASCII digits, 1-2 digit fields and a 4-digit year; the space between date and time
/// is one or more ASCII whitespace characters, as `strptime` reads a space; surrounding whitespace ignored) as an
/// instant at +05:30. Blank, non-string and unknown values are `None`, never an error; for an unknown text,
/// `on_unknown_shape` receives its shape (digits as `9`, at most 40 characters), never the value. The caller keeps
/// the shapes already reported ([`UnknownShapes`]).
pub(crate) fn field_ist_datetime<'v>(
    v: impl Into<FieldValue<'v>>,
    on_unknown_shape: &mut dyn FnMut(&str),
) -> Result<Option<DateTime<FixedOffset>>, FieldParse> {
    let FieldValue::Str(raw) = v.into() else {
        return Ok(None);
    };
    let text = py_strip(raw);
    if text.is_empty() {
        return Ok(None);
    }
    let parsed = parse_ist(text);
    if parsed.is_none() {
        on_unknown_shape(&timestamp_shape(text));
    }
    Ok(parsed)
}

/// `text` with every digit (of any script, as Python's `\d`) as `9`, cut to [`MAX_SHAPE_CHARS`] characters.
fn timestamp_shape(text: &str) -> String {
    text.chars()
        .take(MAX_SHAPE_CHARS)
        .map(|c| if c.is_numeric() { '9' } else { c })
        .collect()
}

/// Tries the documented formats in order.
fn parse_ist(text: &str) -> Option<DateTime<FixedOffset>> {
    // HH:MM:SS DD-MM-YYYY
    let mut s = Scanner::new(text);
    if let Some((h, mi, sec)) = s.clock() {
        if s.spaces() {
            if let Some((d, mo, y)) = s.date(b'-') {
                if s.end() {
                    return make_ist(y, mo, d, h, mi, sec);
                }
            }
        }
    }
    // DD-MM-YYYY HH:MM:SS, DD/MM/YYYY HH:MM:SS, DD-MM-YYYY
    for sep in *b"-/" {
        let mut s = Scanner::new(text);
        let Some((d, mo, y)) = s.date(sep) else {
            continue;
        };
        if sep == b'-' && s.end() {
            return make_ist(y, mo, d, 0, 0, 0);
        }
        if s.spaces() {
            if let Some((h, mi, sec)) = s.clock() {
                if s.end() {
                    return make_ist(y, mo, d, h, mi, sec);
                }
            }
        }
    }
    // DD-Mon-YYYY
    let mut s = Scanner::new(text);
    let d = s.num(2)?;
    if !s.lit(b'-') {
        return None;
    }
    let mo = s.month_name()?;
    if !s.lit(b'-') {
        return None;
    }
    let y = s.year()?;
    if !s.end() {
        return None;
    }
    make_ist(y, mo, d, 0, 0, 0)
}

/// The IST instant of a wall-clock time; `None` when that time does not exist (31 February, hour 24, year 0).
fn make_ist(
    year: u32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Option<DateTime<FixedOffset>> {
    let year = i32::try_from(year).ok().filter(|y| *y >= 1)?;
    NaiveDate::from_ymd_opt(year, month, day)?
        .and_hms_opt(hour, minute, second)?
        .and_local_timezone(IST)
        .single()
}

/// Reads the fixed parts of an IST timestamp.
struct Scanner<'a> {
    s: &'a [u8],
    pos: usize,
}

impl<'a> Scanner<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            s: s.as_bytes(),
            pos: 0,
        }
    }

    /// 1 to `max_digits` ASCII digits.
    fn num(&mut self, max_digits: usize) -> Option<u32> {
        let start = self.pos;
        let mut n = 0;
        while self.pos - start < max_digits {
            let Some(d) = self.s.get(self.pos).filter(|b| b.is_ascii_digit()) else {
                break;
            };
            n = n * 10 + u32::from(d - b'0');
            self.pos += 1;
        }
        (self.pos > start).then_some(n)
    }

    /// Exactly four ASCII digits.
    fn year(&mut self) -> Option<u32> {
        let start = self.pos;
        self.num(4).filter(|_| self.pos - start == 4)
    }

    /// One or more ASCII whitespace characters (space, tab, LF, VT, FF, CR), where the format has a space: Python's
    /// `strptime` turns a space in the format into `\s+`.
    fn spaces(&mut self) -> bool {
        let start = self.pos;
        while matches!(
            self.s.get(self.pos),
            Some(b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
        ) {
            self.pos += 1;
        }
        self.pos > start
    }

    fn lit(&mut self, c: u8) -> bool {
        let found = self.s.get(self.pos) == Some(&c);
        if found {
            self.pos += 1;
        }
        found
    }

    fn end(&self) -> bool {
        self.pos == self.s.len()
    }

    /// `H:M:S`.
    fn clock(&mut self) -> Option<(u32, u32, u32)> {
        let hour = self.num(2)?;
        if !self.lit(b':') {
            return None;
        }
        let minute = self.num(2)?;
        if !self.lit(b':') {
            return None;
        }
        Some((hour, minute, self.num(2)?))
    }

    /// `D<sep>M<sep>YYYY`.
    fn date(&mut self, sep: u8) -> Option<(u32, u32, u32)> {
        let day = self.num(2)?;
        if !self.lit(sep) {
            return None;
        }
        let month = self.num(2)?;
        if !self.lit(sep) {
            return None;
        }
        Some((day, month, self.year()?))
    }

    /// A three-letter English month abbreviation, in any letter case.
    fn month_name(&mut self) -> Option<u32> {
        const MONTHS: [&[u8; 3]; 12] = [
            b"jan", b"feb", b"mar", b"apr", b"may", b"jun", b"jul", b"aug", b"sep", b"oct", b"nov",
            b"dec",
        ];
        let word = self.s.get(self.pos..self.pos + 3)?;
        let index = MONTHS
            .iter()
            .position(|m| word.eq_ignore_ascii_case(m.as_slice()))?;
        self.pos += 3;
        u32::try_from(index + 1).ok()
    }
}

/// How many distinct unknown timestamp shapes are reported (one WARNING each).
pub(crate) const MAX_UNKNOWN_SHAPES: usize = 50;

/// The unknown timestamp shapes already reported, for one client or stream; safe to share between threads.
#[derive(Debug, Default)]
pub(crate) struct UnknownShapes {
    seen: Mutex<HashSet<String>>,
}

impl UnknownShapes {
    /// Whether `shape` should be logged now: it is new and fewer than [`MAX_UNKNOWN_SHAPES`] were reported before.
    pub(crate) fn first_report(&self, shape: &str) -> bool {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.len() >= MAX_UNKNOWN_SHAPES || seen.contains(shape) {
            return false;
        }
        seen.insert(shape.to_owned())
    }

    /// Whether [`MAX_UNKNOWN_SHAPES`] shapes were reported (no further shape will be).
    pub(crate) fn is_full(&self) -> bool {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
            >= MAX_UNKNOWN_SHAPES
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
    use crate::core::decimal::plain_decimal;
    use crate::raw::{NumberText, RawObject};

    fn s(text: &str) -> RawValue {
        RawValue::String(text.to_owned())
    }

    fn n(text: &str) -> RawValue {
        RawValue::Number(NumberText::new(text))
    }

    fn plain(d: Option<Decimal>) -> String {
        d.map_or_else(|| "<none>".to_owned(), |d| plain_decimal(&d))
    }

    /// The error names no value (only the type).
    fn assert_no_value_in(err: FieldParse, v: &RawValue) {
        if let RawValue::String(text) = v {
            let t = text.trim();
            if t.len() > 1 {
                assert!(!err.to_string().contains(t), "error {err} holds the value");
            }
        }
    }

    fn bad_types() -> Vec<RawValue> {
        vec![
            RawValue::Bool(true),
            RawValue::Bool(false),
            RawValue::Array(vec![]),
            RawValue::Object(RawObject::new()),
        ]
    }

    #[test]
    fn price() {
        for (v, want) in [
            (s("101.10"), "101.10"),
            (n("1E+2"), "100"),
            (n("101.10"), "101.10"),
            (s(" 2.5\t"), "2.5"),
            (s("\u{a0}2.5\u{2003}"), "2.5"),
            (s("\u{1c}2.5\u{1f}"), "2.5"),
            (s("-0"), "0"),
            (s(""), "<none>"),
            (s("   "), "<none>"),
            (RawValue::Null, "<none>"),
        ] {
            assert_eq!(plain(field_price(&v).unwrap()), want, "{v:?}");
        }
        let mut bad = vec![
            s("NaN"),
            s("Infinity"),
            s("-inf"),
            s("1e1001"),
            s("abc"),
            s("1_0"),
            n("1e1001"),
            s("1e29"),
        ];
        bad.extend(bad_types());
        for v in bad {
            let err = field_price(&v).unwrap_err();
            assert_eq!(err.to_string(), "invalid price");
            assert_no_value_in(err, &v);
        }
    }

    #[test]
    fn stream_price_maps_the_ato_sentinel_to_none() {
        for v in [s("42949672.95"), n("42949672.95"), s("42949672.950")] {
            assert_eq!(field_stream_price(&v), Ok(None), "{v:?}");
        }
        assert_eq!(plain(field_stream_price(&n("101.10")).unwrap()), "101.10");
        assert_eq!(field_stream_price(&s("")), Ok(None));
        assert!(field_stream_price(&RawValue::Bool(true)).is_err());
        assert!(field_stream_price(&s("x")).is_err());
    }

    #[test]
    fn volume() {
        assert_eq!(
            plain(field_volume(&n("12345678901234567")).unwrap()),
            "12345678901234567"
        );
        assert_eq!(field_volume(&s("")), Ok(None));
        assert_eq!(
            field_volume(&s("NaN")).unwrap_err().to_string(),
            "invalid volume"
        );
    }

    #[test]
    fn quantity_must_be_integral() {
        for (v, want) in [
            (s("10.00"), 10),
            (s("65.0"), 65),
            (n("65"), 65),
            (n("1E+2"), 100),
            (s(" 7 "), 7),
            (s("-3"), -3),
            (s("-0"), 0),
            (s("9223372036854775807"), i64::MAX),
            (s("-9223372036854775808"), i64::MIN),
        ] {
            assert_eq!(field_quantity(&v), Ok(Some(want)), "{v:?}");
        }
        for v in [RawValue::Null, s(""), s(" ")] {
            assert_eq!(field_quantity(&v), Ok(None), "{v:?}");
        }
        let mut bad = vec![
            s("10.5"),
            s("65.5"),
            n("0.1"),
            s("abc"),
            s("NaN"),
            s("9223372036854775808"),
            s("-9223372036854775809"),
            s("1e30"),
        ];
        bad.extend(bad_types());
        for v in bad {
            let err = field_quantity(&v).unwrap_err();
            assert_eq!(err.to_string(), "invalid quantity");
            assert_no_value_in(err, &v);
        }
    }

    #[test]
    fn str_keeps_text_and_number_text() {
        for (v, want) in [
            (n("00022"), Some("00022")),
            (n("1.50"), Some("1.50")),
            (s("abc"), Some("abc")),
            (s(""), Some("")),
            (s(" x "), Some(" x ")),
            (RawValue::Null, None),
        ] {
            assert_eq!(field_str(&v), Ok(want.map(str::to_owned)), "{v:?}");
        }
        for v in bad_types() {
            assert_eq!(field_str(&v).unwrap_err().to_string(), "invalid string");
        }
    }

    #[test]
    fn epoch_time() {
        let want = "2026-11-10T03:45:00+00:00";
        for v in [
            s("1794282300"),
            n("1794282300"),
            s("1794282300.9"),
            s(" 1794282300 "),
            n("1.7942823009E+9"),
        ] {
            let got = field_epoch_time(&v).unwrap().unwrap();
            assert_eq!(got.to_rfc3339(), want, "{v:?}");
        }
        assert_eq!(
            field_epoch_time(&s("-1.9")).unwrap().unwrap().timestamp(),
            -1
        );
        for v in [s("0"), n("0"), s("0.5"), s(""), s("  "), RawValue::Null] {
            assert_eq!(field_epoch_time(&v), Ok(None), "{v:?}");
        }
        let mut bad = vec![s("abc"), s("NaN"), s("253402300800"), s("-62135596801")];
        bad.extend(bad_types());
        for v in bad {
            let err = field_epoch_time(&v).unwrap_err();
            assert_eq!(err.to_string(), "invalid epoch time");
            assert_no_value_in(err, &v);
        }
        for edge in ["253402300799", "-62135596800"] {
            assert!(field_epoch_time(&s(edge)).unwrap().is_some(), "{edge}");
        }
    }

    fn ist(v: &RawValue) -> (Option<String>, Vec<String>) {
        let mut shapes = Vec::new();
        let got = field_ist_datetime(v, &mut |shape: &str| shapes.push(shape.to_owned())).unwrap();
        if let Some(t) = got {
            assert_eq!(t.offset().local_minus_utc(), 19_800, "not at +05:30");
        }
        (got.map(|t| t.to_rfc3339()), shapes)
    }

    #[test]
    fn ist_datetime_formats() {
        for (text, want) in [
            ("09:15:00 10-11-2026", "2026-11-10T09:15:00+05:30"),
            ("10-11-2026 09:15:00", "2026-11-10T09:15:00+05:30"),
            ("10/11/2026 09:15:00", "2026-11-10T09:15:00+05:30"),
            ("10-11-2026", "2026-11-10T00:00:00+05:30"),
            ("26-NOV-2026", "2026-11-26T00:00:00+05:30"),
            ("26-nov-2026", "2026-11-26T00:00:00+05:30"),
            ("  10-11-2026 09:15:00 ", "2026-11-10T09:15:00+05:30"),
            ("9:5:1 1-2-2026", "2026-02-01T09:05:01+05:30"),
            ("29-02-2024", "2024-02-29T00:00:00+05:30"),
            ("23:59:59 31-12-9999", "9999-12-31T23:59:59+05:30"),
            // strptime reads a space in the format as one or more whitespace characters (ASCII here).
            ("10-11-2026  09:15:00", "2026-11-10T09:15:00+05:30"),
            ("10-11-2026\t09:15:00", "2026-11-10T09:15:00+05:30"),
            (
                "10/11/2026 \t\n\r\u{b}\u{c} 09:15:00",
                "2026-11-10T09:15:00+05:30",
            ),
            ("09:15:00\t\t10-11-2026", "2026-11-10T09:15:00+05:30"),
        ] {
            assert_eq!(ist(&s(text)), (Some(want.to_owned()), vec![]), "{text:?}");
        }
        for (i, name) in [
            "Jan", "FEB", "mar", "Apr", "MAY", "jun", "Jul", "aUG", "Sep", "Oct", "Nov", "dec",
        ]
        .into_iter()
        .enumerate()
        {
            let want = format!("2026-{:02}-01T00:00:00+05:30", i + 1);
            assert_eq!(ist(&s(&format!("01-{name}-2026"))).0, Some(want), "{name}");
        }
    }

    #[test]
    fn ist_datetime_unknown_shapes_are_reported_with_digits_as_9() {
        let long_digits = "1".repeat(60);
        let long_text = format!("x{}", "é".repeat(50));
        for (text, shape) in [
            ("2026-11-10T09:15:00", "9999-99-99T99:99:99".to_owned()),
            ("31-02-2026", "99-99-9999".to_owned()),
            ("24:00:00 10-11-2026", "99:99:99 99-99-9999".to_owned()),
            ("10-Foo-2026", "99-Foo-9999".to_owned()),
            ("10-11-26", "99-99-99".to_owned()),
            ("١٠-١١-٢٠٢٦", "99-99-9999".to_owned()),
            ("00-11-2026", "99-99-9999".to_owned()),
            ("10-11-0000", "99-99-9999".to_owned()),
            ("01-Ju-2026", "99-Ju-9999".to_owned()),
            ("01-June-2026", "99-June-9999".to_owned()),
            ("01-Nov-26", "99-Nov-99".to_owned()),
            ("10-11-202609:15:00", "99-99-999999:99:99".to_owned()),
            (
                "10-11-2026\u{a0}09:15:00",
                "99-99-9999\u{a0}99:99:99".to_owned(),
            ),
            ("09:15:00 10-11-2026 x", "99:99:99 99-99-9999 x".to_owned()),
            (long_digits.as_str(), "9".repeat(40)),
            (long_text.as_str(), format!("x{}", "é".repeat(39))),
        ] {
            assert_eq!(ist(&s(text)), (None, vec![shape]), "{text:?}");
        }
        for v in [
            s(""),
            s("   "),
            RawValue::Null,
            n("1794282300"),
            RawValue::Bool(true),
            RawValue::Object(RawObject::new()),
        ] {
            assert_eq!(ist(&v), (None, vec![]), "{v:?}");
        }
    }

    #[test]
    fn unknown_shapes_are_reported_once_each_up_to_fifty() {
        let shapes = UnknownShapes::default();
        assert!(shapes.first_report("99-99"));
        assert!(!shapes.first_report("99-99"));
        for i in 1..MAX_UNKNOWN_SHAPES {
            assert!(!shapes.is_full());
            assert!(shapes.first_report(&format!("shape {i}")), "shape {i}");
        }
        assert!(shapes.is_full());
        assert!(!shapes.first_report("one more"));
    }
}
