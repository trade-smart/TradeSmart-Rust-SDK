//! `token_expiry.json`: the 06:00 IST expiry ([`next_expiry`], [`AccessToken::new`]) and
//! [`AccessToken::is_expired`]. The `naive_datetime_is_an_error` case: an instant without an offset cannot reach
//! these functions in Rust (they take a `DateTime`), so the case checks that its text is not an instant.

use super::skips;
use chrono::{DateTime, NaiveDateTime};

use crate::auth::{AccessToken, next_expiry};
use crate::testsupport::{load_vectors, object, string};

const TOKEN: &str = "synthetic-token-0001";

#[test]
fn every_case() {
    let vectors = load_vectors("token_expiry.json");
    assert!(!vectors.cases.is_empty());
    for case in &vectors.cases {
        skips::ran("token_expiry.json", &case.name);
        let name = &case.name;
        let input = object(&case.input);
        let expected = object(&case.expected);
        let text = |key: &str| string(input.get(key).unwrap());
        match text("function") {
            "next_expiry" => {
                let issued = text("issued_at");
                if let Some(error) = expected.get("error") {
                    assert_eq!(string(error), "ValueError", "{name}");
                    assert!(DateTime::parse_from_rfc3339(issued).is_err(), "{name}");
                    assert!(
                        NaiveDateTime::parse_from_str(issued, "%Y-%m-%dT%H:%M:%S").is_ok(),
                        "{name}"
                    );
                    continue;
                }
                let issued = DateTime::parse_from_rfc3339(issued).unwrap();
                let want = string(expected.get("expires_at").unwrap());
                let got = next_expiry(&issued).unwrap();
                assert_eq!(got.to_rfc3339(), want, "{name}");
                let token = AccessToken::new(TOKEN, issued.to_utc()).unwrap();
                assert_eq!(token.expires_at().to_rfc3339(), want, "{name}");
            }
            "is_expired" => {
                let issued = DateTime::parse_from_rfc3339(text("issued_at")).unwrap();
                let token = AccessToken::new(TOKEN, issued.to_utc()).unwrap();
                let stated = DateTime::parse_from_rfc3339(text("expires_at")).unwrap();
                assert_eq!(token.expires_at(), stated, "{name}");
                let now = DateTime::parse_from_rfc3339(text("now")).unwrap().to_utc();
                let want = match expected.get("expired") {
                    Some(crate::raw::RawValue::Bool(b)) => *b,
                    other => panic!("{name}: expected.expired {other:?}"),
                };
                assert_eq!(token.is_expired(now), want, "{name}");
            }
            other => panic!("{name}: unknown function {other}"),
        }
    }
    skips::finish("token_expiry.json");
}
