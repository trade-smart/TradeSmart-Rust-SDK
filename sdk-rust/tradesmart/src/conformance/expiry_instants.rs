//! `expiry_instants.json`: the expiry instant of contract §10.2 (the expiry date at the exchange close in IST, or at
//! an expiry time that overrides it) and whether an option has expired at an instant. The live option chain's
//! default expiry is the nearest one whose instant is after now, so the recommended-level file runs here.

use super::skips;
use chrono::{DateTime, NaiveDate, NaiveTime};

use crate::raw::RawValue;
use crate::stream::chain_window::{expiry_instant, option_has_expired};
use crate::testsupport::{load_vectors, object, string};

#[test]
fn every_case() {
    let vectors = load_vectors("expiry_instants.json");
    assert_eq!(
        vectors.cases.len(),
        33,
        "a case was added or removed: check this test"
    );
    let mut instants = 0;
    let mut expired = 0;
    for case in &vectors.cases {
        skips::ran("expiry_instants.json", &case.name);
        let name = &case.name;
        let input = object(&case.input);
        let expected = object(&case.expected);
        let date =
            NaiveDate::parse_from_str(string(input.get("date").unwrap()), "%Y-%m-%d").unwrap();
        let exchange = string(input.get("exchange").unwrap());
        let at = match input.get("expiry_time").unwrap() {
            RawValue::Null => None,
            v => Some(NaiveTime::parse_from_str(string(v), "%H:%M").unwrap()),
        };
        match string(input.get("function").unwrap()) {
            "expiry_instant" => {
                instants += 1;
                let got = expiry_instant(exchange, date, at);
                if let Some(error) = expected.get("error") {
                    assert_eq!(string(error), "ValueError", "{name}");
                    assert_eq!(got, None, "{name}");
                    continue;
                }
                let got = got.unwrap_or_else(|| panic!("{name}: no instant"));
                assert_eq!(
                    got.to_rfc3339(),
                    string(expected.get("instant").unwrap()),
                    "{name}"
                );
            }
            "option_has_expired" => {
                expired += 1;
                let now = DateTime::parse_from_rfc3339(string(input.get("now").unwrap())).unwrap();
                let want = matches!(expected.get("expired"), Some(RawValue::Bool(true)));
                assert_eq!(
                    option_has_expired(exchange, date, at, now),
                    Some(want),
                    "{name}"
                );
            }
            other => panic!("{name}: function {other}"),
        }
    }
    assert_eq!((instants, expired), (15, 18));
    skips::finish("expiry_instants.json");
}
