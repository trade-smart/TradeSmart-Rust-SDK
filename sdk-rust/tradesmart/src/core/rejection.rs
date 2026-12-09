//! Known order-refusal texts (contract §4.2.2). TradeSmart sends no error code for a refusal, so the SDK recognises
//! the observed refusal texts here, in one tested list shared by every SDK
//! (`specifications/conformance/rejection_texts.json`). A marker is a specific phrase, never a single word: a false
//! positive is worse than a miss.

/// The kind of an order refusal text, as [`rejection_kind`] tells it.
///
/// New kinds are added only when TradeSmart's exact wording is known, so match with a wildcard arm.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RejectionKind {
    /// The price is outside the exchange's LPP band or circuit limits (`"price_band"`); re-pricing the order is the
    /// fix. The order calls that are refused this way return [`crate::Error::PriceBand`].
    PriceBand,
}

impl RejectionKind {
    /// The contract's name of the kind: `"price_band"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PriceBand => "price_band",
        }
    }
}

/// The upper-case markers of the observed price-band refusals:
/// - `LPP RANGE`: NSE, `17070: The Price is out of the current LPP range.` (production);
/// - `BEYOND LPP LIMIT`: BSE, `SELL ORDER PRICE [...] IS BEYOND LPP LIMIT: [...]` (production);
/// - `CHECK CIRCUIT LIMIT`: RMS, `RED:RULE:{Check circuit limit including square off order}...` (production mock
///   sessions);
/// - `BEYOND CIRCUIT LIMITS`: exchange, `LIMIT PRICE: ... BEYOND CIRCUIT LIMITS, UPPER CIRCUIT = ...` (UAT).
const PRICE_BAND_MARKERS: [&[u8]; 4] = [
    b"LPP RANGE",
    b"BEYOND LPP LIMIT",
    b"CHECK CIRCUIT LIMIT",
    b"BEYOND CIRCUIT LIMITS",
];

/// The kind of an order refusal text: [`RejectionKind::PriceBand`] when it holds an observed price-band marker
/// (`LPP RANGE`, `BEYOND LPP LIMIT`, `CHECK CIRCUIT LIMIT` or `BEYOND CIRCUIT LIMITS`, anywhere in the text, ASCII
/// letter case ignored), else `None`. An absent or empty text is `None`; it never fails.
///
/// Use it on an order-book row's rejection reason or on any error message. Only the ASCII letters `a`-`z` and `A`-`Z`
/// compare equal; every other character matches only itself, so a non-ASCII look-alike (the dotless `ı`, the long
/// `ſ`) never makes a marker.
///
/// ```
/// use tradesmart::{RejectionKind, rejection_kind};
///
/// let text = "17070: The Price is out of the current LPP range.";
/// assert_eq!(rejection_kind(Some(text)), Some(RejectionKind::PriceBand));
/// assert_eq!(rejection_kind(Some("RED:RULE:{Turnover limit}")), None);
/// assert_eq!(rejection_kind(None), None);
/// ```
pub fn rejection_kind(text: Option<&str>) -> Option<RejectionKind> {
    let bytes = text?.as_bytes();
    PRICE_BAND_MARKERS
        .iter()
        .any(|marker| contains_ascii_upper(bytes, marker))
        .then_some(RejectionKind::PriceBand)
}

/// Whether `text`, with `a`-`z` mapped to `A`-`Z` and every other byte kept, holds `marker` (upper-case ASCII). A
/// UTF-8 byte of a non-ASCII character is 0x80 or above, so it never equals a marker byte and a match never starts or
/// ends inside one.
fn contains_ascii_upper(text: &[u8], marker: &[u8]) -> bool {
    text.windows(marker.len()).any(|window| {
        window
            .iter()
            .zip(marker)
            .all(|(byte, want)| byte.to_ascii_uppercase() == *want)
    })
}

/// Whether a price-band refusal of `endpoint` is an [`crate::Error::PriceBand`]: the four order
/// calls `PlaceOrder`, `PlaceMultiOrder`, `ModifyOrder` and `ExitSNOOrder`. Every other call (GTT, OCO, iceberg,
/// `CancelOrder`) keeps [`crate::Error::OrderRejected`]. The name is matched ignoring ASCII letter case.
pub(crate) fn is_price_band_endpoint(endpoint: &str) -> bool {
    [
        "PlaceOrder",
        "PlaceMultiOrder",
        "ModifyOrder",
        "ExitSNOOrder",
    ]
    .iter()
    .any(|name| name.eq_ignore_ascii_case(endpoint))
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
    fn price_band_is_named_price_band() {
        assert_eq!(RejectionKind::PriceBand.as_str(), "price_band");
    }

    #[test]
    fn each_marker_alone_is_price_band() {
        for marker in [
            "LPP RANGE",
            "BEYOND LPP LIMIT",
            "CHECK CIRCUIT LIMIT",
            "BEYOND CIRCUIT LIMITS",
        ] {
            assert_eq!(
                rejection_kind(Some(marker)),
                Some(RejectionKind::PriceBand),
                "{marker}"
            );
            let lower = marker.to_ascii_lowercase();
            assert_eq!(
                rejection_kind(Some(&lower)),
                Some(RejectionKind::PriceBand),
                "{lower}"
            );
        }
    }

    #[test]
    fn absent_empty_and_partial_texts_are_none() {
        assert_eq!(rejection_kind(None), None);
        assert_eq!(rejection_kind(Some("")), None);
        assert_eq!(rejection_kind(Some("LPP RANG")), None);
        assert_eq!(rejection_kind(Some("BEYOND CIRCUIT LIMIT")), None);
    }

    #[test]
    fn non_ascii_look_alikes_never_match() {
        // The long s (U+017F) upper-cases to S and the dotless i (U+0131) to I under Unicode mapping; ASCII folding
        // keeps them, so they never match a marker letter.
        assert_eq!(
            rejection_kind(Some("LPP RANGE\u{17f}")),
            Some(RejectionKind::PriceBand)
        );
        assert_eq!(rejection_kind(Some("BEYOND CIRCUIT LIMIT\u{17f}")), None);
        assert_eq!(rejection_kind(Some("CHECK C\u{131}RCUIT LIMIT")), None);
        // A multi-byte character right before or after a marker does not hide it.
        assert_eq!(
            rejection_kind(Some("\u{e9}lpp range\u{e9}")),
            Some(RejectionKind::PriceBand)
        );
    }

    #[test]
    fn only_the_four_order_calls_raise_price_band() {
        for endpoint in [
            "PlaceOrder",
            "PlaceMultiOrder",
            "ModifyOrder",
            "ExitSNOOrder",
        ] {
            assert!(is_price_band_endpoint(endpoint), "{endpoint}");
            assert!(
                is_price_band_endpoint(&endpoint.to_lowercase()),
                "{endpoint}"
            );
            assert!(
                is_price_band_endpoint(&endpoint.to_uppercase()),
                "{endpoint}"
            );
        }
        for endpoint in [
            "CancelOrder",
            "PlaceGTTOrder",
            "ModifyGTTOrder",
            "PlaceOCOOrder",
            "PlaceIceBergOrder",
            "GenAcsTok",
            "Limits",
        ] {
            assert!(!is_price_band_endpoint(endpoint), "{endpoint}");
        }
    }
}
