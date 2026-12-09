//! `slice_plan.json`: every case through the planner (`plan_slices`, before anything is sent): the slices, or the
//! refusal (`Error::RequestValidation`, the contract's `ValueError`). The exchange does not change the sizing (the
//! rule is the same on every exchange, MCX included) and the Rust planner does not take it.
//!
//! Three cases cannot be written in Rust and are skipped (pinned in `skips::SKIPS`): a quantity or `max_slices` of a
//! JSON type the parameter's Rust type cannot hold (a fraction or a boolean).

use super::skips;
use crate::core::slice_plan::plan_slices;
use crate::raw::{RawObject, RawValue};
use crate::testsupport::{load_vectors, object};

/// The integer at `key`, `None` for null; a panic for anything else (a skipped case's type).
fn int(input: &RawObject, key: &str) -> Option<i64> {
    match input.get(key) {
        Some(RawValue::Null) => None,
        Some(RawValue::Number(n)) => Some(
            n.as_str()
                .parse()
                .unwrap_or_else(|e| panic!("{key} {n:?}: {e}")),
        ),
        other => panic!("{key} is {other:?}"),
    }
}

#[test]
fn slice_plan_vectors() {
    let file = load_vectors("slice_plan.json");
    let (mut plans, mut refusals, mut skipped) = (0, 0, 0);
    for case in &file.cases {
        let input = object(&case.input);
        if skips::reach("slice_plan.json", &case.name).is_some() {
            // Pinned: the skipped case is still a refusal of a type Rust cannot hold.
            let types: Vec<_> = ["quantity", "max_slices"]
                .iter()
                .filter_map(|k| input.get(k))
                .filter(|v| match v {
                    RawValue::Bool(_) => true,
                    RawValue::Number(n) => n.as_str().parse::<i64>().is_err(),
                    _ => false,
                })
                .collect();
            assert_eq!(types.len(), 1, "{}: {input:?}", case.name);
            assert!(
                matches!(&case.expected, RawValue::Object(o) if o.get("error").is_some()),
                "{}",
                case.name
            );
            skipped += 1;
            continue;
        }
        let quantity = int(input, "quantity").unwrap();
        let lot_size = int(input, "lot_size").unwrap();
        let freeze = int(input, "freeze_quantity");
        let max_slice_quantity = int(input, "max_slice_quantity");
        let max_slices = u32::try_from(int(input, "max_slices").unwrap()).unwrap();
        let got = plan_slices(quantity, lot_size, freeze, max_slice_quantity, max_slices);
        match &case.expected {
            RawValue::Array(want) => {
                let want: Vec<i64> = want
                    .iter()
                    .map(|v| match v {
                        RawValue::Number(n) => n.as_str().parse().unwrap(),
                        other => panic!("{other:?}"),
                    })
                    .collect();
                let plan = got.unwrap_or_else(|e| panic!("{}: {e:?}", case.name));
                assert_eq!(plan.sizes(), want, "{}", case.name);
                assert_eq!(plan.count(), want.len(), "{}", case.name);
                assert_eq!(
                    plan.smallest(),
                    want.iter().copied().min().unwrap(),
                    "{}",
                    case.name
                );
                plans += 1;
            }
            RawValue::Object(o) => {
                assert!(
                    matches!(o.get("error"), Some(RawValue::String(s)) if s.as_str() == "ValueError"),
                    "{}",
                    case.name
                );
                let err = got
                    .err()
                    .unwrap_or_else(|| panic!("{}: planned", case.name));
                assert!(err.is_request_validation(), "{}: {err:?}", case.name);
                refusals += 1;
            }
            other => panic!("{}: expected {other:?}", case.name),
        }
    }
    assert_eq!(file.cases.len(), 41);
    assert_eq!(
        (plans, refusals, skipped),
        (22, 16, skips::count("slice_plan.json"))
    );
    skips::finish("slice_plan.json");
}
