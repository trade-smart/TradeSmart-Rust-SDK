//! The OCO readers of the GTT rows (contract §2.9): `is_oco`, `stop_loss` and `target` on [`Gtt`]
//! (`pending_gtts()`) and [`TriggeredGtt`] (`triggered_gtts()`), and their result [`OcoSide`].
//!
//! The sides are chosen by the row's alert type and the trigger values, never by slot or by a leg's own transaction
//! type: for an `OCO_BUY` row the leg with the higher trigger is the stop-loss, for an `OCO_SELL` row the leg with the
//! lower one. A leg pairs with its trigger by `var_name` (`x` for the first leg, `y` for the second), never by list
//! position.
//!
//! [`OcoSide`] is one of `models.json`'s `records[]` (a derived result, not a wire model): written by hand here, with
//! a test that compares its fields with the record's.

use std::fmt;

use rust_decimal::Decimal;

use super::support;
use super::{Gtt, GttAlertType, OcoLegRow, OcoTrigger, TriggeredGtt};

/// One side of an OCO row, the result of [`Gtt::stop_loss`] and [`Gtt::target`] (and of [`TriggeredGtt`]'s): the
/// leg and its trigger value. A derived, read-only result (not a wire model: no wire keys, no `raw`).
#[non_exhaustive]
#[derive(Clone)]
pub struct OcoSide {
    /// The leg (`place_order_params` or `place_order_params_leg2`).
    pub leg: OcoLegRow,
    /// The leg's trigger value (its `oivariable` item).
    pub trigger_value: Decimal,
}

impl fmt::Debug for OcoSide {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OcoSide")
            .field("leg", &support::Safe(&self.leg))
            .field("trigger_value", &self.trigger_value)
            .finish()
    }
}

impl support::SafeDebug for OcoSide {}

/// Whether `alert_type` is one of the two OCO codes.
fn is_oco_type(alert_type: Option<&GttAlertType>) -> bool {
    matches!(
        alert_type,
        Some(GttAlertType::OcoBuy | GttAlertType::OcoSell)
    )
}

/// The (stop-loss, target) of a row, or `None` when no side can be decided: not an OCO, a `var_name` given twice, a
/// leg or a trigger missing, or equal triggers.
fn sides(
    alert_type: Option<&GttAlertType>,
    first: Option<&OcoLegRow>,
    second: Option<&OcoLegRow>,
    triggers: &[OcoTrigger],
) -> Option<(OcoSide, OcoSide)> {
    if !is_oco_type(alert_type) {
        return None;
    }
    let (first, second) = (first?, second?);
    let (mut x, mut y) = (Vec::new(), Vec::new());
    for t in triggers {
        match t.var_name.as_deref() {
            Some("x") => x.push(t.trigger_value),
            Some("y") => y.push(t.trigger_value),
            _ => {}
        }
    }
    let ([Some(x)], [Some(y)]) = (x.as_slice(), y.as_slice()) else {
        return None;
    };
    if x == y {
        return None;
    }
    let first = OcoSide {
        leg: first.clone(),
        trigger_value: *x,
    };
    let second = OcoSide {
        leg: second.clone(),
        trigger_value: *y,
    };
    let (higher, lower) = if x > y {
        (first, second)
    } else {
        (second, first)
    };
    if matches!(alert_type, Some(GttAlertType::OcoBuy)) {
        Some((higher, lower))
    } else {
        Some((lower, higher))
    }
}

macro_rules! oco_readers {
    ($row:ident, $list:literal) => {
        impl $row {
            #[doc = concat!("Whether the row is an OCO: its alert type is `OCO_BUY` or `OCO_SELL` (in ", $list, ").")]
            pub fn is_oco(&self) -> bool {
                is_oco_type(self.alert_type.as_ref())
            }

            /// The stop-loss side of an OCO row: for `OCO_BUY` the leg with the higher trigger value, for `OCO_SELL` the
            /// lower one, whatever its slot. `None` when the row is not an OCO, its two triggers are equal, or a leg or
            /// trigger is missing.
            pub fn stop_loss(&self) -> Option<OcoSide> {
                self.sides().map(|(stop_loss, _)| stop_loss)
            }

            /// The target side of an OCO row (the other leg), or `None` as for `stop_loss`.
            pub fn target(&self) -> Option<OcoSide> {
                self.sides().map(|(_, target)| target)
            }

            fn sides(&self) -> Option<(OcoSide, OcoSide)> {
                sides(
                    self.alert_type.as_ref(),
                    self.oco_first.as_ref(),
                    self.oco_second.as_ref(),
                    &self.oco_triggers,
                )
            }
        }
    };
}

