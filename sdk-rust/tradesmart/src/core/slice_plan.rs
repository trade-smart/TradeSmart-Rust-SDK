//! The plan of a sliced order (contract §5.7): pure functions, no I/O. Quantities are in trade units on every
//! exchange, MCX included (a whole multiple of the lot size); the freeze quantity (`GetSecurityInfo` `frzqty`) and the
//! lot size are in the same units.
//!
//! A refusal of an argument or of the contract data is `Error::RequestValidation` (the contract's `ValueError`); a
//! slice count the client-side order limiter would always stop part-way is `Error::Configuration`. Messages give
//! counts and name the parameter or setting, never a quantity, symbol or price the caller passed. Nothing is sent
//! when one fails.

use std::time::Duration;

use crate::config::{ClientConfig, RateLimitMode};
use crate::error::Error;

/// The most slices an order may need when `max_slices` is not set.
pub(crate) const DEFAULT_MAX_SLICES: u32 = 25;

/// The per-minute window the up-front room check looks at.
pub(crate) const MINUTE: Duration = Duration::from_secs(60);

/// The planned slices: `full` slices of `size` units, then `remainder` units when it is not 0 (never more slices than
/// `max_slices`, so the list is built only for a count the caller allowed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SlicePlan {
    size: i64,
    full: u32,
    remainder: i64,
}

impl SlicePlan {
    /// How many slices.
    pub(crate) fn count(&self) -> usize {
        let full = usize::try_from(self.full).unwrap_or(usize::MAX);
        full.saturating_add(usize::from(self.remainder != 0))
    }

    /// The smallest slice: the remainder when there is one, else the full size.
    pub(crate) fn smallest(&self) -> i64 {
        if self.remainder != 0 {
            self.remainder
        } else {
            self.size
        }
    }

    /// The slices, in order.
    pub(crate) fn sizes(&self) -> Vec<i64> {
        let mut out = Vec::with_capacity(self.count());
        out.resize(usize::try_from(self.full).unwrap_or(0), self.size);
        if self.remainder != 0 {
            out.push(self.remainder);
        }
        out
    }
}

/// The `RequestValidation` error of a sliced order that cannot be planned (a rule of no single wire key).
fn refusal(msg: &str) -> Error {
    Error::validation("", "value_error", msg)
}

/// The largest quantity one slice may carry: `floor(frzqty / lot) * lot` (a slice may equal `frzqty`).
/// `max_slice_quantity` lowers it, never raises it, and must be a whole number of lots. A freeze quantity that is
/// `None` or at most 0 is unknown: `max_slice_quantity` is then required and is the largest slice.
///
/// # Errors
///
/// `Error::RequestValidation` for a lot size below 1, a `max_slice_quantity` below 1 or not a whole number of lots,
/// an unknown freeze quantity without `max_slice_quantity`, or a freeze quantity below one lot.
pub(crate) fn max_slice_size(
    lot_size: i64,
    freeze: Option<i64>,
    max_slice_quantity: Option<i64>,
) -> Result<i64, Error> {
    if lot_size < 1 {
        return Err(refusal("the lot size must be at least 1"));
    }
    if let Some(cap) = max_slice_quantity {
        if cap < 1 {
            return Err(refusal("max_slice_quantity must be at least 1"));
        }
        if cap % lot_size != 0 {
            return Err(refusal("max_slice_quantity is not a whole number of lots"));
        }
    }
    let Some(freeze) = freeze.filter(|f| *f > 0) else {
        return max_slice_quantity.ok_or_else(|| {
            refusal("freeze quantity unknown for this contract: pass max_slice_quantity")
        });
    };
    let lots = freeze / lot_size;
    if lots < 1 {
        return Err(refusal("the freeze quantity is below one lot"));
    }
    // lots * lot_size <= freeze: no overflow.
    let largest = lots.saturating_mul(lot_size);
    Ok(max_slice_quantity.map_or(largest, |cap| largest.min(cap)))
}

/// Splits `quantity` into slices: as many full slices as fit, then the remainder; a quantity at or below the largest
/// slice is one slice.
///
/// # Errors
///
/// `Error::RequestValidation` for a quantity below 1 (`qty`), a `max_slices` below 1, a slice size that cannot be
/// found ([`max_slice_size`]), a quantity that is not a whole number of lots (`qty`), or more slices than
/// `max_slices` (the message gives the count needed).
pub(crate) fn plan_slices(
    quantity: i64,
    lot_size: i64,
    freeze: Option<i64>,
    max_slice_quantity: Option<i64>,
    max_slices: u32,
) -> Result<SlicePlan, Error> {
    if quantity < 1 {
        return Err(Error::validation(
            "qty",
            "greater_than_equal",
            "quantity must be at least 1",
        ));
    }
    if max_slices < 1 {
        return Err(refusal("max_slices must be at least 1"));
    }
    let size = max_slice_size(lot_size, freeze, max_slice_quantity)?;
    if quantity % lot_size != 0 {
        return Err(Error::validation(
            "qty",
            "value_error",
            "quantity is not a whole number of lots",
        ));
    }
    // size >= lot_size >= 1 and quantity >= 1: neither division can fail.
    let (full, remainder) = (quantity / size, quantity % size);
    let count = full.saturating_add(i64::from(remainder != 0));
    match u32::try_from(full) {
        Ok(full) if count <= i64::from(max_slices) => Ok(SlicePlan {
            size,
            full,
            remainder,
        }),
        _ => Err(refusal(&format!(
            "the quantity needs {count} slices, more than max_slices {max_slices}; pass max_slices {count} or \
             more to allow it"
        ))),
    }
}

