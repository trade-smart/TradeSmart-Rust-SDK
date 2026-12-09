//! [`Price`]: a price passed to a request (an order's price or trigger price, a value of a `request()` payload),
//! always sent as plain decimal text.

use std::borrow::Cow;

use rust_decimal::Decimal;

use crate::core::decimal::{in_decimal_grammar, parse_decimal_text, plain_decimal};
use crate::core::fields::py_strip;
use crate::error::Error;

/// A price passed to a request, such as an order's price or trigger price.
///
/// Build one from a [`Decimal`] (`Price::from(d)`: sent as plain text with its scale kept, so a price read from a
/// reply as `"101.10"` goes back as `101.10`, never `101.1`), from an integer (`Price::from(2000)`), from decimal
/// text ([`Price::text`]) or from a float ([`Price::from_f64`]).
///
/// The wire text is always plain decimal text: never an exponent, never a binary expansion. A float is binary:
/// `Price::from_f64(0.1 + 0.2)` is sent as `0.30000000000000004`; prefer a [`Decimal`], or
/// [`round_to_tick`](crate::round_to_tick) first. An invalid price (text outside the grammar, NaN, an infinity) is
/// refused with [`Error::RequestValidation`] on the field when the request is made, and nothing is sent; the error
/// never holds the value.
#[derive(Debug, Clone)]
pub struct Price(Form);

/// How a [`Price`] was built.
#[derive(Debug, Clone)]
enum Form {
    /// A decimal, sent with its scale.
    Decimal(Decimal),
    /// Decimal text, checked against the grammar when the request is made.
    Text(String),
    /// An integer, sent as its digits.
    Int(i64),
    /// A finite float, already converted to its plain wire text when the price was built.
    Float(String),
    /// A NaN or infinite float.
    NotFinite,
}

/// A [`Price`] read as a number ([`Price::number_text`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PriceNumber<'a> {
    /// Decimal text in the grammar (an optional sign, digits with an optional point, an optional exponent).
    Text(Cow<'a, str>),
    /// A NaN or infinite float: no number.
    NotFinite,
    /// Text outside the decimal grammar.
    NotDecimal,
}

impl From<Decimal> for Price {
    /// The decimal `d` as a price, sent as plain text with its scale kept (`101.10` is `"101.10"`).
    fn from(d: Decimal) -> Self {
        Self(Form::Decimal(d))
    }
}

impl From<i64> for Price {
    /// An integer price, sent as its digits (`2000` is `"2000"`).
    fn from(n: i64) -> Self {
        Self(Form::Int(n))
    }
}

impl Price {
    /// Decimal text as a price, checked when the request is made against the contract's grammar: surrounding
    /// whitespace ignored, an optional sign, ASCII digits with an optional point and fraction, an optional exponent;
    /// no `_` separators, other digits, `NaN` or `Infinity`. It is sent with its own digits as plain text: trailing
    /// zeros and the sign of a negative zero kept (`"-0.00"`), an exponent written out (`"1e2"` is `100`), a `+`
    /// sign and leading zeros dropped (`"+007.50"` is `7.50`).
    pub fn text(s: impl Into<String>) -> Self {
        Self(Form::Text(s.into()))
    }

    /// A float price, sent as its shortest round-trip text without an exponent (`101.1` is `"101.1"`, `1e-7` is
    /// `"0.0000001"`, `-0.0` is `"0"`); NaN and the infinities are refused when the request is made. The float is
    /// converted here, so no binary value travels further.
    pub fn from_f64(f: f64) -> Self {
        if !f.is_finite() {
            return Self(Form::NotFinite);
        }
        // Rust's `Display` for `f64` is the shortest text that reads back as `f`, and never has an exponent.
        let text = format!("{f}");
        Self(Form::Float(if text == "-0" {
            "0".to_owned()
        } else {
            text
        }))
    }

