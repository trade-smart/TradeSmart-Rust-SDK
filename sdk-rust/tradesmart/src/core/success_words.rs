//! The per-endpoint success words of contract §4.2.1. Only the documented or the observed word is a success:
//! - the three GTT and three OCO writes succeed on their word compared ignoring letter case only (nothing trimmed or
//!   normalised) and need a non-blank string `al_id` and no `emsg` other than a blank string; both cancels succeed on
//!   the observed `OI deleted` (the documented `Oi delete success` is an unknown outcome);
//! - `Invalid Oi` (the same comparison) on the GTT and OCO modify and cancel is a definite failure;
//! - the three iceberg writes succeed on the string `true`, exact, and `false` is their definite failure;
//! - every other endpoint succeeds only on `Ok`, exact.
//!
//! A call reaches classification with the canonical spelling (`PlaceGTTOrder`) through the request names or a typed
//! method; the names are still matched ignoring ASCII letter case, so another spelling never loses its own words.

use crate::raw::RawValue;

/// The success word of every endpoint without its own.
pub(crate) const STAT_OK: &str = "Ok";
/// The definite failure word of every endpoint.
pub(crate) const STAT_NOT_OK: &str = "Not_Ok";
/// The definite failure word of the GTT and OCO modify and cancel, and that error's message.
pub(crate) const STAT_INVALID_OI: &str = "Invalid Oi";
/// The definite failure word of the iceberg writes (exact).
pub(crate) const STAT_ICEBERG_FALSE: &str = "false";
/// The field a GTT or OCO write's success reply must carry as a non-blank string.
pub(crate) const ALERT_ID_FIELD: &str = "al_id";

/// What classification needs to know about an endpoint's own words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SuccessRule {
    /// The success `stat`.
    pub(crate) word: &'static str,
    /// Compare [`SuccessRule::word`] ignoring letter case only (the GTT and OCO writes).
    pub(crate) fold_case: bool,
    /// The field a success must carry as a non-blank string (`al_id` for the GTT and OCO writes).
    pub(crate) ack_field: Option<&'static str>,
    /// [`STAT_INVALID_OI`] is a definite failure (the GTT and OCO modify and cancel).
    pub(crate) invalid_oi: bool,
    /// [`STAT_ICEBERG_FALSE`] is a definite failure (the iceberg writes).
    pub(crate) iceberg: bool,
}

impl SuccessRule {
    /// Whether the endpoint has a success word of its own (the GTT, OCO and iceberg writes): such an endpoint
    /// acknowledges with an object, so a JSON array is never its answer, and it never gives the empty signal.
    pub(crate) fn own_words(&self) -> bool {
        self.word != STAT_OK
    }

    /// Whether `stat` (the reply's `stat`, if any) is the success word; a `stat` that is not a string never is.
    pub(crate) fn is_success(&self, stat: Option<&RawValue>) -> bool {
        let Some(RawValue::String(text)) = stat else {
            return false;
        };
        if self.fold_case {
            fold_word(text) == fold_word(self.word)
        } else {
            text == self.word
        }
    }

    /// Whether `stat` is the definite failure word [`STAT_INVALID_OI`] of this endpoint.
    pub(crate) fn is_invalid_oi(&self, stat: Option<&RawValue>) -> bool {
        match stat {
            Some(RawValue::String(text)) if self.invalid_oi => {
                fold_word(text) == fold_word(STAT_INVALID_OI)
            }
            _ => false,
        }
    }
}

/// A GTT or OCO write: its word ignoring letter case, an `al_id`, and `Invalid Oi` when `invalid_oi`.
const fn alert_write(word: &'static str, invalid_oi: bool) -> SuccessRule {
    SuccessRule {
        word,
        fold_case: true,
        ack_field: Some(ALERT_ID_FIELD),
        invalid_oi,
        iceberg: false,
    }
}

/// The rule of every iceberg write.
const ICEBERG_WRITE: SuccessRule = SuccessRule {
    word: "true",
    fold_case: false,
    ack_field: None,
    invalid_oi: false,
    iceberg: true,
};

/// The rule of every endpoint without a word of its own.
const OK_RULE: SuccessRule = SuccessRule {
    word: STAT_OK,
    fold_case: false,
    ack_field: None,
    invalid_oi: false,
    iceberg: false,
};

/// The endpoints with words of their own, by canonical name.
const OWN_WORDS: [(&str, SuccessRule); 9] = [
    ("PlaceGTTOrder", alert_write("Oi created", false)),
    ("ModifyGTTOrder", alert_write("Oi replaced", true)),
    ("CancelGTTOrder", alert_write("OI deleted", true)),
    ("PlaceOCOOrder", alert_write("OI created", false)),
    ("ModifyOCOOrder", alert_write("OI replaced", true)),
    ("CancelOCOOrder", alert_write("OI deleted", true)),
    ("PlaceIceBergOrder", ICEBERG_WRITE),
    ("ModifyIceBergOrder", ICEBERG_WRITE),
    ("CancelIceBergOrder", ICEBERG_WRITE),
];

/// The rule of an endpoint name, matched ignoring ASCII letter case (so another spelling of a GTT write still needs
/// its own word, never `Ok`); any other name answers `Ok`.
pub(crate) fn success_rule(endpoint: &str) -> SuccessRule {
    OWN_WORDS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(endpoint))
        .map_or(OK_RULE, |(_, rule)| *rule)
}

/// The read that tells what an ambiguous call did: `pending_gtts()` for the GTT and OCO writes, else `orders()`
/// (the contract's words, as the outcome log uses them).
pub(crate) fn check_hint(endpoint: &str) -> &'static str {
    if success_rule(endpoint).ack_field == Some(ALERT_ID_FIELD) {
        "pending_gtts()"
    } else {
        "orders()"
    }
}

