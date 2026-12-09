//! The generated models and enums (contract §7.1–7.3): field types, leniency, protected keys, nested records, the
//! redacted lazy `raw()`, `extra()`, `from_wire`, the safe `Debug`, and the enum lookups.

use std::str::FromStr;
use std::sync::Arc;

use bytes::Bytes;
use chrono::{DateTime, FixedOffset, Utc};
use rust_decimal::Decimal;

use super::support::{ModelError, ParseContext};
use super::*;
use crate::core::fields::UnknownShapes;
use crate::core::json::parse_json;
use crate::raw::{NumberText, RawObject, RawValue};
use crate::secret::Secret;
use crate::testsupport::{object, spec_path};
use crate::text::Text;

/// `specifications/test-fixtures/<name>`, read with the SDK's JSON reader.
pub(crate) fn fixture(name: &str) -> RawValue {
    let bytes = std::fs::read(spec_path(&format!("test-fixtures/{name}"))).unwrap();
    parse_json(&bytes).unwrap()
}

fn s(text: &str) -> RawValue {
    RawValue::String(text.to_owned())
}

fn n(text: &str) -> RawValue {
    RawValue::Number(NumberText::new(text))
}

fn obj(pairs: &[(&str, RawValue)]) -> RawObject {
    let mut o = RawObject::new();
    for (k, v) in pairs {
        o.insert((*k).to_owned(), v.clone());
    }
    o
}

/// The first row of `order_book_success.json`.
fn first_order_row() -> RawObject {
    match fixture("order_book_success.json") {
        RawValue::Array(rows) => object(&rows[0]).clone(),
        other => panic!("not an array: {other:?}"),
    }
}

/// Parses `o` as a top-level record of type `M` from the tree (no source text).
fn tree<M>(
    o: &RawObject,
    pc: &mut ParseContext,
    parse: fn(&RawValue, &Bytes, &mut ParseContext) -> Result<M, ModelError>,
) -> Result<M, ModelError> {
    parse(&RawValue::Object(o.clone()), &Bytes::new(), pc)
}

fn lenient_reports(pc: &ParseContext) -> Vec<String> {
    pc.lenient
        .iter()
        .map(|r| format!("{}:{}", r.subject, r.keys.join(",")))
        .collect()
}

#[test]
fn an_order_from_the_fixture_has_typed_fields_raw_and_extra() {
    let mut row = first_order_row();
    row.insert("norenordno".into(), n("260620000042419876543210"));
    row.insert("zz_unknown".into(), s("kept"));
    row.insert("zz_null".into(), RawValue::Null);
    let mut pc = ParseContext::new();
    let o = tree(&row, &mut pc, Order::parse).unwrap();

    assert_eq!(o.order_id.as_deref(), Some("260620000042419876543210"));
    // The field types are checked at compile time: text fields are `Text`.
    let order_id: Option<Text> = o.order_id.clone();
    assert_eq!(order_id.unwrap(), "260620000042419876543210");
    let price: Option<Decimal> = o.price;
    assert_eq!(price.unwrap().to_string(), "1584.00");
    assert_eq!(price.unwrap().scale(), 2);
    let quantity: Option<i64> = o.quantity;
    assert_eq!(quantity, Some(1));
    assert_eq!(o.status, Some(OrderStatus::Rejected));
    assert_eq!(o.product, Some(Product::Bo));
    assert_eq!(o.transaction_type, Some(TransactionType::Buy));
    assert_eq!(o.order_type, Some(OrderType::Sl));
    assert_eq!(o.validity, Some(Validity::Day));
    let ordenttm: Option<DateTime<Utc>> = o.ordenttm;
    assert_eq!(ordenttm, DateTime::from_timestamp(1_781_952_170, 0));
    let norentm: Option<DateTime<FixedOffset>> = o.norentm;
    assert_eq!(norentm.unwrap().offset().local_minus_utc(), 19_800);
    assert_eq!(norentm.unwrap().to_rfc3339(), "2026-06-20T16:12:50+05:30");
    assert_eq!(o.c.as_deref(), Some("C"));
    assert_eq!(o.ui_dev_code.as_deref(), Some("TEST123_03"));
    assert_eq!(o.exchange_order_id, None);

    assert_eq!(
        o.extra().keys().collect::<Vec<_>>(),
        ["zz_unknown", "zz_null"]
    );
    assert_eq!(o.extra().get("zz_unknown"), Some(&s("kept")));
    assert_eq!(
        o.raw().keys().collect::<Vec<_>>(),
        row.keys().collect::<Vec<_>>()
    );
    assert_eq!(o.raw().get("zz_null"), Some(&RawValue::Null));
    assert_eq!(o.raw().get("prc"), Some(&s("1584.00")));
    assert_eq!(
        o.raw().get("norenordno"),
        Some(&n("260620000042419876543210"))
    );
    assert!(pc.lenient.is_empty() && pc.new_shapes.is_empty());
}

