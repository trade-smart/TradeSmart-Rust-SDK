//! Snapshots (contract §9.3): per `e|tk`, the latest value of every field (all keys except `t`) of the `tk`, `tf`,
//! `dk` and `df` messages, merged in arrival order. The reader updates them before the message is delivered; any
//! thread reads a copy. Values are the exact wire text: a string as itself, a number as its text, any other value as
//! compact JSON; the value of a secret key is `***` (as in `raw()`).

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use chrono::{DateTime, Utc};

use crate::core::json::parse_json;
use crate::core::redact::{MASK, is_sensitive_key};
use crate::models::support::{ObjectTokens, Scalar, masked};
use crate::raw::RawValue;

/// The merged fields of one instrument, in the order they were first seen.
#[derive(Debug, Default)]
struct Entry {
    fields: Vec<(String, String)>,
    index: HashMap<String, usize>,
    /// The receive instant of the last touchline message of a key a live option chain holds (`None` until one).
    touched: Option<DateTime<Utc>>,
}

impl Entry {
    /// Sets `key` to `value` (in place when it exists: no allocation for a value that fits).
    fn set(&mut self, key: &str, value: &str) {
        if let Some(slot) = self.index.get(key).and_then(|&i| self.fields.get_mut(i)) {
            slot.1.clear();
            slot.1.push_str(value);
            return;
        }
        self.index.insert(key.to_owned(), self.fields.len());
        self.fields.push((key.to_owned(), value.to_owned()));
    }
}

#[derive(Debug, Default)]
struct Store {
    entries: HashMap<String, Entry>,
    /// The `e|tk` key being looked up (reused: an existing instrument costs no allocation).
    scratch: String,
}

/// The merged fields of one instrument and its recorded receive instant ([`Snapshots::get_timed`]).
pub(crate) type Timed = (Vec<(String, String)>, Option<DateTime<Utc>>);

/// The snapshots of one stream. Safe to share between threads.
#[derive(Debug, Default)]
pub(crate) struct Snapshots {
    store: Mutex<Store>,
}

impl Snapshots {
    /// Merges the fields of one `tk`/`tf`/`dk`/`df` frame into the snapshot of `exchange|token` (the message's
    /// `e` and `tk`); a message without both changes nothing.
    #[cfg(test)]
    pub(crate) fn update(&self, exchange: Option<&str>, token: Option<&str>, frame: &[u8]) {
        self.update_at(exchange, token, frame, None);
    }

    /// [`Snapshots::update`], also recording `at` as the instrument's receive instant when given (a touchline message
    /// of a key a live option chain holds), so [`Snapshots::get_timed`] reads the values and the instant together.
    pub(crate) fn update_at(
        &self,
        exchange: Option<&str>,
        token: Option<&str>,
        frame: &[u8],
        at: Option<DateTime<Utc>>,
    ) {
        let (Some(exchange), Some(token)) = (exchange, token) else {
            return;
        };
        if exchange.is_empty() || token.is_empty() {
            return;
        }
        let mut store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
        let Store { entries, scratch } = &mut *store;
        scratch.clear();
        scratch.push_str(exchange);
        scratch.push('|');
        scratch.push_str(token);
        if !entries.contains_key(scratch.as_str()) {
            entries.insert(scratch.clone(), Entry::default());
        }
        let Some(entry) = entries.get_mut(scratch.as_str()) else {
            return;
        };
        if !merge_flat(entry, frame) {
            merge_tree(entry, frame);
        }
        if at.is_some() {
            entry.touched = at;
        }
    }

    /// A copy of the merged fields of `key` and the receive instant [`Snapshots::update_at`] last recorded, read
    /// together; `None` when the instrument was never seen.
    pub(crate) fn get_timed(&self, key: &str) -> Option<Timed> {
        let store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
        store
            .entries
            .get(key)
            .map(|entry| (entry.fields.clone(), entry.touched))
    }

    /// A copy of the merged fields of `key` (`EXCH|TOKEN`), in the order first seen; `None` when the instrument was
    /// never seen.
    pub(crate) fn get(&self, key: &str) -> Option<Vec<(String, String)>> {
        let store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
        store.entries.get(key).map(|entry| entry.fields.clone())
    }
}

/// Merges a flat frame (scalar values only) straight from its tokens, with no tree and no allocation for fields
/// already known. `false` when the frame holds a boolean, an array or an object, or is not one valid JSON object:
/// the caller then merges it through the tree, which sets every field again in the same order, so the fields this
/// pass may have set already end the same.
fn merge_flat(entry: &mut Entry, frame: &[u8]) -> bool {
    let Ok(mut reader) = ObjectTokens::open(frame) else {
        return false;
    };
    loop {
        let (key, value) = match reader.next_entry() {
            Ok(Some(pair)) => pair,
            Ok(None) => return true,
            Err(_) => return false,
        };
        if key == "t" {
            continue;
        }
        match value {
            Scalar::Bool | Scalar::Container => return false,
            _ if is_sensitive_key(&key) => entry.set(&key, MASK),
            Scalar::Str(s) => entry.set(&key, &s),
            Scalar::Num(n) => entry.set(&key, n),
            Scalar::Null => entry.set(&key, "null"),
        }
    }
}

