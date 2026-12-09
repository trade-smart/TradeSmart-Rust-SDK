//! `checksum.json`: the `GenAcsTok` checksum through [`compute_checksum`].

use super::skips;
use crate::auth::compute_checksum;
use crate::testsupport::{load_vectors, object, string};

#[test]
fn every_case() {
    let vectors = load_vectors("checksum.json");
    assert!(!vectors.cases.is_empty());
    for case in &vectors.cases {
        skips::ran("checksum.json", &case.name);
        let input = object(&case.input);
        let expected = object(&case.expected);
        let part = |key: &str| string(input.get(key).unwrap());
        let (app_key, secret_key, code) = (part("app_key"), part("secret_key"), part("code"));
        let got = compute_checksum(app_key, secret_key, code);
        if let Some(error) = expected.get("error") {
            assert_eq!(string(error), "ConfigurationError", "{}", case.name);
            let err = got.unwrap_err();
            assert!(err.is_configuration(), "{}: {err:?}", case.name);
            let out = format!("{err} {err:?}");
            for p in [app_key, secret_key, code] {
                assert!(p.is_empty() || !out.contains(p), "{}: {out}", case.name);
            }
            continue;
        }
        let want = string(expected.get("checksum").unwrap());
        assert_eq!(
            got.unwrap_or_else(|e| panic!("{}: {e}", case.name)),
            want,
            "{}",
            case.name
        );
    }
    skips::finish("checksum.json");
}
