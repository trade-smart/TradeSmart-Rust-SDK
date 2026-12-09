//! `oco_rows.json`: OCO rows of `pending_gtts()` (a `Gtt`) and `triggered_gtts()` (a `TriggeredGtt`) parsed with the
//! models' own parsers, then the legs, the trigger list and the readers `is_oco`, `stop_loss` and `target`. Decimal
//! strings compare as decimal numbers (`decimal_abs` 0). A Rust list is never absent, so the vector's `null` trigger
//! list (a list that failed to parse) is an empty `Vec`.

use super::skips;
use bytes::Bytes;
use rust_decimal::Decimal;

use crate::models::support::ParseContext;
use crate::models::{Gtt, OcoLegRow, OcoSide, OcoTrigger, TriggeredGtt};
use crate::raw::{RawObject, RawValue};
use crate::testsupport::{load_vectors, object, string};

/// The fields the vector compares, read from either row type.
struct Row {
    alert_id: Option<String>,
    is_oco: bool,
    first: Option<OcoLegRow>,
    second: Option<OcoLegRow>,
    triggers: Vec<OcoTrigger>,
    stop_loss: Option<OcoSide>,
    target: Option<OcoSide>,
}

fn parse(list: &str, row: &RawValue) -> Row {
    let mut pc = ParseContext::new();
    match list {
        "pending" => {
            let g = Gtt::parse(row, &Bytes::new(), &mut pc).unwrap();
            Row {
                alert_id: g.alert_id.as_deref().map(str::to_owned),
                is_oco: g.is_oco(),
                stop_loss: g.stop_loss(),
                target: g.target(),
                first: g.oco_first,
                second: g.oco_second,
                triggers: g.oco_triggers,
            }
        }
        "triggered" => {
            let g = TriggeredGtt::parse(row, &Bytes::new(), &mut pc).unwrap();
            Row {
                alert_id: g.alert_id.as_deref().map(str::to_owned),
                is_oco: g.is_oco(),
                stop_loss: g.stop_loss(),
                target: g.target(),
                first: g.oco_first,
                second: g.oco_second,
                triggers: g.oco_triggers,
            }
        }
        other => panic!("no list is named {other:?}"),
    }
}

/// A vector decimal (a string) or null.
fn decimal(v: &RawValue) -> Option<Decimal> {
    match v {
        RawValue::Null => None,
        RawValue::String(s) => Some(Decimal::from_str_exact(s).unwrap()),
        other => panic!("not a decimal string: {other:?}"),
    }
}

fn check_leg(case: &str, what: &str, got: Option<&OcoLegRow>, want: &RawValue) {
    match (got, want) {
        (None, RawValue::Null) => {}
        (Some(leg), RawValue::Object(w)) => {
            let qty = match w.get("quantity").unwrap() {
                RawValue::Number(n) => n.as_str().parse::<i64>().unwrap(),
                other => panic!("{other:?}"),
            };
            assert_eq!(leg.quantity, Some(qty), "{case}: {what}.quantity");
            assert_eq!(
                leg.price,
                decimal(w.get("price").unwrap()),
                "{case}: {what}.price"
            );
            assert_eq!(
                leg.trigger_price,
                decimal(w.get("trigger_price").unwrap()),
                "{case}: {what}.trigger_price"
            );
        }
        (got, want) => panic!("{case}: {what} is {got:?}, want {want:?}"),
    }
}

fn check_triggers(case: &str, got: &[OcoTrigger], want: &RawValue) {
    match want {
        RawValue::Null => assert!(got.is_empty(), "{case}: triggers {got:?}"),
        RawValue::Array(items) => {
            assert_eq!(got.len(), items.len(), "{case}: triggers");
            for (g, w) in got.iter().zip(items) {
                let w = object(w);
                assert_eq!(
                    g.var_name.as_deref(),
                    Some(string(w.get("var_name").unwrap())),
                    "{case}"
                );
                assert_eq!(
                    g.trigger_value,
                    decimal(w.get("trigger_value").unwrap()),
                    "{case}"
                );
            }
        }
        other => panic!("{case}: {other:?}"),
    }
}

/// The slot (`first` / `second`) a side's leg is, told by the legs' prices and quantities (distinct in every case).
fn slot(case: &str, side: &OcoSide, row: &Row) -> &'static str {
    let same = |leg: &Option<OcoLegRow>| {
        leg.as_ref()
            .is_some_and(|l| l.price == side.leg.price && l.quantity == side.leg.quantity)
    };
    match (same(&row.first), same(&row.second)) {
        (true, false) => "first",
        (false, true) => "second",
        other => panic!("{case}: the side's leg matches {other:?}"),
    }
}

fn check_side(case: &str, what: &str, got: Option<&OcoSide>, row: &Row, want: &RawValue) {
    match (got, want) {
        (None, RawValue::Null) => {}
        (Some(side), RawValue::Object(w)) => {
            assert_eq!(
                slot(case, side, row),
                string(w.get("leg").unwrap()),
                "{case}: {what}"
            );
            assert_eq!(
                Some(side.trigger_value),
                decimal(w.get("trigger_value").unwrap()),
                "{case}: {what}.trigger_value"
            );
        }
        (got, want) => panic!("{case}: {what} is {got:?}, want {want:?}"),
    }
}

#[test]
fn every_oco_rows_case() {
    let vectors = load_vectors("oco_rows.json");
    assert_eq!(
        vectors.cases.len(),
        9,
        "a case was added or removed: check this test"
    );
    for case in &vectors.cases {
        skips::ran("oco_rows.json", &case.name);
        let input: &RawObject = object(&case.input);
        let want = object(&case.expected);
        let row = parse(
            string(input.get("list").unwrap()),
            input.get("row").unwrap(),
        );
        let name = &case.name;
        assert_eq!(
            row.alert_id.as_deref(),
            Some(string(want.get("alert_id").unwrap())),
            "{name}"
        );
        assert_eq!(
            Some(&RawValue::Bool(row.is_oco)),
            want.get("is_oco"),
            "{name}"
        );
        check_leg(
            name,
            "oco_first",
            row.first.as_ref(),
            want.get("oco_first").unwrap(),
        );
        check_leg(
            name,
            "oco_second",
            row.second.as_ref(),
            want.get("oco_second").unwrap(),
        );
        check_triggers(name, &row.triggers, want.get("oco_triggers").unwrap());
        check_side(
            name,
            "stop_loss",
            row.stop_loss.as_ref(),
            &row,
            want.get("stop_loss").unwrap(),
        );
        check_side(
            name,
            "target",
            row.target.as_ref(),
            &row,
            want.get("target").unwrap(),
        );
    }
    skips::finish("oco_rows.json");
}
