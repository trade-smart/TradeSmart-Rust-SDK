//! `scrip_keys.json`: stream subscription keys. A string item is parsed with [`ScripKey`]'s `FromStr`, an
//! `[exchange, token]` pair built with [`ScripKey::new`] (the exchange through `Exchange`'s `FromStr`), then the list
//! goes through [`normalise_keys`], which the stream's subscriptions use.
//!
//! One case cannot be written in Rust and is skipped (pinned in `skips::SKIPS`): a pair whose token is a number, which
//! a [`ScripKey`] cannot hold (its token is a `String`).

use std::str::FromStr;

use super::skips;
use crate::models::Exchange;
use crate::raw::RawValue;
use crate::stream::ScripKey;
use crate::stream::scrip_key::normalise_keys;
use crate::testsupport::{load_vectors, object, string};

/// The keys of one vector input, or the first refusal.
fn keys_of(instruments: &RawValue) -> Result<Vec<String>, crate::error::Error> {
    let items: Vec<&RawValue> = match instruments {
        RawValue::String(_) => vec![instruments],
        RawValue::Array(items) => items.iter().collect(),
        other => panic!("instruments is {other:?}"),
    };
    let mut keys = Vec::new();
    for item in items {
        let key = match item {
            RawValue::String(text) => ScripKey::from_str(text)?,
            RawValue::Array(pair) => {
                let [exchange, token] = pair.as_slice() else {
                    panic!("a pair has two items: {pair:?}");
                };
                ScripKey::new(Exchange::from_str(string(exchange)).unwrap(), string(token))
            }
            other => panic!("an item is {other:?}"),
        };
        keys.push(key);
    }
    normalise_keys(&keys)
}

#[test]
fn every_case() {
    let vectors = load_vectors("scrip_keys.json");
    assert_eq!(
        vectors.cases.len(),
        16,
        "a case was added or removed: check this test"
    );
    let mut run = 0;
    for case in &vectors.cases {
        let name = &case.name;
        let instruments = object(&case.input).get("instruments").unwrap();
        let expected = object(&case.expected);
        if let Some(reason) = skips::reach("scrip_keys.json", name) {
            assert_eq!(
                expected.get("error").map(string),
                Some("RequestValidationError"),
                "{name}: {reason}"
            );
            continue;
        }
        let got = keys_of(instruments);
        match expected.get("error") {
            Some(error) => {
                assert_eq!(string(error), "RequestValidationError", "{name}");
                let err = got.unwrap_err();
                assert!(err.is_request_validation(), "{name}: {err:?}");
                assert_eq!(err.contract_name(), "RequestValidationError", "{name}");
                assert!(
                    err.to_string()
                        .starts_with("Invalid request parameters: instruments."),
                    "{name}: {err}"
                );
            }
            None => {
                let want: Vec<&str> = match expected.get("keys").unwrap() {
                    RawValue::Array(keys) => keys.iter().map(string).collect(),
                    other => panic!("{name}: keys is {other:?}"),
                };
                let got = got.unwrap_or_else(|e| panic!("{name}: {e:?}"));
                assert_eq!(got, want, "{name}");
            }
        }
        run += 1;
    }
    assert_eq!(run, 15);
    skips::finish("scrip_keys.json");
}
