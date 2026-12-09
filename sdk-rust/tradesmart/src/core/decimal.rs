//! Decimal text: the contract's price grammar read into an exact [`Decimal`] (never rounded), and plain decimal text
//! written with the scale kept.

use rust_decimal::Decimal;

/// The bound of the value's exponent (the written exponent minus the fraction digits), as in every other SDK.
const MAX_EXPONENT: i64 = 1000;

/// Reads `s` in the contract's price grammar: an optional sign, ASCII digits with an optional fraction (either side
/// of the point may be empty, not both) and an optional exponent of 1 to 9 digits, the value's exponent within
/// ±1000. No whitespace (callers strip it), `_`, non-ASCII digits, `NaN` or `Infinity`. The result is exact and keeps
/// the scale of the text (`"101.10"` has scale 2); `None` when the text is outside the grammar or the value does not
/// fit [`Decimal`] exactly (beyond its 96-bit range or 28 fractional digits): never rounded.
pub(crate) fn parse_decimal_text(s: &str) -> Option<Decimal> {
    let Scanned {
        negative,
        int_digits,
        frac_digits,
        exponent,
    } = scan(s)?;
    let max = Decimal::MAX.mantissa().unsigned_abs();
    let mut mantissa: u128 = 0;
    for &d in int_digits.iter().chain(frac_digits) {
        mantissa = mantissa * 10 + u128::from(d - b'0');
        if mantissa > max {
            return None;
        }
    }
    let scale = if exponent >= 0 {
        if mantissa != 0 {
            for _ in 0..exponent {
                mantissa *= 10;
                if mantissa > max {
                    return None;
                }
            }
        }
        0
    } else {
        u32::try_from(-exponent).ok()?
    };
    if scale > Decimal::MAX_SCALE {
        return None;
    }
    let signed = i128::try_from(mantissa).ok()?;
    Decimal::try_from_i128_with_scale(if negative { -signed } else { signed }, scale).ok()
}

/// Whether `s` is in the price grammar of [`parse_decimal_text`] (the value's exponent within ±1000 included), whatever
/// its size: `1e400` and a 40-digit number are in it, though no [`Decimal`] holds them.
pub(crate) fn in_decimal_grammar(s: &str) -> bool {
    scan(s).is_some()
}

/// Text in the price grammar, split: the sign, the digits on either side of the point, and the value's exponent (the
/// written exponent minus the fraction digits).
struct Scanned<'a> {
    negative: bool,
    int_digits: &'a [u8],
    frac_digits: &'a [u8],
    exponent: i64,
}

/// Splits `s` when it is in the price grammar.
fn scan(s: &str) -> Option<Scanned<'_>> {
    let bytes = s.as_bytes();
    let mut pos = 0;
    let negative = match bytes.first() {
        Some(b'-') => {
            pos = 1;
            true
        }
        Some(b'+') => {
            pos = 1;
            false
        }
        _ => false,
    };
    let int_digits = digits_at(bytes, &mut pos);
    let frac_digits = if bytes.get(pos) == Some(&b'.') {
        pos += 1;
        digits_at(bytes, &mut pos)
    } else {
        &[]
    };
    if int_digits.is_empty() && frac_digits.is_empty() {
        return None;
    }
    let mut exponent: i64 = 0;
    if matches!(bytes.get(pos), Some(b'e' | b'E')) {
        pos += 1;
        let sign_at = pos;
        if matches!(bytes.get(pos), Some(b'+' | b'-')) {
            pos += 1;
        }
        let digits = digits_at(bytes, &mut pos);
        if digits.is_empty() || digits.len() > 9 {
            return None;
        }
        exponent = s.get(sign_at..pos)?.parse().ok()?;
    }
    if pos != bytes.len() {
        return None;
    }
    let exponent = exponent - i64::try_from(frac_digits.len()).ok()?;
    if !(-MAX_EXPONENT..=MAX_EXPONENT).contains(&exponent) {
        return None;
    }
    Some(Scanned {
        negative,
        int_digits,
        frac_digits,
        exponent,
    })
}

/// The run of ASCII digits at `*pos`, moving `*pos` past it.
fn digits_at<'a>(bytes: &'a [u8], pos: &mut usize) -> &'a [u8] {
    let start = *pos;
    while bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
        *pos += 1;
    }
    bytes.get(start..*pos).unwrap_or_default()
}