    /// The price as decimal text for a use off the wire path (the derived Greeks read it as a binary number):
    /// [`PriceNumber::Text`] for a price in the decimal grammar, whatever its size (a caller's text stripped of
    /// surrounding whitespace, else the wire text), [`PriceNumber::NotFinite`] for a NaN or infinite float, and
    /// [`PriceNumber::NotDecimal`] for text outside the grammar.
    pub(crate) fn number_text(&self) -> PriceNumber<'_> {
        match &self.0 {
            Form::NotFinite => PriceNumber::NotFinite,
            Form::Text(text) => {
                let s = py_strip(text);
                if in_decimal_grammar(s) {
                    PriceNumber::Text(Cow::Borrowed(s))
                } else {
                    PriceNumber::NotDecimal
                }
            }
            Form::Decimal(_) | Form::Int(_) | Form::Float(_) => match self.checked_text() {
                Ok(text) => PriceNumber::Text(text),
                Err(_) => PriceNumber::NotDecimal,
            },
        }
    }

    /// The wire text of the price, or a [`Error::RequestValidation`] on `field` (the wire key, such as `prc`) that
    /// never holds the value.
    pub(crate) fn wire_text(&self, field: &str) -> Result<Cow<'_, str>, Error> {
        self.checked_text()
            .map_err(|(kind, msg)| Error::validation(field, kind, msg))
    }

    /// The wire text, or the error type and reason of a price that cannot be sent (the reason never holds the
    /// value).
    pub(crate) fn checked_text(&self) -> Result<Cow<'_, str>, (&'static str, &'static str)> {
        match &self.0 {
            Form::Decimal(d) => Ok(Cow::Owned(plain_decimal(d))),
            Form::Int(n) => Ok(Cow::Owned(n.to_string())),
            Form::Float(text) => Ok(Cow::Borrowed(text)),
            Form::NotFinite => Err(("finite_number", "expected a finite number")),
            Form::Text(text) => {
                let s = py_strip(text);
                let d =
                    parse_decimal_text(s).ok_or(("decimal_parsing", "expected decimal text"))?;
                let plain = plain_decimal(&d);
                // A decimal has no negative zero; the text keeps its sign.
                Ok(Cow::Owned(if d.is_zero() && s.starts_with('-') {
                    format!("-{plain}")
                } else {
                    plain
                }))
            }
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::float_arithmetic
)]
mod tests {
    use super::*;
    use crate::core::fields::field_price;
    use crate::raw::RawValue;

    fn wire(p: &Price) -> String {
        p.wire_text("prc")
            .unwrap_or_else(|e| panic!("{p:?}: {e}"))
            .into_owned()
    }

    /// `p` is refused with one `RequestValidation` entry of `kind` on `prc`, and no rendering of the error holds
    /// any of `values`.
    fn assert_refused(p: &Price, kind: &str, values: &[&str]) {
        let err = p.wire_text("prc").unwrap_err();
        let Error::RequestValidation(rve) = &err else {
            panic!("{p:?}: {err:?}, want RequestValidation");
        };
        assert_eq!(rve.errors.len(), 1, "{p:?}");
        assert_eq!(rve.errors[0].loc, vec!["prc".to_owned()], "{p:?}");
        assert_eq!(rve.errors[0].kind, kind, "{p:?}");
        for shown in [format!("{err}"), format!("{err:?}"), format!("{err:#?}")] {
            for value in values {
                assert!(!shown.contains(value), "{shown} holds {value:?}");
            }
        }
    }

    #[test]
    fn a_float_is_sent_as_its_shortest_round_trip_text_without_an_exponent() {
        let (a, b) = (std::hint::black_box(0.1_f64), std::hint::black_box(0.2_f64));
        let cases = [
            (101.1, "101.1".to_owned()),
            (a + b, "0.30000000000000004".to_owned()),
            (1e-7, "0.0000001".to_owned()),
            (1e23, "100000000000000000000000".to_owned()),
            (2000.0, "2000".to_owned()),
            (-12.5, "-12.5".to_owned()),
            (0.0, "0".to_owned()),
            (-0.0, "0".to_owned()),
            (5e-324, format!("0.{}5", "0".repeat(323))),
        ];
        for (f, want) in cases {
            assert_eq!(wire(&Price::from_f64(f)), want, "{f:?}");
        }
    }

