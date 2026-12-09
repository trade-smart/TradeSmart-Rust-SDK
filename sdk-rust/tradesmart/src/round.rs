//! [`round_to_tick`] (contract §2.7) and [`InvalidInput`], the error of `round_to_tick`.

use std::fmt;

use rust_decimal::Decimal;

/// `round_to_tick`'s input was refused (Python's `ValueError`; the other helpers return [`Error::Value`](crate::Error::Value)); the
/// message never holds the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidInput {
    message: &'static str,
}

impl fmt::Display for InvalidInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message)
    }
}

impl std::error::Error for InvalidInput {}

/// Rounds `price` to the nearest multiple of `tick` (contract §2.7).
///
/// A half-way price rounds away from zero (`-100.025` at tick `0.05` is `-100.05`), and the result has the tick's
/// decimal places, the tick's trailing zeros ignored (`100.04` at tick `0.10` is `100.0`; `1234.5` at tick `1` is
/// `1235`); a negative price that rounds to zero is zero. The arithmetic is exact.
///
/// ```
/// use rust_decimal::Decimal;
/// use tradesmart::round_to_tick;
///
/// let price = Decimal::from_str_exact("1586.03445").unwrap();
/// let tick = Decimal::from_str_exact("0.05").unwrap();
/// assert_eq!(round_to_tick(price, tick).unwrap().to_string(), "1586.05");
/// ```
///
/// # Errors
///
/// [`InvalidInput`] when the tick is zero or below, or when the result does not fit a [`Decimal`].
pub fn round_to_tick(price: Decimal, tick: Decimal) -> Result<Decimal, InvalidInput> {
    const BAD_TICK: InvalidInput = InvalidInput {
        message: "the tick size must be greater than zero",
    };
    const OUT_OF_RANGE: InvalidInput = InvalidInput {
        message: "the rounded price does not fit a Decimal",
    };
    if tick.is_sign_negative() || tick.is_zero() {
        return Err(BAD_TICK);
    }
    // The tick without its trailing zeros: `t` × 10^-places (0.10 is 1 × 10^-1, 10 is 10 × 10^0).
    let tick = tick.normalize();
    let places = tick.scale();
    let t = tick.mantissa().unsigned_abs();
    let p = price.mantissa().unsigned_abs();
    let price_scale = price.scale();

    // Both magnitudes as integers at the common scale, then n = |price| / tick rounded half away from zero.
    let n = if price_scale <= places {
        // The price scaled up: when that overflows, so would the result at the tick's places.
        let p = pow10(places - price_scale)
            .and_then(|m| p.checked_mul(m))
            .ok_or(OUT_OF_RANGE)?;
        round_half_up_div(p, t)
    } else {
        // The tick scaled up: when that overflows, the tick exceeds twice the price (below 2^96), so n is zero.
        match pow10(price_scale - places).and_then(|m| t.checked_mul(m)) {
            Some(t) => round_half_up_div(p, t),
            None => 0,
        }
    };
    // The result n × tick, written with exactly the tick's places.
    let mantissa = n
        .checked_mul(t)
        .and_then(|m| i128::try_from(m).ok())
        .ok_or(OUT_OF_RANGE)?;
    let signed = if price.is_sign_negative() {
        -mantissa
    } else {
        mantissa
    };
    Decimal::try_from_i128_with_scale(signed, places).map_err(|_| OUT_OF_RANGE)
}

/// `p / t` rounded to the nearest integer, a half rounded up (`t` > 0).
fn round_half_up_div(p: u128, t: u128) -> u128 {
    let (q, r) = (p / t, p % t);
    if r >= t - r { q + 1 } else { q }
}

/// 10^`n`, `None` beyond `u128`.
fn pow10(n: u32) -> Option<u128> {
    10_u128.checked_pow(n)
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
    use crate::core::decimal::{parse_decimal_text, plain_decimal};

    fn d(s: &str) -> Decimal {
        parse_decimal_text(s).unwrap_or_else(|| panic!("{s}"))
    }

    #[test]
    fn the_result_has_the_tick_places_and_half_way_rounds_away_from_zero() {
        for (price, tick, want) in [
            ("100.04", "0.10", "100.0"),
            ("100.04", "0.100000", "100.0"),
            ("1234", "1E+1", "1230"),
            ("1235", "1E+1", "1240"),
            ("-1235", "1E+1", "-1240"),
            ("-0.01", "0.05", "0.00"),
            ("0.024", "0.05", "0.00"),
            ("0.025", "0.05", "0.05"),
            ("-0.025", "0.05", "-0.05"),
            ("1.5E+3", "0.05", "1500.00"),
            ("7", "3", "6"),
            ("7.5", "3", "9"),
            ("83.12345", "0.0025", "83.1225"),
            ("-100.025", "0.05", "-100.05"),
            // Large values, still exact.
            (
                "79228162514264337593543950335",
                "1",
                "79228162514264337593543950335",
            ),
            (
                "7922816251426433759354395033.5",
                "0.5",
                "7922816251426433759354395033.5",
            ),
            ("1.2345678901234567890123456789", "1", "1"),
            ("0.0000000000000000000000000001", "1", "0"),
            (
                "0.5",
                "0.0000000000000000000000000001",
                "0.5000000000000000000000000000",
            ),
            // A tick far larger than the price: zero.
            (
                "0.0000000000000000000000000001",
                "79228162514264337593543950335",
                "0",
            ),
            (
                "40000000000000000000000000000",
                "79228162514264337593543950335",
                "79228162514264337593543950335",
            ),
            (
                "39614081257132168796771975167",
                "79228162514264337593543950335",
                "0",
            ),
            (
                "39614081257132168796771975168",
                "79228162514264337593543950335",
                "79228162514264337593543950335",
            ),
        ] {
            let got = round_to_tick(d(price), d(tick))
                .unwrap_or_else(|e| panic!("round_to_tick({price}, {tick}): {e}"));
            assert_eq!(plain_decimal(&got), want, "round_to_tick({price}, {tick})");
        }
    }

    #[test]
    fn a_result_that_does_not_fit_a_decimal_is_refused() {
        // 79228162514264337593543950335 at a tick of 2 rounds to ...336, one beyond the largest Decimal.
        let err = round_to_tick(Decimal::MAX, Decimal::TWO).unwrap_err();
        assert!(!err.to_string().contains("7922816"), "{err}");
        // A result with the tick's 28 places beyond the range.
        assert!(round_to_tick(Decimal::MAX, d("0.0000000000000000000000000003")).is_err());
    }

    #[test]
    fn a_tick_of_zero_or_below_is_refused_without_the_values() {
        for tick in [Decimal::ZERO, d("-0.05"), d("-0.00")] {
            let err = round_to_tick(d("101.37"), tick).unwrap_err();
            let shown = format!("{err} {err:?}");
            assert!(
                !shown.contains("101.37") && !shown.contains("0.05"),
                "{shown}"
            );
            assert!(shown.contains("tick"), "{shown}");
        }
    }

    #[test]
    fn invalid_input_is_a_std_error() {
        fn check<E: std::error::Error + Send + Sync + 'static>(_: &E) {}
        check(&round_to_tick(Decimal::ONE, Decimal::ZERO).unwrap_err());
    }
}
