//! Request names (contract §2.5): the canonical spelling of an endpoint name, whether it changes state and its
//! client-side rate group (§3.4).

use crate::core::fields::py_strip;
use crate::error::Error;

/// A client-side rate group (contract §3.4). Each client keeps its own windows per group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum RateGroup {
    /// `PlaceOrder`, `PlaceMultiOrder`, `ModifyOrder`, `CancelOrder`, `ExitSNOOrder` (not the GTT, OCO and iceberg
    /// calls).
    Orders,
    /// `GetQuotes`, `GetQuotesMultiple`.
    Quotes,
    /// `TPSeries`.
    TpSeries,
    /// `GetOptionChain`.
    OptionChain,
}

impl RateGroup {
    /// The contract's name of the group, as the refusal message names it (`client-side rate limit for orders`).
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Orders => "orders",
            Self::Quotes => "quotes",
            Self::TpSeries => "tpseries",
            Self::OptionChain => "option_chain",
        }
    }
}

/// The names the safety and rate-limit rules know, in their documented spelling: the state-changing names
/// (`PlaceOrder`, `PlaceMultiOrder`, `ModifyOrder`, `CancelOrder`, `ExitSNOOrder`, `GenAcsTok`, the GTT, OCO and
/// iceberg writes) and the rate-limited reads.
const KNOWN: [(&str, bool, Option<RateGroup>); 19] = [
    ("PlaceOrder", true, Some(RateGroup::Orders)),
    ("PlaceMultiOrder", true, Some(RateGroup::Orders)),
    ("ModifyOrder", true, Some(RateGroup::Orders)),
    ("CancelOrder", true, Some(RateGroup::Orders)),
    ("ExitSNOOrder", true, Some(RateGroup::Orders)),
    ("GenAcsTok", true, None),
    ("PlaceGTTOrder", true, None),
    ("ModifyGTTOrder", true, None),
    ("CancelGTTOrder", true, None),
    ("PlaceOCOOrder", true, None),
    ("ModifyOCOOrder", true, None),
    ("CancelOCOOrder", true, None),
    ("PlaceIceBergOrder", true, None),
    ("ModifyIceBergOrder", true, None),
    ("CancelIceBergOrder", true, None),
    ("GetQuotes", false, Some(RateGroup::Quotes)),
    ("GetQuotesMultiple", false, Some(RateGroup::Quotes)),
    ("TPSeries", false, Some(RateGroup::TpSeries)),
    ("GetOptionChain", false, Some(RateGroup::OptionChain)),
];

/// What the safety and rate-limit rules know about an endpoint name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RequestName<'a> {
    /// The name to send: the documented spelling of a known name, else the trimmed name as given.
    pub(crate) endpoint: &'a str,
    /// Whether the name itself changes state (never retried); a caller may still mark any call state-changing.
    pub(crate) state_changing: bool,
    /// The client-side rate group, `None` for none.
    pub(crate) rate_group: Option<RateGroup>,
}