oco_readers!(Gtt, "`pending_gtts()`");
oco_readers!(TriggeredGtt, "`triggered_gtts()`");

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;
    use crate::raw::RawValue;
    use crate::testsupport::{object, spec_path, string};

    fn row(ai_t: &str, x: &str, y: &str, extra_trigger: &str) -> Gtt {
        Gtt::from_wire(&format!(
            r#"{{"al_id":"1","ai_t":"{ai_t}",
                "place_order_params":{{"prc":"10","qty":1,"trantype":"B"}},
                "place_order_params_leg2":{{"prc":"20","qty":1,"trantype":"S"}},
                "oivariable":[{{"var_name":"y","d":"{y}"}},{{"var_name":"x","d":"{x}"}}{extra_trigger}]}}"#
        ))
        .unwrap()
    }

    fn price(side: &OcoSide) -> String {
        side.leg.price.unwrap().to_string()
    }

    #[test]
    fn triggers_pair_by_var_name_and_sides_follow_the_alert_type() {
        // x = 1430 (first leg), y = 1170 (second leg), listed in the reverse order.
        let buy = row("LMT_BOS_O", "1430", "1170", "");
        assert!(buy.is_oco());
        assert_eq!(price(&buy.stop_loss().unwrap()), "10");
        assert_eq!(buy.stop_loss().unwrap().trigger_value.to_string(), "1430");
        assert_eq!(price(&buy.target().unwrap()), "20");
        let sell = row("LMT_SOB_O", "1430", "1170", "");
        assert_eq!(price(&sell.stop_loss().unwrap()), "20");
        assert_eq!(price(&sell.target().unwrap()), "10");
    }

    #[test]
    fn no_side_for_a_plain_gtt_equal_triggers_or_a_repeated_var_name() {
        let plain = row("LTP_B_O", "1430", "1170", "");
        assert!(!plain.is_oco());
        assert!(plain.stop_loss().is_none() && plain.target().is_none());
        // Equal values, whatever their scale.
        let equal = row("LMT_BOS_O", "1300.00", "1300", "");
        assert!(equal.stop_loss().is_none() && equal.target().is_none());
        let twice = row(
            "LMT_BOS_O",
            "1430",
            "1170",
            r#",{"var_name":"x","d":"1500"}"#,
        );
        assert!(twice.stop_loss().is_none() && twice.target().is_none());
        let unknown_alert = row("XYZ", "1430", "1170", "");
        assert!(!unknown_alert.is_oco());
    }

    #[test]
    fn a_missing_leg_or_trigger_value_gives_no_side() {
        let mut g = row("LMT_BOS_O", "1430", "1170", "");
        g.oco_second = None;
        assert!(g.is_oco());
        assert!(g.stop_loss().is_none() && g.target().is_none());
        let g = Gtt::from_wire(
            r#"{"al_id":"1","ai_t":"LMT_BOS_O","place_order_params":{"prc":"10"},
                "place_order_params_leg2":{"prc":"20"},"oivariable":[{"var_name":"x","d":"1"},{"var_name":"y"}]}"#,
        )
        .unwrap();
        assert!(g.stop_loss().is_none());
    }

    #[test]
    fn the_triggered_row_has_the_same_readers() {
        let g = TriggeredGtt::from_wire(
            r#"{"al_id":"1","ai_t":"LMT_SOB_O","place_order_params":{"prc":"10"},
                "place_order_params_leg2":{"prc":"20"},"oivariable":[{"var_name":"x","d":"5"},{"var_name":"y","d":"9"}]}"#,
        )
        .unwrap();
        assert!(g.is_oco());
        assert_eq!(price(&g.stop_loss().unwrap()), "10");
        assert_eq!(price(&g.target().unwrap()), "20");
    }

    #[test]
    fn debug_shows_no_unredacted_text() {
        let side = row("LMT_BOS_O", "1430", "1170", "").stop_loss().unwrap();
        let shown = format!("{side:?}");
        assert!(shown.starts_with("OcoSide { leg: OcoLegRow"), "{shown}");
        assert!(shown.contains("trigger_value: 1430"), "{shown}");
    }

    /// `OcoSide`'s fields are those of `models.json`'s record `OcoSide`, in order, with their types.
    #[test]
    fn oco_side_matches_its_record_in_models_json() {
        let path = spec_path("models.json");
        let root = crate::core::json::parse_json(&std::fs::read(&path).unwrap()).unwrap();
        let RawValue::Array(records) = object(&root).get("records").unwrap() else {
            panic!("records is not a list");
        };
        let record = records
            .iter()
            .map(object)
            .find(|r| string(r.get("name").unwrap()) == "OcoSide")
            .expect("no OcoSide record");
        let RawValue::Array(fields) = record.get("fields").unwrap() else {
            panic!("fields is not a list");
        };
        let got: Vec<(String, String, bool)> = fields
            .iter()
            .map(object)
            .map(|f| {
                (
                    string(f.get("name").unwrap()).to_owned(),
                    string(f.get("type").unwrap()).to_owned(),
                    matches!(f.get("nullable"), Some(RawValue::Bool(true))),
                )
            })
            .collect();
        // The Rust fields: `leg: OcoLegRow`, `trigger_value: Decimal`, neither an Option.
        let rust = [
            ("leg".to_owned(), "OcoLegRow".to_owned(), false),
            ("trigger_value".to_owned(), "Decimal".to_owned(), false),
        ];
        assert_eq!(got, rust);
        // A compile-time check that the fields exist with these types.
        let _ = |s: OcoSide| -> (OcoLegRow, Decimal) { (s.leg, s.trigger_value) };
    }
}