/// Refuses a disclosed quantity larger than the smallest slice (`dscqty`).
///
/// # Errors
///
/// `Error::RequestValidation` on `dscqty`.
pub(crate) fn check_disclosed(disclosed: Option<i64>, plan: &SlicePlan) -> Result<(), Error> {
    match disclosed {
        Some(d) if d > plan.smallest() => Err(Error::validation(
            "dscqty",
            "value_error",
            "disclosed quantity is larger than the smallest slice",
        )),
        _ => Ok(()),
    }
}

/// Refuses slices the client-side order limiter would always stop part-way: more than `order_rate_limit_per_minute`
/// (they could never all go out within one minute), or more than `order_rate_limit_per_second` while
/// `rate_limit_mode` is `Raise` (it never waits for the next second) or `order_rate_limit_max_wait` is below the
/// 1-second window.
///
/// # Errors
///
/// `Error::Configuration` naming the setting and saying nothing was sent.
pub(crate) fn check_rate_fit(count: usize, config: &ClientConfig) -> Result<(), Error> {
    let per_minute = config.order_rate_limit_per_minute;
    if count > usize::try_from(per_minute).unwrap_or(usize::MAX) {
        return Err(Error::configuration(&format!(
            "place_sliced_order: {count} slices are more than order_rate_limit_per_minute {per_minute}, so the \
             client-side rate limit could never send them all within one minute; nothing was sent. Raise \
             order_rate_limit_per_minute (at most 600) or send fewer slices"
        )));
    }
    let per_second = config.order_rate_limit_per_second;
    if count <= usize::try_from(per_second).unwrap_or(usize::MAX) {
        return Ok(());
    }
    let reason = if matches!(config.rate_limit_mode, RateLimitMode::Raise) {
        "rate_limit_mode Raise never waits for the next second"
    } else if config.order_rate_limit_max_wait < Duration::from_secs(1) {
        "order_rate_limit_max_wait is below the 1 second window"
    } else {
        return Ok(());
    };
    Err(Error::configuration(&format!(
        "place_sliced_order: {count} slices are more than order_rate_limit_per_second {per_second} and {reason}, so \
         the client-side rate limit would stop the order after {per_second} slices; nothing was sent. Use \
         rate_limit_mode Wait with order_rate_limit_max_wait of at least 1 second, or send fewer slices"
    )))
}