/// Merges any frame through its JSON tree (secrets masked at every depth); a frame that is not an object changes
/// nothing.
fn merge_tree(entry: &mut Entry, frame: &[u8]) {
    let Ok(RawValue::Object(object)) = parse_json(frame) else {
        return;
    };
    for (key, value) in masked(object).iter() {
        if key == "t" {
            continue;
        }
        match value {
            RawValue::String(s) => entry.set(key, s),
            RawValue::Number(n) => entry.set(key, n.as_str()),
            other => entry.set(key, &other.to_json_string()),
        }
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

    fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn an_ack_then_feeds_merge_field_by_field_in_first_seen_order() {
        let s = Snapshots::default();
        s.update(
            Some("NSE"),
            Some("22"),
            br#"{"t":"tk","e":"NSE","tk":"22","lp":"1156.00","v":"819881","pc":"0.30"}"#,
        );
        s.update(
            Some("NSE"),
            Some("22"),
            br#"{"t":"tf","e":"NSE","tk":"22","lp":"1156.50","bp1":"1156.00"}"#,
        );
        s.update(
            Some("NSE"),
            Some("22"),
            br#"{"t":"tf","e":"NSE","tk":"22","v":819900}"#,
        );
        assert_eq!(
            s.get("NSE|22").unwrap(),
            pairs(&[
                ("e", "NSE"),
                ("tk", "22"),
                ("lp", "1156.50"),
                ("v", "819900"),
                ("pc", "0.30"),
                ("bp1", "1156.00"),
            ])
        );
        assert_eq!(s.get("NSE|23"), None);
    }

    #[test]
    fn depth_and_touchline_share_one_snapshot_per_instrument() {
        let s = Snapshots::default();
        s.update(
            Some("NFO"),
            Some("1"),
            br#"{"t":"dk","e":"NFO","tk":"1","bq1":"4"}"#,
        );
        s.update(
            Some("NFO"),
            Some("1"),
            br#"{"t":"tf","e":"NFO","tk":"1","lp":"9"}"#,
        );
        s.update(
            Some("NFO"),
            Some("1"),
            br#"{"t":"df","e":"NFO","tk":"1","bq1":"5"}"#,
        );
        assert_eq!(
            s.get("NFO|1").unwrap(),
            pairs(&[("e", "NFO"), ("tk", "1"), ("bq1", "5"), ("lp", "9")])
        );
    }

    #[test]
    fn a_message_without_exchange_or_token_changes_nothing() {
        let s = Snapshots::default();
        s.update(None, Some("22"), br#"{"t":"tf","tk":"22","lp":"1"}"#);
        s.update(Some("NSE"), None, br#"{"t":"tf","e":"NSE","lp":"1"}"#);
        s.update(
            Some(""),
            Some("22"),
            br#"{"t":"tf","e":"","tk":"22","lp":"1"}"#,
        );
        assert_eq!(s.get("NSE|22"), None);
        assert_eq!(s.get("|22"), None);
    }

    #[test]
    fn secrets_are_masked_and_other_values_kept_as_wire_text() {
        let s = Snapshots::default();
        s.update(
            Some("NSE"),
            Some("22"),
            br#"{"t":"tk","e":"NSE","tk":"22","susertoken":"abc","x":null,"esc":"a\"b"}"#,
        );
        assert_eq!(
            s.get("NSE|22").unwrap(),
            pairs(&[
                ("e", "NSE"),
                ("tk", "22"),
                ("susertoken", "***"),
                ("x", "null"),
                ("esc", "a\"b"),
            ])
        );
        // A frame with a boolean or a container goes through the tree: compact JSON, secrets masked at any depth.
        s.update(
            Some("NSE"),
            Some("22"),
            br#"{"t":"tf","e":"NSE","tk":"22","ok":true,"n":{"accesstoken":"z","a":[1,"b"]},"lp":"5"}"#,
        );
        let got = s.get("NSE|22").unwrap();
        let find = |k: &str| got.iter().find(|(key, _)| key == k).unwrap().1.clone();
        assert_eq!(find("ok"), "true");
        assert_eq!(find("n"), r#"{"accesstoken":"***","a":[1,"b"]}"#);
        assert_eq!(find("lp"), "5");
        assert!(!got.iter().any(|(k, _)| k == "t"));
    }

    #[test]
    fn a_returned_snapshot_is_a_copy() {
        let s = Snapshots::default();
        s.update(
            Some("NSE"),
            Some("22"),
            br#"{"t":"tk","e":"NSE","tk":"22","lp":"1"}"#,
        );
        let mut copy = s.get("NSE|22").unwrap();
        copy.clear();
        assert_eq!(s.get("NSE|22").unwrap().len(), 3);
    }
}