/// Case folding for comparing against an ASCII word: equal to Python's `str.casefold()` whenever that result is
/// ASCII. ASCII letters are lower-cased, and the non-ASCII characters whose Python case fold is pure ASCII expand
/// (the sharp s in both cases, the long s, the Kelvin sign and the ff, fi, fl, ffi, ffl and st ligatures). Any other
/// character is kept: its Python fold is not ASCII, so it cannot match an ASCII word either way. Not a general
/// Unicode case fold.
pub(crate) fn fold_word(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            'A'..='Z' => out.push(c.to_ascii_lowercase()),
            '\u{df}' | '\u{1e9e}' => out.push_str("ss"),
            '\u{17f}' => out.push('s'),
            '\u{212a}' => out.push('k'),
            '\u{fb00}' => out.push_str("ff"),
            '\u{fb01}' => out.push_str("fi"),
            '\u{fb02}' => out.push_str("fl"),
            '\u{fb03}' => out.push_str("ffi"),
            '\u{fb04}' => out.push_str("ffl"),
            '\u{fb05}' | '\u{fb06}' => out.push_str("st"),
            _ => out.push(c),
        }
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

    fn rule(word: &'static str, ack: bool, invalid_oi: bool) -> SuccessRule {
        SuccessRule {
            word,
            fold_case: true,
            ack_field: ack.then_some("al_id"),
            invalid_oi,
            iceberg: false,
        }
    }

    #[test]
    fn rule_of_every_write_with_its_own_word() {
        let iceberg = SuccessRule {
            word: "true",
            fold_case: false,
            ack_field: None,
            invalid_oi: false,
            iceberg: true,
        };
        let ok = SuccessRule {
            word: "Ok",
            fold_case: false,
            ack_field: None,
            invalid_oi: false,
            iceberg: false,
        };
        let table = [
            (
                "PlaceGTTOrder",
                rule("Oi created", true, false),
                "pending_gtts()",
            ),
            (
                "ModifyGTTOrder",
                rule("Oi replaced", true, true),
                "pending_gtts()",
            ),
            (
                "CancelGTTOrder",
                rule("OI deleted", true, true),
                "pending_gtts()",
            ),
            (
                "PlaceOCOOrder",
                rule("OI created", true, false),
                "pending_gtts()",
            ),
            (
                "ModifyOCOOrder",
                rule("OI replaced", true, true),
                "pending_gtts()",
            ),
            (
                "CancelOCOOrder",
                rule("OI deleted", true, true),
                "pending_gtts()",
            ),
            ("PlaceIceBergOrder", iceberg, "orders()"),
            ("ModifyIceBergOrder", iceberg, "orders()"),
            ("CancelIceBergOrder", iceberg, "orders()"),
            ("PlaceOrder", ok, "orders()"),
            ("Limits", ok, "orders()"),
            // Any letter case of a name has its own words.
            (
                "placegttorder",
                rule("Oi created", true, false),
                "pending_gtts()",
            ),
            (
                "CANCELOCOORDER",
                rule("OI deleted", true, true),
                "pending_gtts()",
            ),
            ("placeicebergorder", iceberg, "orders()"),
            ("placeorder", ok, "orders()"),
        ];
        for (endpoint, want, hint) in table {
            assert_eq!(success_rule(endpoint), want, "{endpoint}");
            assert_eq!(check_hint(endpoint), hint, "{endpoint}");
        }
    }

    #[test]
    fn fold_word_matches_python_casefold_where_it_is_ascii() {
        let cases = [
            ("OI Created", "oi created"),
            ("Stra\u{df}e", "strasse"),
            ("\u{1e9e}", "ss"),
            ("\u{17f}", "s"),
            ("\u{212a}", "k"),
            (
                "\u{fb00}\u{fb01}\u{fb02}\u{fb03}\u{fb04}\u{fb05}\u{fb06}",
                "fffiflffifflstst",
            ),
            // Python folds U+0130 to i + U+0307: never an ASCII word, so it is kept.
            ("\u{130}", "\u{130}"),
            ("\u{c9}t\u{e9}", "\u{c9}t\u{e9}"),
            (" Oi created ", " oi created "),
        ];
        for (input, want) in cases {
            assert_eq!(fold_word(input), want, "{input:?}");
        }
    }

    #[test]
    fn success_and_invalid_oi_need_a_string_stat() {
        let modify = success_rule("ModifyGTTOrder");
        let s = |t: &str| RawValue::String(t.to_owned());
        assert!(modify.is_success(Some(&s("OI REPLACED"))));
        assert!(modify.is_success(Some(&s("Oi replaced"))));
        assert!(!modify.is_success(Some(&s("Oi replaced "))));
        assert!(!modify.is_success(Some(&RawValue::Bool(true))));
        assert!(!modify.is_success(None));
        assert!(modify.is_invalid_oi(Some(&s("iNVALID oI"))));
        assert!(!modify.is_invalid_oi(Some(&s("Invalid Oi "))));
        assert!(!modify.is_invalid_oi(None));
        assert!(!success_rule("PlaceOCOOrder").is_invalid_oi(Some(&s("Invalid Oi"))));
        let iceberg = success_rule("PlaceIceBergOrder");
        assert!(iceberg.is_success(Some(&s("true"))));
        assert!(!iceberg.is_success(Some(&s("True"))));
        let ok = success_rule("PlaceOrder");
        assert!(ok.is_success(Some(&s("Ok"))));
        assert!(!ok.is_success(Some(&s("OK"))));
    }
}