/// Normalises a `request()` endpoint name: surrounding whitespace (as Python's `str.strip()` sees it), then
/// surrounding slashes are removed, and the rest must be ASCII letters only. A known name matches ignoring letter
/// case and takes its documented spelling (`" /placeorder/ "` is `PlaceOrder`), so the safety and rate-limit rules
/// cannot be bypassed by another spelling; any other name is kept as given (`limits` stays `limits`). A name that is
/// not ASCII letters is a [`Error::Configuration`] that does not repeat the name.
pub(crate) fn canonical_request_name(name: &str) -> Result<RequestName<'_>, Error> {
    let trimmed = py_strip(name).trim_matches('/');
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(Error::configuration(
            "endpoint must be a TradeSmart endpoint name made of ASCII letters only (for example Limits), \
             without slashes, dots or spaces",
        ));
    }
    let known = KNOWN
        .iter()
        .find(|(endpoint, _, _)| endpoint.eq_ignore_ascii_case(trimmed));
    Ok(match known {
        Some(&(endpoint, state_changing, rate_group)) => RequestName {
            endpoint,
            state_changing,
            rate_group,
        },
        None => RequestName {
            endpoint: trimmed,
            state_changing: false,
            rate_group: None,
        },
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

    const STATE_CHANGING: [&str; 15] = [
        "PlaceOrder",
        "PlaceMultiOrder",
        "ModifyOrder",
        "CancelOrder",
        "ExitSNOOrder",
        "GenAcsTok",
        "PlaceGTTOrder",
        "ModifyGTTOrder",
        "CancelGTTOrder",
        "PlaceOCOOrder",
        "ModifyOCOOrder",
        "CancelOCOOrder",
        "PlaceIceBergOrder",
        "ModifyIceBergOrder",
        "CancelIceBergOrder",
    ];

    #[test]
    fn every_never_retry_name_is_state_changing_in_any_case() {
        for name in STATE_CHANGING {
            for spelling in [name.to_owned(), name.to_lowercase(), name.to_uppercase()] {
                let got = canonical_request_name(&spelling).unwrap();
                assert_eq!(got.endpoint, name, "{spelling}");
                assert!(got.state_changing, "{spelling}");
            }
        }
        for name in [
            "GetQuotes",
            "GetQuotesMultiple",
            "TPSeries",
            "GetOptionChain",
            "Limits",
            "OrderBook",
        ] {
            assert!(
                !canonical_request_name(name).unwrap().state_changing,
                "{name}"
            );
        }
    }

    #[test]
    fn rate_groups_follow_section_3_4() {
        let group = |name: &str| canonical_request_name(name).unwrap().rate_group;
        for name in [
            "PlaceOrder",
            "PlaceMultiOrder",
            "ModifyOrder",
            "CancelOrder",
            "ExitSNOOrder",
        ] {
            assert_eq!(group(name), Some(RateGroup::Orders), "{name}");
        }
        assert_eq!(group("getquotes"), Some(RateGroup::Quotes));
        assert_eq!(group("GETQUOTESMULTIPLE"), Some(RateGroup::Quotes));
        assert_eq!(group("tpseries"), Some(RateGroup::TpSeries));
        assert_eq!(group("getoptionchain"), Some(RateGroup::OptionChain));
        for name in STATE_CHANGING
            .iter()
            .skip(5)
            .chain(&["Limits", "GetPendingGTTOrder"])
        {
            assert_eq!(group(name), None, "{name}");
        }
        assert_eq!(
            [
                RateGroup::Orders,
                RateGroup::Quotes,
                RateGroup::TpSeries,
                RateGroup::OptionChain
            ]
            .map(RateGroup::name),
            ["orders", "quotes", "tpseries", "option_chain"]
        );
    }

    #[test]
    fn python_whitespace_then_slashes_are_stripped() {
        let got = canonical_request_name("\u{a0}\t/placeorder//\n").unwrap();
        assert_eq!(got.endpoint, "PlaceOrder");
        assert_eq!(got.rate_group, Some(RateGroup::Orders));
        // An unknown name keeps its case, trimmed.
        assert_eq!(
            canonical_request_name(" /limits/ ").unwrap().endpoint,
            "limits"
        );
        // Whitespace inside the slashes is not trimmed again.
        assert!(canonical_request_name("/ PlaceOrder/").is_err());
    }

    #[test]
    fn a_refused_name_is_a_configuration_error_that_names_no_input() {
        for name in [
            "Place.Order",
            "secret-token-123",
            "",
            " / ",
            "Pläce",
            "PlaceOrder2",
            "api/PlaceOrder",
        ] {
            let err = canonical_request_name(name).unwrap_err();
            assert!(err.is_configuration(), "{name:?}: {err:?}");
            if name.trim().len() >= 3 {
                let shown = format!("{err} {err:?}");
                assert!(!shown.contains(name), "{shown}");
            }
        }
    }
}