/// The up-front room check of the per-minute window (contract §5.7): `wait` is how long until every slice fits it
/// (`None`: never). Returns the wait to refuse with (a `RateLimit` error naming the minute window), or `None` when the
/// order may go ahead: it fits now, or the limiter will wait that long (`Wait` mode, within
/// `order_rate_limit_max_wait`).
pub(crate) fn room_refusal(wait: Option<Duration>, config: &ClientConfig) -> Option<Duration> {
    let Some(wait) = wait else {
        return Some(MINUTE);
    };
    let refuse = !wait.is_zero()
        && (matches!(config.rate_limit_mode, RateLimitMode::Raise)
            || wait > config.order_rate_limit_max_wait);
    refuse.then_some(wait)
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
    use crate::config::RateLimitMode;

    fn config(change: impl FnOnce(&mut ClientConfig)) -> ClientConfig {
        let mut config = ClientConfig::default();
        change(&mut config);
        config
    }

    fn message(err: &Error) -> String {
        err.to_string()
    }

    #[test]
    fn the_plan_gives_its_count_smallest_slice_and_sizes() {
        let plan = plan_slices(3965, 65, Some(1801), None, 25).unwrap();
        assert_eq!(plan.count(), 3);
        assert_eq!(plan.smallest(), 455);
        assert_eq!(plan.sizes(), vec![1755, 1755, 455]);
        let even = plan_slices(2000, 20, Some(1000), None, 25).unwrap();
        assert_eq!((even.count(), even.smallest()), (2, 1000));
    }

    #[test]
    fn the_largest_slice_is_whole_lots_within_the_freeze_quantity() {
        assert_eq!(max_slice_size(65, Some(1801), None).unwrap(), 1755);
        assert_eq!(max_slice_size(65, Some(1801), Some(650)).unwrap(), 650);
        assert_eq!(max_slice_size(65, Some(1801), Some(1820)).unwrap(), 1755);
        assert_eq!(max_slice_size(65, None, Some(130)).unwrap(), 130);
        assert!(
            max_slice_size(65, None, None)
                .unwrap_err()
                .is_request_validation()
        );
    }

    /// A huge quantity needing more slices than `max_slices` is refused before any list is built, and the message
    /// gives the count and says to pass a larger `max_slices`; it never names the quantity.
    #[test]
    fn too_many_slices_are_refused_with_the_count() {
        let err = plan_slices(45630, 65, Some(1801), None, 25).unwrap_err();
        assert!(err.is_request_validation(), "{err:?}");
        let text = message(&err);
        assert!(text.contains("26 slices"), "{text}");
        assert!(text.contains("max_slices"), "{text}");
        assert!(!text.contains("45630"), "{text}");
        let err =
            plan_slices(i64::MAX - (i64::MAX % 65), 65, Some(65), None, u32::MAX).unwrap_err();
        assert!(err.is_request_validation(), "{err:?}");
    }

    #[test]
    fn an_unknown_freeze_quantity_names_max_slice_quantity() {
        let err = plan_slices(65, 65, Some(0), None, 25).unwrap_err();
        let text = message(&err);
        assert!(text.contains("freeze quantity unknown"), "{text}");
        assert!(text.contains("max_slice_quantity"), "{text}");
    }

    #[test]
    fn a_disclosed_quantity_above_the_smallest_slice_is_refused_on_dscqty() {
        let plan = plan_slices(3965, 65, Some(1801), None, 25).unwrap();
        assert!(check_disclosed(None, &plan).is_ok());
        assert!(check_disclosed(Some(455), &plan).is_ok());
        let err = check_disclosed(Some(520), &plan).unwrap_err();
        let Error::RequestValidation(e) = &err else {
            panic!("{err:?}");
        };
        assert_eq!(e.errors[0].loc, vec!["dscqty".to_owned()]);
    }

    /// The default configuration (wait, 1 s, 10 a second, 600 a minute) sends 25 slices.
    #[test]
    fn the_default_configuration_fits_25_slices() {
        assert!(check_rate_fit(25, &ClientConfig::default()).is_ok());
        assert!(check_rate_fit(600, &ClientConfig::default()).is_ok());
    }

    #[test]
    fn more_slices_than_a_minute_allows_are_a_configuration_error() {
        let c = config(|c| {
            c.order_rate_limit_per_second = 2;
            c.order_rate_limit_per_minute = 2;
        });
        assert!(check_rate_fit(2, &c).is_ok());
        let err = check_rate_fit(3, &c).unwrap_err();
        assert!(err.is_configuration(), "{err:?}");
        let text = message(&err);
        assert!(text.contains("order_rate_limit_per_minute"), "{text}");
        assert!(text.contains("nothing was sent"), "{text}");
    }

    #[test]
    fn raise_mode_refuses_more_slices_than_a_second_allows() {
        let c = config(|c| c.rate_limit_mode = RateLimitMode::Raise);
        assert!(check_rate_fit(10, &c).is_ok());
        let err = check_rate_fit(11, &c).unwrap_err();
        assert!(err.is_configuration(), "{err:?}");
        let text = message(&err);
        assert!(text.contains("order_rate_limit_per_second"), "{text}");
        assert!(text.contains("rate_limit_mode"), "{text}");
        assert!(text.contains("nothing was sent"), "{text}");
    }

    #[test]
    fn a_max_wait_below_one_second_refuses_more_slices_than_a_second_allows() {
        let c = config(|c| c.order_rate_limit_max_wait = Duration::from_millis(999));
        assert!(check_rate_fit(10, &c).is_ok());
        let err = check_rate_fit(11, &c).unwrap_err();
        assert!(err.is_configuration(), "{err:?}");
        assert!(message(&err).contains("order_rate_limit_max_wait"));
        let c = config(|c| c.order_rate_limit_max_wait = Duration::from_secs(1));
        assert!(check_rate_fit(11, &c).is_ok());
    }

    /// No room in the minute: refused in raise mode or when the wait is above the order cap; a wait the limiter
    /// accepts lets the order go ahead.
    #[test]
    fn the_room_check() {
        let wait = config(|_| {});
        let raise = config(|c| c.rate_limit_mode = RateLimitMode::Raise);
        let ms = Duration::from_millis;
        assert_eq!(room_refusal(Some(Duration::ZERO), &wait), None);
        assert_eq!(room_refusal(Some(Duration::ZERO), &raise), None);
        assert_eq!(room_refusal(Some(ms(1000)), &wait), None);
        assert_eq!(room_refusal(Some(ms(1001)), &wait), Some(ms(1001)));
        assert_eq!(room_refusal(Some(ms(1)), &raise), Some(ms(1)));
        assert_eq!(
            room_refusal(None, &wait),
            Some(Duration::from_secs(60)),
            "never fits: refused with the window's length"
        );
    }
}
