//! Stream instrument keys (contract §9.2, vectors `scrip_keys.json`): `EXCH|TOKEN`, the exchange in any letter case
//! and sent upper-case, the token non-empty without `|`, `#` or whitespace, duplicates removed keeping the order.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use crate::error::Error;
use crate::models::Exchange;

/// One stream instrument: an exchange and an instrument token, written `EXCH|TOKEN` on the wire (contract §9.2).
///
/// Build one with [`ScripKey::new`], a struct literal, or by parsing `"NSE|22"` ([`FromStr`]; the exchange in any
/// letter case, surrounding whitespace ignored). A stream checks every key it is given: the exchange must be a known
/// one and the token non-empty, without `|`, `#` or whitespace; an invalid key is refused with
/// [`Error::RequestValidation`] naming the key's position (`instruments.<n>`), never its value.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ScripKey {
    /// The exchange, for example [`Exchange::Nse`].
    pub exchange: Exchange,
    /// The instrument token, for example `"22"`.
    pub token: String,
}

impl ScripKey {
    /// The key of `token` on `exchange`.
    pub fn new(exchange: Exchange, token: impl Into<String>) -> Self {
        Self {
            exchange,
            token: token.into(),
        }
    }
}

impl fmt::Display for ScripKey {
    /// `EXCH|TOKEN`, the fields as they are held.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}|{}", self.exchange.as_str(), self.token)
    }
}

impl FromStr for ScripKey {
    type Err = Error;

    /// Parses one `EXCH|TOKEN` key, split at the first `|` (`"nse|22"` is [`Exchange::Nse`] and `"22"`). A text
    /// without `|`, an unknown exchange or an invalid token is [`Error::RequestValidation`], for example
    /// `Invalid request parameters: instruments.0 (unknown exchange)`.
    fn from_str(s: &str) -> Result<Self, Error> {
        let Some((exchange, token)) = s.split_once('|') else {
            return Err(invalid_instrument(0, "expected EXCH|TOKEN"));
        };
        let key = ScripKey::new(
            Exchange::from_str(exchange).unwrap_or_else(|e| match e {}),
            token,
        );
        checked(&key, 0)?;
        Ok(key)
    }
}

/// The refusal of item `index` of an instruments argument: loc `["instruments", "<index>"]`, kind `value_error`,
/// `reason` as its message (a fixed text, never a value).
pub(crate) fn invalid_instrument(index: usize, reason: &str) -> Error {
    let position = index.to_string();
    Error::validation_at(
        &format!("Invalid request parameters: instruments.{position} ({reason})"),
        &["instruments", &position],
        "value_error",
        reason,
    )
}

/// The wire key `EXCH|TOKEN` of item `index`, or its refusal. An exchange held as an unknown value is resolved again
/// (`Exchange::Unknown("nse")` is NSE), so only a text that names no exchange is refused.
fn checked(key: &ScripKey, index: usize) -> Result<String, Error> {
    let exchange = match &key.exchange {
        Exchange::Unknown(text) => Exchange::from_str(text).unwrap_or_else(|e| match e {}),
        known => known.clone(),
    };
    if !exchange.is_known() {
        return Err(invalid_instrument(index, "unknown exchange"));
    }
    if !valid_token(&key.token) {
        return Err(invalid_instrument(index, "invalid token"));
    }
    Ok(format!("{}|{}", exchange.as_str(), key.token))
}

/// Whether `token` is non-empty and holds no `|`, `#` or whitespace (Python's `str.isspace`).
fn valid_token(token: &str) -> bool {
    !token.is_empty()
        && !token.chars().any(|c| {
            c == '|' || c == '#' || c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
        })
}