#[test]
#[should_panic(expected = "src must be the JSON text of exactly the object parsed")]
fn a_source_that_is_not_exactly_the_object_fails_loudly_in_tests() {
    // A whole list body passed as the source of one of its rows.
    let body = Bytes::from_static(br#"[{"norenordno":"1"}]"#);
    let row = RawValue::Object(obj(&[("norenordno", s("1"))]));
    _ = Order::parse(&row, &body, &mut ParseContext::new());
}

#[test]
fn raw_called_twice_returns_the_same_object() {
    let o = tree(&first_order_row(), &mut ParseContext::new(), Order::parse).unwrap();
    assert!(std::ptr::eq(o.raw(), o.raw()));
    assert!(std::ptr::eq(o.extra(), o.extra()));
    let src = Bytes::from_static(br#"{"norenordno":"1","prc":"2.50","zz":1}"#);
    let value = parse_json(&src).unwrap();
    let lazy = Order::parse(&value, &src, &mut ParseContext::new()).unwrap();
    assert!(std::ptr::eq(lazy.raw(), lazy.raw()));
    assert_eq!(
        lazy.raw().to_json_string(),
        r#"{"norenordno":"1","prc":"2.50","zz":1}"#
    );
    assert_eq!(lazy.extra().to_json_string(), r#"{"zz":1}"#);
}

#[test]
fn a_lenient_field_that_fails_is_none_and_reported_once() {
    let mut row = first_order_row();
    row.insert("prc".into(), s("abc"));
    row.insert("qty".into(), s("1.5"));
    let mut pc = ParseContext::new();
    let o = tree(&row, &mut pc, Order::parse).unwrap();
    assert_eq!(o.price, None);
    assert_eq!(o.quantity, None);
    assert_eq!(o.raw().get("prc"), Some(&s("abc")));
    assert_eq!(lenient_reports(&pc), ["Order:prc,qty"]);

    let mut pc = ParseContext::for_endpoint("OrderBook", Arc::new(UnknownShapes::default()));
    tree(&row, &mut pc, Order::parse).unwrap();
    assert_eq!(lenient_reports(&pc), ["OrderBook:prc,qty"]);
}

#[test]
fn a_protected_key_that_fails_fails_the_record() {
    for key in ["norenordno", "status"] {
        let mut row = first_order_row();
        row.insert(key.into(), RawValue::Bool(true));
        row.insert("prc".into(), s("abc"));
        let mut pc = ParseContext::new();
        let err = tree(&row, &mut pc, Order::parse).unwrap_err();
        assert!(err.is_protected(), "{key}");
        // The lenient prc is not a record failure.
        assert_eq!(err.fields(), [key.to_owned()]);
        let text = err.to_string();
        assert!(text.contains(key), "{text}");
        assert!(!text.contains("true") && !text.contains("abc"), "{text}");
        assert!(pc.lenient.is_empty(), "a failed record reports nothing");
    }
}

#[test]
fn a_strict_model_fails_on_a_bad_field() {
    let quote = obj(&[("stat", s("Ok")), ("lp", s("not a price"))]);
    let err = tree(&quote, &mut ParseContext::new(), Quote::parse).unwrap_err();
    assert!(!err.is_protected());
    assert_eq!(err.fields(), ["lp".to_owned()]);
    assert_eq!(
        err.to_string(),
        "Could not parse Quote response (fields: lp)"
    );
}

#[test]
fn a_value_that_is_not_an_object_fails() {
    for value in [RawValue::Array(vec![]), s("x"), RawValue::Null, n("1")] {
        let err = Order::parse(&value, &Bytes::new(), &mut ParseContext::new()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Could not parse Order response (expected a JSON object)"
        );
        assert!(err.fields().is_empty());
    }
}

#[test]
fn nested_lists_keep_their_own_raw_and_fail_as_a_whole() {
    let RawValue::Array(rows) = fixture("holdings_success.json") else {
        panic!("not an array")
    };
    let row = object(&rows[0]).clone();
    let h = tree(&row, &mut ParseContext::new(), Holding::parse).unwrap();
    assert_eq!(h.instruments.len(), 1);
    assert_eq!(h.instruments[0].tradingsymbol.as_deref(), Some("TESTCO-EQ"));
    assert_eq!(h.instruments[0].raw().len(), 9);
    assert!(h.instruments[0].extra().is_empty());

    // A bad nested item fails the item as a whole; the lenient owner empties the field and reports it.
    let mut bad = row.clone();
    let item = obj(&[("tsym", s("X")), ("ls", s("1.5"))]);
    bad.insert(
        "exch_tsym".into(),
        RawValue::Array(vec![RawValue::Object(item)]),
    );
    let mut pc = ParseContext::new();
    let h = tree(&bad, &mut pc, Holding::parse).unwrap();
    assert!(h.instruments.is_empty());
    assert_eq!(lenient_reports(&pc), ["Holding:exch_tsym"]);

    // In a strict owner the nested failure names the path.
    let product = obj(&[("prd", s("C")), ("exch", s("NSE"))]);
    let user = obj(&[("prarr", RawValue::Array(vec![RawValue::Object(product)]))]);
    let err = tree(&user, &mut ParseContext::new(), UserDetails::parse).unwrap_err();
    assert_eq!(err.fields(), ["prarr.0.exch".to_owned()]);
}

#[test]
fn lists_are_empty_when_absent_or_null() {
    let u = tree(
        &RawObject::new(),
        &mut ParseContext::new(),
        UserDetails::parse,
    )
    .unwrap();
    assert!(u.exarr.is_empty() && u.prarr.is_empty() && u.access_type.is_empty());
    assert!(u.raw().is_empty() && u.extra().is_empty());
    let u = tree(
        &obj(&[("exarr", RawValue::Null)]),
        &mut ParseContext::new(),
        UserDetails::parse,
    )
    .unwrap();
    assert!(u.exarr.is_empty());
    let u = tree(
        &obj(&[("exarr", RawValue::Array(vec![s("NSE"), n("7")]))]),
        &mut ParseContext::new(),
        UserDetails::parse,
    )
    .unwrap();
    assert_eq!(u.exarr, ["NSE", "7"]);
}

#[test]
fn raw_masks_every_secret_key_at_any_depth_and_debug_shows_no_secret() {
    let inner = obj(&[("Access_Token", s("secret-1")), ("ok", s("v"))]);
    let row = obj(&[
        ("checksum", s("secret-2")),
        ("nested", RawValue::Object(inner.clone())),
        (
            "list",
            RawValue::Array(vec![RawValue::Object(inner.clone())]),
        ),
        ("uname", s("Bearer secret-3\u{1b}[31m")),
    ]);
    let u = tree(&row, &mut ParseContext::new(), UserDetails::parse).unwrap();
    assert_eq!(
        u.raw().to_json_string(),
        r#"{"checksum":"***","nested":{"Access_Token":"***","ok":"v"},"list":[{"Access_Token":"***","ok":"v"}],"uname":"Bearer secret-3\u001b[31m"}"#
    );
    assert_eq!(u.extra().get("checksum"), Some(&s("***")));
    assert_eq!(
        inner.get("Access_Token"),
        Some(&s("secret-1")),
        "the wire object is unchanged"
    );
    let debug = format!("{u:?}");
    assert!(!debug.contains("secret-"), "{debug}");
    assert!(!debug.contains('\u{1b}'), "{debug}");
    assert!(debug.starts_with("UserDetails {"), "{debug}");
}

#[test]
fn an_unknown_ist_shape_is_none_and_reported_once_per_context() {
    let user = obj(&[("request_time", s("2026/12/03 10:00"))]);
    let mut pc = ParseContext::new();
    let u = tree(&user, &mut pc, UserDetails::parse).unwrap();
    assert_eq!(u.request_time, None);
    assert_eq!(pc.new_shapes, ["9999/99/99 99:99"]);
    tree(&user, &mut pc, UserDetails::parse).unwrap();
    assert_eq!(pc.new_shapes.len(), 1);
}

#[test]
fn a_field_alias_is_read_when_the_wire_key_is_absent() {
    let info = obj(&[("symnam", s("INFY"))]);
    let si = tree(&info, &mut ParseContext::new(), SecurityInfo::parse).unwrap();
    assert_eq!(si.symname.as_deref(), Some("INFY"));
    assert!(si.extra().is_empty());
    let both = obj(&[("symname", s("A")), ("symnam", s("B"))]);
    let si = tree(&both, &mut ParseContext::new(), SecurityInfo::parse).unwrap();
    assert_eq!(si.symname.as_deref(), Some("A"));
}

#[test]
fn an_enum_field_keeps_an_unknown_value_and_blank_is_none() {
    let mut row = first_order_row();
    row.insert("prd".into(), s("ZZ"));
    row.insert("trantype".into(), s("  "));
    row.insert("prctyp".into(), s(" sl-lmt "));
    let o = tree(&row, &mut ParseContext::new(), Order::parse).unwrap();
    assert_eq!(o.product, Some(Product::Unknown("ZZ".into())));
    assert!(!o.product.as_ref().unwrap().is_known());
    assert_eq!(o.transaction_type, None);
    assert_eq!(o.order_type, Some(OrderType::Sl));
}

#[test]
fn gtt_legs_and_triggers_are_nested_records() {
    let leg = obj(&[("trantype", s("S")), ("prc", s("110.50"))]);
    let trigger = obj(&[("d", s("110.00"))]);
    let mut row = obj(&[
        ("al_id", n("26111800000001")),
        ("ai_t", s("LMT_BOS_O")),
        ("place_order_params", RawValue::Object(leg)),
        (
            "oivariable",
            RawValue::Array(vec![RawValue::Object(trigger)]),
        ),
    ]);
    let g = tree(&row, &mut ParseContext::new(), Gtt::parse).unwrap();
    assert_eq!(g.alert_id.as_deref(), Some("26111800000001"));
    assert_eq!(g.alert_type, Some(GttAlertType::OcoBuy));
    let first = g.oco_first.as_ref().unwrap();
    assert_eq!(first.raw().len(), 2);
    assert_eq!(first.price.unwrap().to_string(), "110.50");
    assert_eq!(g.oco_triggers.len(), 1);
    assert!(g.oco_second.is_none());

    // A bad leg fails the leg as a whole: the lenient row empties it and reports the field.
    row.insert(
        "place_order_params".into(),
        RawValue::Object(obj(&[("prc", s("x"))])),
    );
    let mut pc = ParseContext::new();
    let g = tree(&row, &mut pc, Gtt::parse).unwrap();
    assert!(g.oco_first.is_none());
    assert_eq!(lenient_reports(&pc), ["Gtt:place_order_params"]);
    // A protected al_id that fails fails the row.
    row.insert("al_id".into(), RawValue::Bool(false));
    let err = tree(&row, &mut ParseContext::new(), Gtt::parse).unwrap_err();
    assert!(err.is_protected());
}

/// The records of a success fixture: the items of an array (a JSON string item decoded first, as `EODChartData`'s
/// rows are), the items of a `values` list, or the object itself.
fn fixture_rows(name: &str) -> Vec<RawObject> {
    let items = match fixture(name) {
        RawValue::Array(items) => items,
        RawValue::Object(o) => match o.get("values") {
            Some(RawValue::Array(items)) => items.clone(),
            _ => vec![RawValue::Object(o)],
        },
        other => panic!("{name}: {other:?}"),
    };
    let rows: Vec<RawObject> = items
        .iter()
        .map(|item| match item {
            RawValue::String(text) => object(&parse_json(text.as_bytes()).unwrap()).clone(),
            other => object(other).clone(),
        })
        .collect();
    assert!(!rows.is_empty(), "{name}: no rows");
    rows
}

fn check_fixture<M>(
    name: &str,
    parse: fn(&RawValue, &Bytes, &mut ParseContext) -> Result<M, ModelError>,
) {
    for (i, row) in fixture_rows(name).iter().enumerate() {
        let mut pc = ParseContext::new();
        if let Err(e) = tree(row, &mut pc, parse) {
            panic!("{name} row {i}: {e}");
        }
        assert!(
            pc.lenient.is_empty() && pc.new_shapes.is_empty(),
            "{name} row {i}: {:?} {:?}",
            lenient_reports(&pc),
            pc.new_shapes
        );
    }
}

#[test]
fn every_rest_success_fixture_parses_cleanly() {
    check_fixture("user_details_success.json", UserDetails::parse);
    check_fixture("holdings_success.json", Holding::parse);
    check_fixture("limits_success.json", Limits::parse);
    check_fixture("position_book_success.json", Position::parse);
    check_fixture("order_book_success.json", Order::parse);
    check_fixture("single_ord_hist_success.json", OrderHistoryEntry::parse);
    check_fixture("trade_book_success.json", Trade::parse);
    check_fixture("order_margin_success.json", OrderMargin::parse);
    check_fixture("place_order_success.json", OrderAck::parse);
    check_fixture("cancel_order_success.json", OrderAck::parse);
    check_fixture("pending_gtts_success.json", Gtt::parse);
    check_fixture("triggered_gtts_success.json", TriggeredGtt::parse);
    check_fixture("search_scrip_success.json", ScripMatch::parse);
    check_fixture("get_quotes_success.json", Quote::parse);
    check_fixture("security_info_success.json", SecurityInfo::parse);
    check_fixture("option_chain_success.json", OptionContract::parse);
    check_fixture("tpseries_success.json", Candle::parse);
    check_fixture("eod_chart_success.json", DailyCandle::parse);
}

#[test]
fn from_wire_builds_a_model_from_json_text() {
    let o = Order::from_wire(r#"{"norenordno":26062000004241,"prc":"101.10","zz":[1,{"a":null}]}"#)
        .unwrap();
    assert_eq!(o.order_id.as_deref(), Some("26062000004241"));
    assert_eq!(o.price.unwrap().to_string(), "101.10");
    assert_eq!(o.extra().to_json_string(), r#"{"zz":[1,{"a":null}]}"#);

    let err = Order::from_wire(r#"{"norenordno":true,"prc":"999.99"}"#).unwrap_err();
    assert!(err.is_response_parse(), "{err:?}");
    let crate::Error::ResponseParse(e) = &err else {
        panic!("{err:?}")
    };
    assert_eq!(
        e.message,
        "Could not parse Order response (fields: norenordno)"
    );

    let err = Order::from_wire("[1]").unwrap_err();
    assert!(err.to_string().contains("expected a JSON object"), "{err}");
    let err = Order::from_wire(r#"{"prc": "#).unwrap_err();
    assert!(err.is_response_parse(), "{err:?}");
    assert!(err.to_string().contains("not valid JSON"), "{err}");
}

#[test]
fn wire_enum_lookups_follow_the_python_rules() {
    assert_eq!(Exchange::from_str("nse"), Ok(Exchange::Nse));
    assert_eq!(Exchange::from_str(" NSE\t"), Ok(Exchange::Nse));
    let xyz = Exchange::from_str("XYZ").unwrap();
    assert_eq!(xyz, Exchange::Unknown("XYZ".into()));
    assert!(!xyz.is_known());
    assert!(Exchange::Mcx.is_known());
    assert_eq!(xyz.as_str(), "XYZ");
    assert_eq!(xyz.to_string(), "XYZ");

    // Wire codes and accepted words, any letter case.
    assert_eq!(Product::from_str("MIS"), Ok(Product::Mis));
    assert_eq!(Product::from_str("i"), Ok(Product::Mis));
    assert_eq!(Product::Mis.as_str(), "I");
    assert_eq!(Product::Cnc.to_string(), "C");
    assert_eq!(TransactionType::from_str("buy"), Ok(TransactionType::Buy));
    assert_eq!(TransactionType::from_str("B"), Ok(TransactionType::Buy));
    assert_eq!(OrderType::from_str("sl-m"), Ok(OrderType::SlM));
    assert_eq!(OrderType::from_str("SLM"), Ok(OrderType::SlM));
    assert_eq!(OrderType::SlM.as_str(), "SL-MKT");
    assert_eq!(OrderType::from_str("LIMIT"), Ok(OrderType::Limit));
    // A member name that is neither a wire code nor an accepted word is unknown (as Python).
    assert_eq!(
        OrderType::from_str("SL_M"),
        Ok(OrderType::Unknown("SL_M".into()))
    );
    assert_eq!(
        GttAlertType::from_str("oco_sell"),
        Ok(GttAlertType::OcoSell)
    );
    assert_eq!(GttAlertType::High52wAbove.as_str(), "LTP_A_52HIGH_O");
    assert_eq!(
        OrderStatus::from_str("trigger_pending"),
        Ok(OrderStatus::TriggerPending)
    );
    assert_eq!(GttValidity::from_str("gtt"), Ok(GttValidity::Gtt));
    assert_eq!(Validity::from_str("ioc"), Ok(Validity::Ioc));
    // An unknown value keeps its text exactly (not trimmed), and Debug cleans it.
    let odd = Product::from_str(" z\u{7}").unwrap();
    assert_eq!(odd.as_str(), " z\u{7}");
    assert!(!format!("{odd:?}").contains('\u{7}'));
    assert_eq!(format!("{:?}", Product::Mis), "Mis");
}

#[test]
fn value_enums_are_closed_and_print_as_their_value() {
    assert_eq!(StreamState::Connected.as_str(), "CONNECTED");
    assert_eq!(StreamState::Closed.to_string(), "CLOSED");
    assert_eq!(Buildup::ShortCovering.to_string(), "short_covering");
    assert_eq!(Buildup::LongBuildup.as_str(), "long_buildup");
    let all = [
        StreamState::Disconnected,
        StreamState::Connecting,
        StreamState::Authenticating,
        StreamState::Connected,
        StreamState::Reconnecting,
        StreamState::Closed,
    ];
    assert_eq!(all.len(), 6);
}

#[test]
fn secret_shows_only_stars() {
    let s = Secret::new("tok-123");
    assert_eq!(s.expose(), "tok-123");
    assert_eq!(format!("{s:?} {s}"), "*** ***");
}

#[test]
fn every_model_is_send_sync_and_clone() {
    fn check<T: Send + Sync + Clone + std::fmt::Debug>() {}
    check::<Order>();
    check::<Quote>();
    check::<Gtt>();
    check::<Exchange>();
    check::<StreamState>();
}
