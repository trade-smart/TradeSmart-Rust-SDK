//! `max_pain.json` through [`max_pain`]: the strike and the payouts exactly (compared as decimal numbers, the
//! payout keys too: `24000` and `24000.00` are one key); an absent result is `None`.

use std::collections::BTreeMap;

use rust_decimal::Decimal;

use super::pcr::{dec, snapshot, sorted_keys};
use super::skips;
use crate::analytics::max_pain;
use crate::raw::RawValue;
use crate::testsupport::{load_vectors, object};

#[test]
fn every_case() {
    let vectors = load_vectors("max_pain.json");
    assert_eq!(vectors.cases.len(), 14, "a case was added or removed");
    let mut absent = 0;
    for case in &vectors.cases {
        skips::ran("max_pain.json", &case.name);
        let snap = snapshot(object(&case.input).get("rows").unwrap());
        let got = max_pain(&snap);
        assert_eq!(got, snap.max_pain(), "{}: method differs", case.name);
        assert_eq!(
            sorted_keys(object(&case.expected)),
            ["max_pain"],
            "{}",
            case.name
        );
        let want = object(&case.expected).get("max_pain").unwrap();
        let RawValue::Object(want) = want else {
            assert_eq!(got, None, "{}", case.name);
            absent += 1;
            continue;
        };
        let got = got.unwrap_or_else(|| panic!("{}: no result", case.name));
        assert_eq!(sorted_keys(want), ["payouts", "strike"], "{}", case.name);
        assert_eq!(got.strike, dec(want.get("strike").unwrap()).unwrap());
        let RawValue::Object(payouts) = want.get("payouts").unwrap() else {
            panic!("payouts");
        };
        let expected: BTreeMap<Decimal, Decimal> = payouts
            .keys()
            .map(|k| {
                let key = dec(&RawValue::String(k.to_owned())).unwrap();
                (key, dec(payouts.get(k).unwrap()).unwrap())
            })
            .collect();
        assert_eq!(got.payouts, expected, "{}", case.name);
    }
    assert_eq!(absent, 2);
    skips::finish("max_pain.json");
}
