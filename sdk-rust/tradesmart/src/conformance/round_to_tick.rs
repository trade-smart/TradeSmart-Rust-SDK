//! `round_to_tick.json` through [`round_to_tick`]. An input is what a Rust caller passes as a [`Decimal`]: text
//! through the contract's grammar (surrounding whitespace ignored), a JSON number through its exact text. Text outside
//! the grammar (`abc`, ``, `NaN`, `Infinity`) has no [`Decimal`]: the caller cannot even build the argument, which is
//! the vector's `ValueError`.

use super::skips;
use rust_decimal::Decimal;

use crate::core::decimal::{parse_decimal_text, plain_decimal};
use crate::core::fields::py_strip;
use crate::raw::RawValue;
use crate::round::round_to_tick;
use crate::testsupport::{load_vectors, object, string};

fn input(v: &RawValue) -> Option<Decimal> {
    match v {
        RawValue::String(s) => parse_decimal_text(py_strip(s)),
        RawValue::Number(n) => parse_decimal_text(n.as_str()),
        other => panic!("unexpected input {other:?}"),
    }
}

#[test]
fn every_case() {
    let vectors = load_vectors("round_to_tick.json");
    assert_eq!(
        vectors.cases.len(),
        20,
        "a case was added or removed: check this test"
    );
    let mut refused_by_the_type = 0;
    for case in &vectors.cases {
        skips::ran("round_to_tick.json", &case.name);
        let name = &case.name;
        let i = object(&case.input);
        let expected = object(&case.expected);
        let want_error = expected.get("error").map(string);
        let (Some(price), Some(tick)) = (
            input(i.get("price").unwrap()),
            input(i.get("tick_size").unwrap()),
        ) else {
            assert_eq!(
                want_error,
                Some("ValueError"),
                "{name}: the input is not decimal text"
            );
            refused_by_the_type += 1;
            continue;
        };
        let got = round_to_tick(price, tick);
        match want_error {
            Some(kind) => {
                assert_eq!(kind, "ValueError", "{name}");
                assert!(got.is_err(), "{name}: got {got:?}, want an error");
            }
            None => {
                let got = got.unwrap_or_else(|e| panic!("{name}: {e}"));
                assert_eq!(
                    plain_decimal(&got),
                    string(expected.get("result").unwrap()),
                    "{name}"
                );
            }
        }
    }
    assert_eq!(refused_by_the_type, 4, "abc, blank, NaN, Infinity");
    skips::finish("round_to_tick.json");
}