/// `d` as plain text: no exponent, the scale kept (`101.10` stays `"101.10"`), no sign on zero (`-0` is `"0"`).
pub(crate) fn plain_decimal(d: &Decimal) -> String {
    let mantissa = d.mantissa();
    let digits = mantissa.unsigned_abs().to_string();
    let scale = usize::try_from(d.scale()).unwrap_or(0);
    let mut out = String::with_capacity(digits.len() + scale + 3);
    if mantissa < 0 {
        out.push('-');
    }
    if scale == 0 {
        out.push_str(&digits);
    } else if let Some(split) = digits.len().checked_sub(scale).filter(|&n| n > 0) {
        out.push_str(digits.get(..split).unwrap_or_default());
        out.push('.');
        out.push_str(digits.get(split..).unwrap_or_default());
    } else {
        out.push_str("0.");
        out.extend(std::iter::repeat_n('0', scale - digits.len()));
        out.push_str(&digits);
    }
    out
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

    /// The grammar alone: a number beyond `Decimal` is still in it, text outside it is not.
    #[test]
    fn the_grammar_check_ignores_the_decimal_range() {
        for s in [
            "101.10",
            "+5",
            "-0.00",
            ".5",
            "12.",
            "1e400",
            "1E+1000",
            "1e-320",
            "123456789012345678901234567890.123",
            "9e30",
        ] {
            assert!(in_decimal_grammar(s), "{s:?}");
        }
        for s in [
            "",
            " 1",
            "1 ",
            "abc",
            "NaN",
            "inf",
            "1_000",
            "1,0",
            "--1",
            ".",
            "1e",
            "1e1000000000",
            "1e1001",
            "0.1e-1000",
            "١",
            "0x10",
        ] {
            assert!(!in_decimal_grammar(s), "{s:?}");
        }
    }

    #[test]
    fn the_price_grammar_is_read_exactly_with_the_scale_kept() {
        let accepted = [
            ("101.10", "101.10"),
            ("+5", "5"),
            ("-5.0", "-5.0"),
            ("1E+2", "100"),
            ("1e2", "100"),
            ("1.0e1", "10"),
            ("12.10e1", "121.0"),
            ("1.5e-3", "0.0015"),
            ("12.", "12"),
            (".5", "0.5"),
            ("-.5", "-0.5"),
            ("0", "0"),
            ("-0", "0"),
            ("-0.00", "0.00"),
            ("007", "7"),
            ("0e999", "0"),
            ("26111500000123456789", "26111500000123456789"),
            (
                "79228162514264337593543950335",
                "79228162514264337593543950335",
            ),
            (
                "-79228162514264337593543950335",
                "-79228162514264337593543950335",
            ),
            (
                "7.9228162514264337593543950335",
                "7.9228162514264337593543950335",
            ),
            (
                "0.1234567890123456789012345678",
                "0.1234567890123456789012345678",
            ),
            ("1e-28", "0.0000000000000000000000000001"),
            ("1e28", "10000000000000000000000000000"),
            ("42949672.95", "42949672.95"),
        ];
        for (text, plain) in accepted {
            let d = parse_decimal_text(text).unwrap_or_else(|| panic!("{text:?} refused"));
            assert_eq!(plain_decimal(&d), plain, "{text:?}");
        }
    }

    #[test]
    fn text_outside_the_grammar_or_the_range_is_refused() {
        let refused = [
            "",
            " 1",
            "1 ",
            "+",
            "-",
            ".",
            "e1",
            "1e",
            "1e+",
            "1.2.3",
            "1_000",
            "NaN",
            "nan",
            "Infinity",
            "-inf",
            "0x10",
            "1e1001",
            "1e-1001",
            "10e-1001",
            "0e999999999",
            "1e1234567890",
            "١٢",
            "１",
            "1,5",
            "--1",
            "+-1",
            "1e--1",
            "1e1000",
            "1e29",
            "79228162514264337593543950336",
            "-79228162514264337593543950336",
            "0.1234567890123456789012345678901",
            "1e-29",
            "0e-29",
            "0.00000000000000000000000000000",
        ];
        for text in refused {
            assert_eq!(parse_decimal_text(text), None, "{text:?} accepted");
        }
    }

    #[test]
    fn the_scale_is_kept_and_equal_values_compare_equal() {
        let d = parse_decimal_text("101.10").unwrap();
        assert_eq!((d.mantissa(), d.scale()), (10110, 2));
        assert_eq!(d, parse_decimal_text("101.1").unwrap());
        assert_eq!(d, parse_decimal_text("1.0110e2").unwrap());
        assert_eq!(parse_decimal_text("1E+2").unwrap().scale(), 0);
    }

    #[test]
    fn plain_text_of_built_values() {
        let mut negative_zero = Decimal::new(0, 2);
        negative_zero.set_sign_negative(true);
        for (d, want) in [
            (Decimal::new(2000, 0), "2000"),
            (Decimal::new(-5, 4), "-0.0005"),
            (Decimal::new(1_234_500, 4), "123.4500"),
            (Decimal::new(0, 5), "0.00000"),
            (negative_zero, "0.00"),
            (Decimal::MAX, "79228162514264337593543950335"),
            (Decimal::MIN, "-79228162514264337593543950335"),
            (Decimal::new(-1, 28), "-0.0000000000000000000000000001"),
        ] {
            assert_eq!(plain_decimal(&d), want);
        }
    }
}