    #[test]
    fn nan_and_the_infinities_are_refused_naming_the_field() {
        for f in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_refused(&Price::from_f64(f), "finite_number", &["NaN", "inf"]);
        }
        let err = Price::from_f64(f64::NAN).wire_text("trgprc").unwrap_err();
        let Error::RequestValidation(rve) = err else {
            panic!("want RequestValidation");
        };
        assert_eq!(rve.errors[0].loc, vec!["trgprc".to_owned()]);
        assert!(rve.message.contains("trgprc"), "{}", rve.message);
    }

    /// A small deterministic generator (splitmix64): reproducible test data without a dependency.
    struct SplitMix(u64);

    impl SplitMix {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        /// A float in [0, 1).
        fn unit(&mut self) -> f64 {
            (self.next() >> 11) as f64 / (1_u64 << 53) as f64
        }
    }

    #[test]
    fn ten_thousand_random_floats_round_trip_through_their_wire_text() {
        let mut rng = SplitMix(20_261_207);
        let mut checked = 0;
        for i in 0..10_000 {
            let f = match i % 3 {
                0 => f64::from_bits(rng.next()), // any bit pattern: every magnitude, subnormals included
                1 => (rng.unit() * 1e7).round() / 100.0, // a price-like value
                _ => rng.unit() * 10_f64.powi((rng.next() % 40) as i32 - 20),
            };
            if !f.is_finite() {
                continue;
            }
            let text = wire(&Price::from_f64(f));
            let back: f64 = text
                .parse()
                .unwrap_or_else(|e| panic!("{f:?} → {text}: {e}"));
            assert_eq!(back.to_bits() << 1, f.to_bits() << 1, "{f:?} → {text}"); // -0 is sent as 0
            assert!(
                !text.contains(['e', 'E', '+']),
                "{f:?} → {text} has an exponent"
            );
            checked += 1;
        }
        assert!(checked > 9_900, "{checked}");
    }

    #[test]
    fn a_decimal_keeps_its_scale() {
        for (d, want) in [
            (Decimal::from_str_exact("101.10").unwrap(), "101.10"),
            (Decimal::from_str_exact("-0.050").unwrap(), "-0.050"),
            (Decimal::new(100, 0), "100"),
            (Decimal::ZERO, "0"),
            (Decimal::MAX, "79228162514264337593543950335"),
        ] {
            assert_eq!(wire(&Price::from(d)), want, "{d:?}");
        }
    }

    #[test]
    fn a_price_read_from_a_reply_travels_back_unchanged() {
        // Review focus 5: an order row's "prc":"101.10" goes back into a call as exactly 101.10.
        let read = field_price(&RawValue::String("101.10".to_owned()))
            .unwrap()
            .unwrap();
        assert_eq!(wire(&Price::from(read)), "101.10");
        let again = field_price(&RawValue::String("101.1".to_owned()))
            .unwrap()
            .unwrap();
        assert_eq!(
            read, again,
            "two equal decimals parsed separately compare equal"
        );
    }

    #[test]
    fn an_integer_is_sent_as_its_digits() {
        for (n, want) in [
            (2000, "2000"),
            (0, "0"),
            (-5, "-5"),
            (i64::MAX, "9223372036854775807"),
            (i64::MIN, "-9223372036854775808"),
        ] {
            assert_eq!(wire(&Price::from(n)), want, "{n}");
        }
    }

    #[test]
    fn text_is_sent_as_plain_decimal_text_with_its_own_digits() {
        for (text, want) in [
            ("101.10", "101.10"),
            (" 101.10 ", "101.10"),
            ("\u{a0}101.10\t", "101.10"),
            ("2000", "2000"),
            ("1e2", "100"),
            ("1.5E-3", "0.0015"),
            ("+007.50", "7.50"),
            ("-0.00", "-0.00"),
            ("-0", "-0"),
            (".5", "0.5"),
            ("5.", "5"),
            ("-12.345", "-12.345"),
        ] {
            assert_eq!(wire(&Price::text(text)), want, "{text:?}");
        }
    }

    #[test]
    fn text_outside_the_grammar_is_refused_without_the_value() {
        for text in [
            "2_000",
            "\u{661}\u{660}\u{661}",
            "",
            "   ",
            "abc",
            "NaN",
            "Infinity",
            "1,5",
            "0x10",
            "1e",
            "1e2000",
            ".",
            "1e29",
        ] {
            let values: &[&str] = if text.trim().chars().count() >= 3 {
                &[text]
            } else {
                &[]
            };
            assert_refused(&Price::text(text), "decimal_parsing", values);
        }
    }
}
