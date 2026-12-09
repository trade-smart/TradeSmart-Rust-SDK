//! `buildup.json`: `classify_buildup` for the classification form (a non-finite or unparseable change is `None`) and
//! `buildup_from_snapshot` for the snapshot form (a blank or non-numeric value is missing); state, basis and both
//! changes exact (decimal numbers).

use super::pcr::{dec, sorted_keys};
use super::skips;
use crate::analytics::{buildup_from_snapshot, classify_buildup};
use crate::raw::RawValue;
use crate::testsupport::{load_vectors, object, string};

#[test]
fn every_case() {
    let vectors = load_vectors("buildup.json");
    assert_eq!(vectors.cases.len(), 37, "a case was added or removed");
    let (mut classified, mut snapshots) = (0, 0);
    for case in &vectors.cases {
        skips::ran("buildup.json", &case.name);
        let i = object(&case.input);
        let want = object(&case.expected);
        let state = string(want.get("state").unwrap());
        match string(i.get("function").unwrap()) {
            "classify_buildup" => {
                let got = classify_buildup(
                    i.get("price_change").and_then(dec),
                    i.get("oi_change").and_then(dec),
                );
                assert_eq!(got.as_str(), state, "{}", case.name);
                assert_eq!(sorted_keys(want), ["state"], "{}", case.name);
                classified += 1;
            }
            "buildup_from_snapshot" => {
                let RawValue::Object(snap) = i.get("snapshot").unwrap() else {
                    panic!("snapshot");
                };
                // the stream's shape: text pairs; a null is an absent key
                let fields: Vec<(String, String)> = snap
                    .keys()
                    .filter_map(|k| match snap.get(k).unwrap() {
                        RawValue::String(s) => Some((k.to_owned(), s.clone())),
                        RawValue::Number(n) => Some((k.to_owned(), n.as_str().to_owned())),
                        _ => None,
                    })
                    .collect();
                let got = buildup_from_snapshot(&fields);
                assert_eq!(got.state.as_str(), state, "{}", case.name);
                assert_eq!(got.basis, string(want.get("basis").unwrap()));
                assert_eq!(got.price_change, want.get("price_change").and_then(dec));
                assert_eq!(got.oi_change, want.get("oi_change").and_then(dec));
                assert_eq!(
                    sorted_keys(want),
                    ["basis", "oi_change", "price_change", "state"],
                    "{}",
                    case.name
                );
                snapshots += 1;
            }
            other => panic!("{}: function {other}", case.name),
        }
    }
    assert_eq!((classified, snapshots), (16, 21), "the split of the cases");
    skips::finish("buildup.json");
}