/// Checks every key and returns their `EXCH|TOKEN` wire keys, duplicates removed (the first kept) and in order
/// (contract §9.2). The first invalid key is refused, naming its position. Linear in the number of keys (the engine
/// calls it before taking its lock, but a large list must still not cost quadratic time).
pub(crate) fn normalise_keys(keys: &[ScripKey]) -> Result<Vec<String>, Error> {
    let texts = keys
        .iter()
        .enumerate()
        .map(|(index, key)| checked(key, index))
        .collect::<Result<Vec<String>, Error>>()?;
    let first: Vec<bool> = {
        let mut seen = HashSet::with_capacity(texts.len());
        texts
            .iter()
            .map(|text| seen.insert(text.as_str()))
            .collect()
    };
    Ok(texts
        .into_iter()
        .zip(first)
        .filter_map(|(text, first)| first.then_some(text))
        .collect())
}

/// The wire key of one instrument, `None` when it is invalid (a snapshot lookup).
pub(crate) fn wire_key(key: &ScripKey) -> Option<String> {
    checked(key, 0).ok()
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
    fn display_is_exch_pipe_token() {
        assert_eq!(ScripKey::new(Exchange::Nse, "22").to_string(), "NSE|22");
        assert_eq!(
            ScripKey::new(Exchange::Unknown("x".into()), "1").to_string(),
            "x|1"
        );
    }

    #[test]
    fn from_str_reads_any_case_and_padding() {
        let key: ScripKey = " nse |22".parse().unwrap();
        assert_eq!(key, ScripKey::new(Exchange::Nse, "22"));
        let key: ScripKey = "MCX|432294".parse().unwrap();
        assert_eq!(key.to_string(), "MCX|432294");
    }

    #[test]
    fn from_str_refusals_name_the_reason_and_never_the_value() {
        for (text, reason) in [
            ("NSE22", "expected EXCH|TOKEN"),
            ("XYZ|22", "unknown exchange"),
            ("NSE|", "invalid token"),
            ("NSE|2 2", "invalid token"),
            ("NSE|22#23", "invalid token"),
            ("NSE|22|23", "invalid token"),
            ("NSE|2\u{1f}2", "invalid token"),
        ] {
            let err = text.parse::<ScripKey>().unwrap_err();
            assert!(err.is_request_validation(), "{text}");
            assert_eq!(
                err.to_string(),
                format!("Invalid request parameters: instruments.0 ({reason})"),
                "{text}"
            );
            let Error::RequestValidation(e) = &err else {
                panic!()
            };
            assert_eq!(e.errors[0].loc, ["instruments", "0"]);
            assert_eq!(e.errors[0].kind, "value_error");
            assert_eq!(e.errors[0].msg, reason);
        }
    }

    #[test]
    fn normalise_names_the_failing_position() {
        let keys = [
            ScripKey::new(Exchange::Nse, "1"),
            ScripKey::new(Exchange::Unknown("XYZ".into()), "2"),
        ];
        let err = normalise_keys(&keys).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Invalid request parameters: instruments.1 (unknown exchange)"
        );
    }

    #[test]
    fn an_unknown_value_naming_an_exchange_is_resolved() {
        let keys = [ScripKey::new(Exchange::Unknown("nse".into()), "22")];
        assert_eq!(normalise_keys(&keys).unwrap(), ["NSE|22"]);
        assert_eq!(wire_key(&keys[0]).as_deref(), Some("NSE|22"));
        assert_eq!(wire_key(&ScripKey::new(Exchange::Nse, "")), None);
    }

    #[test]
    fn a_large_list_normalises_in_linear_time_keeping_the_first_of_each_duplicate() {
        // 200 000 distinct keys and as many duplicates: a quadratic de-duplication needs ~10^10 comparisons
        // (minutes); a linear one a fraction of a second, even unoptimised.
        let mut keys: Vec<ScripKey> = (0..200_000)
            .map(|n| ScripKey::new(Exchange::Nse, n.to_string()))
            .collect();
        keys.extend(
            (0..200_000)
                .rev()
                .map(|n| ScripKey::new(Exchange::Nse, n.to_string())),
        );
        let started = std::time::Instant::now();
        let wire = normalise_keys(&keys).unwrap();
        let took = started.elapsed();
        assert!(took < std::time::Duration::from_secs(5), "{took:?}");
        assert_eq!(wire.len(), 200_000);
        assert_eq!(wire[0], "NSE|0");
        assert_eq!(wire[199_999], "NSE|199999");
    }
}
