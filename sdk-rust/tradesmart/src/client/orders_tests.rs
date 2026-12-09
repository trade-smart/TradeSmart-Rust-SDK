//! The order, GTT and OCO writes and `order_margin` over the in-memory transport (the success and failure replies of
//! the shared fixtures), and over a loopback server a price read from an order row goes back into
//! `modify_order` with exactly its wire digits.

use std::sync::Arc;

use rust_decimal::Decimal;

use super::{AsyncTradeSmart, ClientOptions};
use crate::config::ClientConfig;
use crate::error::Error;
use crate::models::{
    Exchange, GttAlertType, GttValidity, OrderType, Product, TransactionType, Validity,
};
use crate::price::Price;
use crate::raw::RawValue;
use crate::testsupport::memory_transport::{MemReply, MemoryTransport};
use crate::testsupport::{capture_logs, logged, spec_path, test_env};

use super::params::{
    ModifyGttParams, ModifyOcoParams, ModifyOrderParams, OcoLeg, OrderMarginParams, PlaceGttParams,
    PlaceOcoParams, PlaceOrderParams,
};

const ID: &str = "SYNTH01";
const ORDER_ID: &str = "26111000000001";
const GTT_ID: &str = "26111200000010";
const OCO_ID: &str = "26111800000001";

fn fixture(name: &str) -> String {
    let path = spec_path(&format!("test-fixtures/{name}"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn config() -> ClientConfig {
    ClientConfig {
        base_url: "http://127.0.0.1:1/api".to_owned(),
        ..ClientConfig::default()
    }
}

fn client_with(config: ClientConfig) -> (AsyncTradeSmart, Arc<MemoryTransport>) {
    let transport = MemoryTransport::new();
    let options = ClientOptions::default()
        .config(config)
        .access_token("synthetic-token-0001");
    let c =
        AsyncTradeSmart::with_deps(ID, options, transport.clone(), Arc::new(test_env())).unwrap();
    (c, transport)
}

fn client() -> (AsyncTradeSmart, Arc<MemoryTransport>) {
    client_with(config())
}

fn run<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

fn limit_order() -> PlaceOrderParams {
    PlaceOrderParams::new(
        Exchange::Nse,
        "TESTCO-EQ",
        1,
        TransactionType::Buy,
        Product::Cnc,
        OrderType::Limit,
    )
    .price(Price::text("2000.05"))
    .tag("t-1")
}

fn modify() -> ModifyOrderParams {
    ModifyOrderParams::new(
        Exchange::Nse,
        "TESTCO-EQ",
        1,
        OrderType::Limit,
        Product::Cnc,
    )
    .price(Price::text("2001.00"))
}

fn gtt() -> PlaceGttParams {
    PlaceGttParams::new(
        Exchange::Nse,
        "TESTCO-EQ",
        GttAlertType::LtpBelow,
        1,
        TransactionType::Buy,
        Product::Cnc,
        OrderType::Limit,
    )
    .trigger_value(Price::text("1500"))
    .tag("gtt-tag")
    .price(Price::text("1500"))
}

fn modify_gtt() -> ModifyGttParams {
    ModifyGttParams::new(
        Exchange::Nse,
        "TESTCO-EQ",
        GttAlertType::LtpBelow,
        1,
        TransactionType::Buy,
        Product::Cnc,
        OrderType::Limit,
    )
    .trigger_value(Price::text("1550"))
    .tag("gtt-tag")
    .validity(Validity::Day)
    .alert_validity(GttValidity::Gtt)
    .price(Price::text("1500"))
}

fn margin() -> OrderMarginParams {
    OrderMarginParams::new(
        Exchange::Nse,
        "TESTCO-EQ",
        1,
        Product::Cnc,
        TransactionType::Buy,
        OrderType::Limit,
    )
    .price(Price::from(2000))
}

fn legs() -> (OcoLeg, OcoLeg) {
    (
        OcoLeg::new()
            .trigger_value(Price::text("1430"))
            .price(Price::text("1440")),
        OcoLeg::new()
            .trigger_value(Price::text("1170"))
            .price(Price::text("1160")),
    )
}

fn oco() -> PlaceOcoParams {
    let (stop_loss, target) = legs();
    PlaceOcoParams::new(
        Exchange::Nse,
        "TESTCO-EQ",
        TransactionType::Buy,
        1,
        Product::Cnc,
        stop_loss,
        target,
    )
}

fn modify_oco() -> ModifyOcoParams {
    let (stop_loss, target) = legs();
    ModifyOcoParams::new(
        Exchange::Nse,
        "TESTCO-EQ",
        TransactionType::Buy,
        1,
        Product::Cnc,
        stop_loss,
        target,
    )
    .validity(Validity::Day)
    .alert_validity(GttValidity::Gtt)
}

/// The `INFO` and `WARN` lines on `tradesmart.orders`.
fn orders_log(text: &str) -> (Vec<String>, Vec<String>) {
    (
        logged(text, "INFO", "tradesmart.orders"),
        logged(text, "WARN", "tradesmart.orders"),
    )
}

#[test]
fn every_write_future_is_send() {
    fn assert_send<F: std::future::Future + Send>(_: F) {}
    let (c, _) = client();
    assert_send(c.place_order(limit_order()));
    assert_send(c.modify_order(ORDER_ID, modify()));
    assert_send(c.cancel_order(ORDER_ID));
    assert_send(c.exit_order(ORDER_ID, Product::Co));
    assert_send(c.order_margin(margin()));
    assert_send(c.place_gtt(gtt()));
    assert_send(c.modify_gtt(GTT_ID, modify_gtt()));
    assert_send(c.cancel_gtt(GTT_ID));
    assert_send(c.place_oco(oco()));
    assert_send(c.modify_oco(OCO_ID, modify_oco()));
    assert_send(c.cancel_oco(OCO_ID));
}

#[test]
fn a_placed_order_returns_its_id_and_logs_one_accepted_line() {
    let (logs, _guard) = capture_logs();
    let (c, transport) = client();
    transport.script([MemReply::ok(&fixture("place_order_success.json"))]);
    let id = run(c.place_order(limit_order())).unwrap();
    assert_eq!(id, "26110700000001");
    let sent = transport.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].url, "http://127.0.0.1:1/api/PlaceOrder");
    assert_eq!(
        sent[0].body,
        "jData={\"uid\":\"SYNTH01\",\"actid\":\"SYNTH01\",\"exch\":\"NSE\",\"tsym\":\"TESTCO-EQ\",\"qty\":\"1\",\
         \"prc\":\"2000.05\",\"prd\":\"C\",\"trantype\":\"B\",\"prctyp\":\"LMT\",\"ret\":\"DAY\",\"amo\":\"No\",\
         \"remarks\":\"t-1\",\"ordersource\":\"API\"}"
    );
    let (info, warn) = orders_log(&logs.text());
    assert_eq!(info.len(), 1, "{info:?}");
    assert!(
        info[0].starts_with("PlaceOrder accepted order_id=26110700000001 in "),
        "{info:?}"
    );
    assert!(warn.is_empty(), "{warn:?}");
}

#[test]
fn place_order_answered_503_is_unknown_after_one_request() {
    let (logs, _guard) = capture_logs();
    let (c, transport) = client();
    transport.set_fallback(MemReply::status(503, "<html>Service Unavailable</html>"));
    let err = run(c.place_order(limit_order())).unwrap_err();
    assert!(err.is_order_status_unknown(), "{err}");
    for shown in [err.to_string(), format!("{err:?}")] {
        assert!(
            !shown.contains("TESTCO") && !shown.contains("2000.05"),
            "{shown}"
        );
    }
    assert_eq!(transport.count(), 1);
    let (info, warn) = orders_log(&logs.text());
    assert_eq!(info.len(), 1, "{info:?}");
    assert!(
        info[0].starts_with("PlaceOrder unknown order_id=- in "),
        "{info:?}"
    );
    assert_eq!(
        warn,
        ["PlaceOrder: order status unknown; check orders() before acting"]
    );
}

#[test]
fn every_write_logs_exactly_one_outcome_line() {
    let (logs, _guard) = capture_logs();
    let (c, transport) = client();
    transport.script([
        MemReply::ok(&fixture("place_order_success.json")),
        MemReply::ok(&fixture("place_order_success.json")),
        MemReply::ok(&fixture("cancel_order_success.json")),
        MemReply::ok(&fixture("cancel_order_success.json")),
        MemReply::ok(&fixture("place_gtt_success.json")),
        MemReply::ok(&fixture("modify_gtt_success.json")),
        MemReply::ok(&fixture("cancel_gtt_success.json")),
        MemReply::ok(&fixture("place_oco_success.json")),
        MemReply::ok(&fixture("modify_oco_success.json")),
        MemReply::ok(&fixture("cancel_oco_success.json")),
        MemReply::ok(&fixture("order_margin_success.json")),
    ]);
    run(async {
        c.place_order(limit_order()).await.unwrap();
        c.modify_order(ORDER_ID, modify()).await.unwrap();
        c.cancel_order(ORDER_ID).await.unwrap();
        c.exit_order(ORDER_ID, Product::Bo).await.unwrap();
        c.place_gtt(gtt()).await.unwrap();
        c.modify_gtt(GTT_ID, modify_gtt()).await.unwrap();
        c.cancel_gtt(GTT_ID).await.unwrap();
        c.place_oco(oco()).await.unwrap();
        c.modify_oco(OCO_ID, modify_oco()).await.unwrap();
        c.cancel_oco(OCO_ID).await.unwrap();
        c.order_margin(margin()).await.unwrap();
    });
    let (info, warn) = orders_log(&logs.text());
    let words: Vec<String> = info
        .iter()
        .map(|l| l.split(" in ").next().unwrap().to_owned())
        .collect();
    assert_eq!(
        words,
        [
            "PlaceOrder accepted order_id=26110700000001",
            "ModifyOrder accepted order_id=26110700000001",
            "CancelOrder accepted order_id=26111000000001",
            "ExitSNOOrder accepted order_id=26111000000001",
            "PlaceGTTOrder accepted al_id=26111200000010",
            "ModifyGTTOrder accepted al_id=26111200000010",
            "CancelGTTOrder accepted al_id=26111200000010",
            "PlaceOCOOrder accepted al_id=26111800000001",
            "ModifyOCOOrder accepted al_id=26111800000001",
            "CancelOCOOrder accepted al_id=26111800000001",
        ],
        "order_margin is a read and logs no outcome line"
    );
    assert!(warn.is_empty(), "{warn:?}");
}

#[test]
fn an_unknown_timestamp_shape_in_acknowledgements_is_reported_once_per_client() {
    // The writes parse through the client's own shape registry, shared with its reads.
    let (logs, _guard) = capture_logs();
    let (c, transport) = client();
    transport.set_fallback(MemReply::ok(
        r#"{"stat":"Ok","norenordno":"26110700000001","request_time":"2026/11/10 10:00"}"#,
    ));
    run(async {
        c.place_order(limit_order()).await.unwrap();
        c.place_order(limit_order()).await.unwrap();
        c.cancel_order(ORDER_ID).await.unwrap();
    });
    let shapes: Vec<String> = logged(&logs.text(), "WARN", "tradesmart")
        .into_iter()
        .filter(|l| l.starts_with("Unrecognised timestamp format"))
        .collect();
    assert_eq!(shapes.len(), 1, "{shapes:?}");
}

#[test]
fn a_float_price_is_sent_as_its_shortest_text() {
    let (c, transport) = client();
    transport.script([MemReply::ok(&fixture("place_order_success.json"))]);
    run(c.place_order(limit_order().price(Price::from_f64(101.1)))).unwrap();
    assert!(
        transport.requests()[0].body.contains(r#""prc":"101.1","#),
        "{}",
        transport.requests()[0].body
    );
}

#[test]
fn the_configured_algo_id_is_sent_last_and_a_call_s_own_overrides_it() {
    let (c, transport) = client_with(ClientConfig {
        algo_id: Some("700001".to_owned()),
        ..config()
    });
    transport.set_fallback(MemReply::ok(&fixture("place_order_success.json")));
    run(async {
        c.place_order(limit_order()).await.unwrap();
        c.place_order(limit_order().algo_id("700002"))
            .await
            .unwrap();
        c.modify_order(ORDER_ID, modify()).await.unwrap();
        c.cancel_order(ORDER_ID).await.unwrap();
    });
    let bodies: Vec<String> = transport.requests().into_iter().map(|r| r.body).collect();
    assert!(
        bodies[0].ends_with(r#""algo_id":"700001"}"#),
        "{}",
        bodies[0]
    );
    assert!(
        bodies[1].ends_with(r#""algo_id":"700002"}"#),
        "{}",
        bodies[1]
    );
    assert!(
        bodies[2].ends_with(r#""algo_id":"700001"}"#),
        "{}",
        bodies[2]
    );
    assert!(!bodies[3].contains("algo_id"), "{}", bodies[3]);
}

#[test]
fn place_order_without_an_order_number_is_unknown() {
    for body in [
        r#"{"stat":"Ok"}"#,
        r#"{"stat":"Ok","norenordno":"  "}"#,
        r#"{"stat":"Ok","norenordno":true}"#,
    ] {
        let (c, transport) = client();
        transport.script([MemReply::ok(body)]);
        let err = run(c.place_order(limit_order())).unwrap_err();
        assert!(err.is_order_status_unknown(), "{body}: {err}");
        assert!(err.to_string().contains("orders()"), "{err}");
        assert_eq!(transport.count(), 1);
    }
}

#[test]
fn place_order_returns_a_numeric_order_number_as_its_text_untrimmed() {
    let (c, transport) = client();
    transport.script([
        MemReply::ok(r#"{"stat":"Ok","norenordno":26110700000001}"#),
        MemReply::ok(r#"{"stat":"Ok","norenordno":" 26110700000002 "}"#),
    ]);
    assert_eq!(run(c.place_order(limit_order())).unwrap(), "26110700000001");
    assert_eq!(
        run(c.place_order(limit_order())).unwrap(),
        " 26110700000002 "
    );
}

#[test]
fn modify_order_returns_the_order_number_else_the_result_else_the_callers_id() {
    let (c, transport) = client();
    transport.script([
        MemReply::ok(r#"{"stat":"Ok","norenordno":" 26111000000009 "}"#),
        MemReply::ok(&fixture("cancel_order_ack_live_shape.json")),
        MemReply::ok(r#"{"stat":"Ok","norenordno":" ","result":" "}"#),
        MemReply::ok(r#"{"stat":"Ok","norenordno":false}"#),
    ]);
    run(async {
        assert_eq!(
            c.modify_order("26111000000005", modify()).await.unwrap(),
            "26111000000009"
        );
        assert_eq!(
            c.modify_order("26111000000005", modify()).await.unwrap(),
            ORDER_ID
        );
        assert_eq!(
            c.modify_order("26111000000005", modify()).await.unwrap(),
            "26111000000005"
        );
        let err = c
            .modify_order("26111000000005", modify())
            .await
            .unwrap_err();
        assert!(err.is_order_status_unknown(), "{err}");
    });
}

#[test]
fn cancel_and_exit_return_the_callers_id() {
    let (c, transport) = client();
    transport.script([
        MemReply::ok(&fixture("cancel_order_ack_live_shape.json")),
        MemReply::ok(&fixture("cancel_order_success.json")),
    ]);
    run(async {
        assert_eq!(
            c.cancel_order("26111000000005").await.unwrap(),
            "26111000000005"
        );
        assert_eq!(
            c.exit_order("26111000000005", Product::Co).await.unwrap(),
            "26111000000005"
        );
    });
    let sent = transport.requests();
    assert_eq!(
        sent[0].body,
        r#"jData={"uid":"SYNTH01","norenordno":"26111000000005"}"#
    );
    assert_eq!(
        sent[1].body,
        r#"jData={"uid":"SYNTH01","norenordno":"26111000000005","prd":"H"}"#
    );
}

#[test]
fn order_margin_is_a_read_retried_on_503_and_decoded() {
    let (c, transport) = client();
    transport.script([
        MemReply::status(503, r#"{"stat":"Not_Ok","emsg":"busy"}"#),
        MemReply::ok(&fixture("order_margin_success.json")),
    ]);
    let margin =
        run(c.order_margin(margin().price(Price::text("2000.05")).order_id(ORDER_ID))).unwrap();
    assert_eq!(transport.count(), 2);
    assert_eq!(margin.marginused.unwrap().to_string(), "1598.00");
    assert_eq!(margin.cash.unwrap().to_string(), "0.00");
    assert_eq!(margin.remarks.as_deref(), Some("Insufficient Balance"));
    assert!(transport.requests()[1].url.ends_with("/GetOrderMargin"));
    assert!(
        transport.requests()[1]
            .body
            .ends_with(r#""prctyp":"LMT","norenordno":"26111000000001"}"#),
        "{}",
        transport.requests()[1].body
    );
}

#[test]
fn an_unreadable_margin_reply_is_a_response_parse_error() {
    // `OrderMargin` is not lenient: a field that fails its type fails the reply, named by its key only.
    let (c, transport) = client();
    transport.script([
        MemReply::ok(r#"{"stat":"Ok","cash":true}"#),
        MemReply::ok("[1]"),
    ]);
    let err = run(c.order_margin(margin())).unwrap_err();
    assert!(err.is_response_parse(), "{err}");
    assert_eq!(
        err.to_string(),
        "Could not parse GetOrderMargin response (fields: cash)"
    );
    let err = run(c.order_margin(margin())).unwrap_err();
    assert!(err.is_response_parse(), "{err}");
    assert_eq!(transport.count(), 2, "a parse failure is not retried");
}

#[test]
fn a_gtt_word_in_any_case_with_an_alert_id_succeeds_and_a_blank_alert_id_is_unknown() {
    let (c, transport) = client();
    transport.script([
        MemReply::ok(r#"{"stat":"oi CREATED","al_id":"26111200000011"}"#),
        MemReply::ok(r#"{"stat":"Oi created","al_id":"  "}"#),
        MemReply::ok(r#"{"stat":"Oi created"}"#),
    ]);
    run(async {
        assert_eq!(c.place_gtt(gtt()).await.unwrap(), "26111200000011");
        for _ in 0..2 {
            let err = c.place_gtt(gtt()).await.unwrap_err();
            assert!(err.is_order_status_unknown(), "{err}");
            assert!(err.to_string().contains("pending_gtts()"), "{err}");
        }
    });
    assert_eq!(transport.count(), 3);
}

#[test]
fn the_oco_words_succeed() {
    let (c, transport) = client();
    transport.script([
        MemReply::ok(&fixture("place_oco_success.json")),
        MemReply::ok(&fixture("modify_oco_success.json")),
        MemReply::ok(&fixture("cancel_oco_success.json")),
    ]);
    run(async {
        assert_eq!(c.place_oco(oco()).await.unwrap(), OCO_ID);
        assert_eq!(c.modify_oco(OCO_ID, modify_oco()).await.unwrap(), OCO_ID);
        assert_eq!(c.cancel_oco(OCO_ID).await.unwrap(), OCO_ID);
    });
    let sent = transport.requests();
    assert!(sent[0].url.ends_with("/PlaceOCOOrder"));
    assert!(sent[1].url.ends_with("/ModifyOCOOrder"));
    assert!(
        sent[1]
            .body
            .starts_with(r#"jData={"uid":"SYNTH01","al_id":"26111800000001","tsym":"#),
        "{}",
        sent[1].body
    );
    assert_eq!(
        sent[2].body,
        r#"jData={"uid":"SYNTH01","al_id":"26111800000001"}"#
    );
}

#[test]
fn invalid_oi_on_a_modify_or_cancel_is_a_rejection() {
    let (logs, _guard) = capture_logs();
    let (c, transport) = client();
    transport.set_fallback(MemReply::ok(&fixture("modify_oco_invalid.json")));
    let errors = run(async {
        vec![
            c.modify_oco(OCO_ID, modify_oco()).await.unwrap_err(),
            c.cancel_oco(OCO_ID).await.unwrap_err(),
            c.modify_gtt(GTT_ID, modify_gtt()).await.unwrap_err(),
            c.cancel_gtt(GTT_ID).await.unwrap_err(),
        ]
    });
    for err in &errors {
        assert!(matches!(err, Error::OrderRejected(_)), "{err:?}");
        assert_eq!(err.to_string(), "Invalid Oi");
    }
    assert_eq!(transport.count(), 4);
    let (info, warn) = orders_log(&logs.text());
    assert_eq!(info.len(), 4, "{info:?}");
    assert!(
        info.iter().all(|l| l.contains(" rejected al_id=")),
        "{info:?}"
    );
    assert!(warn.is_empty(), "{warn:?}");
}

/// Runs `call` against a fresh client answering every request with `reply` and checks an unknown outcome: one
/// request, one `<endpoint> unknown <id key>=<id>` line and the WARNING naming `pending_gtts()`.
fn assert_unknown_once<F>(reply: &str, endpoint: &str, id: &str, call: F)
where
    F: for<'c> FnOnce(
        &'c AsyncTradeSmart,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<String, Error>> + 'c>,
    >,
{
    let (logs, _guard) = capture_logs();
    let (c, transport) = client();
    transport.set_fallback(MemReply::ok(reply));
    let err = run(call(&c)).unwrap_err();
    assert!(err.is_order_status_unknown(), "{endpoint}: {err}");
    assert_eq!(transport.count(), 1, "{endpoint}: sent once, never retried");
    let (info, warn) = orders_log(&logs.text());
    assert_eq!(info.len(), 1, "{endpoint}: {info:?}");
    assert!(
        info[0].starts_with(&format!("{endpoint} unknown al_id={id} in ")),
        "{endpoint}: {info:?}"
    );
    assert_eq!(
        warn,
        [format!(
            "{endpoint}: order status unknown; check pending_gtts() before acting"
        )]
    );
}

#[test]
fn invalid_oi_on_a_place_is_unknown() {
    let invalid = fixture("modify_oco_invalid.json");
    assert_unknown_once(&invalid, "PlaceOCOOrder", "-", |c| {
        Box::pin(c.place_oco(oco()))
    });
    assert_unknown_once(&invalid, "PlaceGTTOrder", "-", |c| {
        Box::pin(c.place_gtt(gtt()))
    });
}

#[test]
fn the_documented_cancel_word_is_unknown() {
    let reply = r#"{"stat":"Oi delete success","al_id":"26111200000010"}"#;
    assert_unknown_once(reply, "CancelGTTOrder", GTT_ID, |c| {
        Box::pin(c.cancel_gtt(GTT_ID))
    });
    assert_unknown_once(reply, "CancelOCOOrder", OCO_ID, |c| {
        Box::pin(c.cancel_oco(OCO_ID))
    });
}

#[test]
fn a_changed_alert_id_is_returned_as_sent_with_one_debug_line() {
    let (logs, _guard) = capture_logs();
    let (c, transport) = client();
    transport.script([
        MemReply::ok(r#"{"stat":"Oi replaced","al_id":"26111200000077"}"#),
        MemReply::ok(&fixture("cancel_gtt_success.json")),
    ]);
    run(async {
        assert_eq!(
            c.modify_gtt(GTT_ID, modify_gtt()).await.unwrap(),
            "26111200000077"
        );
        assert_eq!(c.cancel_gtt(GTT_ID).await.unwrap(), GTT_ID);
    });
    let debug = logged(&logs.text(), "DEBUG", "tradesmart");
    assert_eq!(
        debug,
        ["ModifyGTTOrder: the acknowledged alert id differs from the one sent"]
    );
}

#[test]
fn a_price_band_refusal_is_a_price_band_error_and_an_order_rejection() {
    let (logs, _guard) = capture_logs();
    let (c, transport) = client();
    transport.script([MemReply::ok(
        r#"{"stat":"Not_Ok","emsg":"RED:17070: The Price is out of the current LPP range."}"#,
    )]);
    let err = run(c.place_order(limit_order())).unwrap_err();
    assert!(err.is_price_band(), "{err:?}");
    assert!(err.is_order_rejected(), "{err:?}");
    assert_eq!(err.contract_name(), "PriceBandError");
    assert_eq!(transport.count(), 1);
    let (info, _) = orders_log(&logs.text());
    assert!(
        info[0].starts_with("PlaceOrder rejected order_id=- in "),
        "{info:?}"
    );
}

#[test]
fn invalid_parameters_send_nothing_and_log_no_outcome_line() {
    let (logs, _guard) = capture_logs();
    let (c, transport) = client();
    let err = run(c.place_order(
        PlaceOrderParams::new(
            Exchange::Unknown("XYZ".to_owned()),
            "TESTCO-EQ",
            0,
            TransactionType::Buy,
            Product::Cnc,
            OrderType::Limit,
        )
        .price(Price::text("-1"))
        .disclosed_quantity(-1),
    ))
    .unwrap_err();
    let Error::RequestValidation(rve) = &err else {
        panic!("{err:?}");
    };
    let mut fields: Vec<String> = rve.errors.iter().flat_map(|e| e.loc.clone()).collect();
    fields.sort();
    assert_eq!(fields, ["dscqty", "exch", "prc", "qty"]);
    assert_eq!(
        rve.message,
        "Invalid request parameters: dscqty, exch, prc, qty"
    );
    for shown in [err.to_string(), format!("{err:?}")] {
        assert!(!shown.contains("TESTCO"), "{shown}");
        assert!(!shown.contains("XYZ"), "{shown}");
    }
    assert_eq!(transport.count(), 0);
    let (info, warn) = orders_log(&logs.text());
    assert!(info.is_empty() && warn.is_empty(), "{info:?} {warn:?}");
}

/// The sorted wire paths (`a.b`, whole) of a `RequestValidation` error's entries; a cross-field rule has none.
fn fields_of(err: &Error) -> Vec<String> {
    let Error::RequestValidation(rve) = err else {
        panic!("{err:?}");
    };
    let mut fields: Vec<String> = rve
        .errors
        .iter()
        .filter(|e| !e.loc.is_empty())
        .map(|e| e.loc.join("."))
        .collect();
    fields.sort();
    fields
}

/// The kind of the entry at `path` (dotted).
fn kind_at(err: &Error, path: &str) -> String {
    let Error::RequestValidation(rve) = err else {
        panic!("{err:?}");
    };
    rve.errors
        .iter()
        .find(|e| e.loc.join(".") == path)
        .unwrap_or_else(|| panic!("no entry at {path}: {err:?}"))
        .kind
        .clone()
}

#[test]
fn every_number_that_is_a_setter_is_refused_as_missing_when_not_set() {
    // Prices, trigger values and the tag are named setters; leaving a required one
    // unset is a `missing` refusal on its wire key, nothing sent, no outcome line.
    let (logs, _guard) = capture_logs();
    let (c, transport) = client();
    let gtt_bare = || {
        PlaceGttParams::new(
            Exchange::Nse,
            "TESTCO-EQ",
            GttAlertType::LtpBelow,
            1,
            TransactionType::Buy,
            Product::Cnc,
            OrderType::Limit,
        )
        .price(Price::text("1500"))
    };
    let modify_gtt_bare = || {
        ModifyGttParams::new(
            Exchange::Nse,
            "TESTCO-EQ",
            GttAlertType::LtpBelow,
            1,
            TransactionType::Buy,
            Product::Cnc,
            OrderType::Limit,
        )
        .price(Price::text("1500"))
    };
    let oco_with = |stop_loss: OcoLeg, target: OcoLeg| {
        PlaceOcoParams::new(
            Exchange::Nse,
            "TESTCO-EQ",
            TransactionType::Buy,
            1,
            Product::Cnc,
            stop_loss,
            target,
        )
    };
    let (sl, tg) = legs();
    let cases: Vec<(&str, Result<String, Error>, Vec<&str>)> = run(async {
        vec![
            (
                "margin price",
                c.order_margin(OrderMarginParams::new(
                    Exchange::Nse,
                    "TESTCO-EQ",
                    1,
                    Product::Cnc,
                    TransactionType::Buy,
                    OrderType::Limit,
                ))
                .await
                .map(|_| String::new()),
                vec!["prc"],
            ),
            (
                "GTT trigger value and tag",
                c.place_gtt(gtt_bare()).await,
                vec!["d", "remarks"],
            ),
            (
                "GTT trigger value",
                c.place_gtt(gtt_bare().tag("t")).await,
                vec!["d"],
            ),
            (
                "GTT tag",
                c.place_gtt(gtt_bare().trigger_value(Price::from(1500)))
                    .await,
                vec!["remarks"],
            ),
            (
                "GTT modify: trigger value, tag and both validities",
                c.modify_gtt(GTT_ID, modify_gtt_bare()).await,
                vec!["d", "remarks", "ret", "validity"],
            ),
            (
                "OCO stop-loss trigger value",
                c.place_oco(oco_with(
                    OcoLeg::new().price(Price::text("1440")),
                    tg.clone(),
                ))
                .await,
                vec!["oivariable.0.d"],
            ),
            (
                "OCO target trigger value",
                c.place_oco(oco_with(
                    sl.clone(),
                    OcoLeg::new().price(Price::text("1160")),
                ))
                .await,
                vec!["oivariable.1.d"],
            ),
            (
                "OCO modify: both validities",
                c.modify_oco(
                    OCO_ID,
                    ModifyOcoParams::new(
                        Exchange::Nse,
                        "TESTCO-EQ",
                        TransactionType::Buy,
                        1,
                        Product::Cnc,
                        sl.clone(),
                        tg.clone(),
                    ),
                )
                .await,
                vec!["ret", "validity"],
            ),
        ]
    });
    for (name, result, want) in cases {
        let err = result.expect_err(name);
        assert_eq!(fields_of(&err), want, "{name}: {err:?}");
        for path in want {
            assert_eq!(kind_at(&err, path), "missing", "{name}: {path}");
        }
    }
    assert_eq!(transport.count(), 0);
    let (info, warn) = orders_log(&logs.text());
    assert!(info.is_empty() && warn.is_empty(), "{info:?} {warn:?}");
}

#[test]
fn rules_beyond_the_vectors_name_their_wire_keys_and_send_nothing() {
    let (c, transport) = client();
    transport.set_fallback(MemReply::ok(&fixture("place_oco_success.json")));
    let leg_sl = |tp: &str| {
        OcoLeg::new()
            .trigger_value(Price::text("1430"))
            .price(Price::text("1440"))
            .order_type(OrderType::Sl)
            .trigger_price(Price::text(tp))
    };
    let (sl, tg) = legs();
    let cases: Vec<(&str, Result<String, Error>, Vec<&str>)> = run(async {
        vec![
            (
                "a NaN float price",
                c.place_order(limit_order().price(Price::from_f64(f64::NAN)))
                    .await,
                vec!["prc"],
            ),
            (
                "a negative book loss price",
                c.place_order(limit_order().book_loss_price(Price::text("-5")))
                    .await,
                vec!["blprc"],
            ),
            (
                "an empty side, product and order type",
                c.place_order(
                    PlaceOrderParams::new(
                        Exchange::Nse,
                        "TESTCO-EQ",
                        1,
                        TransactionType::Unknown(String::new()),
                        Product::Unknown("XX".to_owned()),
                        OrderType::Unknown("STOP".to_owned()),
                    )
                    .price(Price::from(1)),
                )
                .await,
                vec!["prctyp", "prd", "trantype"],
            ),
            (
                "modify with an unknown validity",
                c.modify_order(
                    ORDER_ID,
                    modify().validity(Validity::Unknown("GTC".to_owned())),
                )
                .await,
                vec!["ret"],
            ),
            (
                "modify with an empty order id",
                c.modify_order("", modify()).await,
                vec!["norenordno"],
            ),
            (
                "exit with an unknown product",
                c.exit_order(ORDER_ID, Product::Unknown("XYZ".to_owned()))
                    .await,
                vec!["prd"],
            ),
            (
                "exit with a known product that is not CO or BO",
                c.exit_order(ORDER_ID, Product::Mis).await,
                vec![],
            ),
            (
                "a negative margin price",
                c.order_margin(margin().price(Price::text("-1")))
                    .await
                    .map(|_| String::new()),
                vec!["prc"],
            ),
            (
                "an OCO blank tag",
                c.place_oco(oco().tag("  ")).await,
                vec!["remarks"],
            ),
            (
                "an OCO negative leg trigger price",
                c.place_oco(PlaceOcoParams::new(
                    Exchange::Nse,
                    "TESTCO-EQ",
                    TransactionType::Buy,
                    1,
                    Product::Cnc,
                    leg_sl("-1"),
                    tg.clone(),
                ))
                .await,
                vec!["place_order_params.trgprc"],
            ),
            (
                "an OCO zero leg trigger price on SL",
                c.place_oco(PlaceOcoParams::new(
                    Exchange::Nse,
                    "TESTCO-EQ",
                    TransactionType::Buy,
                    1,
                    Product::Cnc,
                    leg_sl("0"),
                    tg.clone(),
                ))
                .await,
                vec!["place_order_params.trgprc"],
            ),
            (
                "an OCO zero price on a LIMIT leg",
                c.place_oco(PlaceOcoParams::new(
                    Exchange::Nse,
                    "TESTCO-EQ",
                    TransactionType::Buy,
                    1,
                    Product::Cnc,
                    sl.clone(),
                    OcoLeg::new()
                        .trigger_value(Price::text("1170"))
                        .price(Price::from(0)),
                ))
                .await,
                vec!["place_order_params_leg2.prc"],
            ),
            (
                "an OCO unknown side (no side check)",
                c.place_oco(PlaceOcoParams::new(
                    Exchange::Nse,
                    "TESTCO-EQ",
                    TransactionType::Unknown("HOLD".to_owned()),
                    1,
                    Product::Cnc,
                    tg.clone(),
                    sl.clone(),
                ))
                .await,
                vec!["trantype"],
            ),
            (
                "a GTT modify with a blank alert id",
                c.modify_gtt(" ", modify_gtt()).await,
                vec!["al_id"],
            ),
            (
                "an OCO cancel with a blank alert id",
                c.cancel_oco("\t").await,
                vec!["al_id"],
            ),
        ]
    });
    for (name, result, want) in cases {
        let err = result.expect_err(name);
        assert_eq!(fields_of(&err), want, "{name}: {err:?}");
        let Error::RequestValidation(rve) = &err else {
            unreachable!()
        };
        for field in &want {
            assert!(rve.message.contains(field), "{name}: {}", rve.message);
        }
        for shown in [err.to_string(), format!("{err:?}")] {
            for value in ["TESTCO", "2000.05", "1430", "1440", "1170", "XYZ", "HOLD"] {
                assert!(!shown.contains(value), "{name}: {shown} shows {value}");
            }
        }
    }
    assert_eq!(transport.count(), 0);
    // A disclosed quantity equal to the quantity is kept.
    transport.set_fallback(MemReply::ok(&fixture("place_order_success.json")));
    run(c.place_order(limit_order().disclosed_quantity(1))).unwrap();
    assert!(transport.requests()[0].body.contains(r#""dscqty":"1""#));
}

#[test]
fn the_vector_builder_expresses_a_missing_required_argument() {
    use crate::client::params::ParamsBuilder;
    use crate::core::json::parse_json;
    let args = parse_json(
        br#"{"exchange":"NSE","quantity":1,"transaction_type":"BUY","product":"CNC","order_type":"MARKET"}"#,
    )
    .unwrap();
    let RawValue::Object(args) = args else {
        panic!()
    };
    let (c, transport) = client();
    let b = ParamsBuilder::from_vector(&args);
    let err = run(c.place_order(b.place_order())).unwrap_err();
    assert_eq!(fields_of(&err), ["tsym"]);
    let err = run(c.place_oco(b.place_oco())).unwrap_err();
    assert_eq!(
        fields_of(&err),
        ["place_order_params", "place_order_params_leg2", "tsym"]
    );
    let err = run(c.modify_gtt(GTT_ID, b.modify_gtt())).unwrap_err();
    assert_eq!(
        fields_of(&err),
        ["ai_t", "d", "remarks", "ret", "tsym", "validity"],
        "a modify has no default validities"
    );
    // A tag that was never given is missing, not a blank text.
    assert_eq!(kind_at(&err, "remarks"), "missing");
    assert_eq!(kind_at(&err, "d"), "missing");
    assert_eq!(transport.count(), 0);
}

#[test]
fn a_rule_spanning_several_fields_is_named_by_its_message() {
    let (c, transport) = client();
    let err = run(c.place_order(limit_order().price(Price::from(0)))).unwrap_err();
    let Error::RequestValidation(rve) = &err else {
        panic!("{err:?}");
    };
    assert_eq!(rve.errors.len(), 1);
    assert!(rve.errors[0].loc.is_empty());
    assert_eq!(
        rve.message,
        format!("Invalid request parameters: {}", rve.errors[0].msg)
    );
    assert_eq!(transport.count(), 0);
}

#[test]
fn an_unknown_enum_text_given_through_unknown_is_resolved_like_a_word() {
    let (c, transport) = client();
    transport.script([MemReply::ok(&fixture("place_order_success.json"))]);
    run(c.place_order(
        PlaceOrderParams::new(
            Exchange::Unknown(" nse ".to_owned()),
            "TESTCO-EQ",
            1,
            TransactionType::Unknown("buy".to_owned()),
            Product::Unknown("cnc".to_owned()),
            OrderType::Unknown("limit".to_owned()),
        )
        .price(Price::from(5)),
    ))
    .unwrap();
    assert!(
        transport.requests()[0]
            .body
            .contains(r#""exch":"NSE","tsym":"TESTCO-EQ","qty":"1","prc":"5","prd":"C","trantype":"B","prctyp":"LMT""#),
        "{}",
        transport.requests()[0].body
    );
}

#[test]
fn a_closed_client_refuses_an_order_and_logs_not_sent() {
    let (logs, _guard) = capture_logs();
    let (c, transport) = client();
    run(async {
        c.close().await;
        let err = c.place_order(limit_order()).await.unwrap_err();
        assert!(err.is_configuration(), "{err}");
    });
    assert_eq!(transport.count(), 0);
    let (info, _) = orders_log(&logs.text());
    assert!(
        info[0].starts_with("PlaceOrder not_sent order_id=- in "),
        "{info:?}"
    );
}

// ---- a price read back, over a loopback server ----

mod loopback {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    use crate::testsupport::loopback_url;

    /// A one-connection-at-a-time HTTP/1.1 server answering `/OrderBook` with one order row priced `"101.10"` and
    /// everything else with an order acknowledgement; it records every `(path, body)`.
    pub(super) struct Server {
        pub(super) base: String,
        pub(super) seen: Arc<Mutex<Vec<(String, String)>>>,
        task: tokio::task::JoinHandle<()>,
    }

    pub(super) const ROW: &str = r#"[{"stat":"Ok","norenordno":"26111000000001","exch":"NSE","tsym":"TESTCO-EQ","qty":"1","prc":"101.10","prctyp":"LMT","prd":"C","trantype":"B","status":"OPEN"}]"#;

    impl Server {
        pub(super) async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = loopback_url(&format!("http://{}", listener.local_addr().unwrap()));
            let seen = Arc::new(Mutex::new(Vec::new()));
            let task = tokio::spawn({
                let seen = seen.clone();
                async move {
                    while let Ok((stream, _)) = listener.accept().await {
                        let seen = seen.clone();
                        tokio::spawn(async move {
                            let mut reader = BufReader::new(stream);
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                                    return;
                                }
                                let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
                                let mut length = 0usize;
                                loop {
                                    let mut header = String::new();
                                    if reader.read_line(&mut header).await.unwrap_or(0) == 0 {
                                        return;
                                    }
                                    if header == "\r\n" {
                                        break;
                                    }
                                    if let Some((name, value)) = header.trim_end().split_once(':') {
                                        if name.eq_ignore_ascii_case("content-length") {
                                            length = value.trim().parse().unwrap();
                                        }
                                    }
                                }
                                let mut body = vec![0u8; length];
                                if reader.read_exact(&mut body).await.is_err() {
                                    return;
                                }
                                let answer = if path.ends_with("/OrderBook") {
                                    ROW
                                } else {
                                    r#"{"stat":"Ok","result":"26111000000001"}"#
                                };
                                seen.lock()
                                    .unwrap()
                                    .push((path, String::from_utf8(body).unwrap()));
                                let reply = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{answer}",
                                    answer.len()
                                );
                                if reader.get_mut().write_all(reply.as_bytes()).await.is_err() {
                                    return;
                                }
                            }
                        });
                    }
                }
            });
            Self { base, seen, task }
        }

        pub(super) async fn stop(self) {
            self.task.abort();
            let _ = self.task.await;
        }
    }
}

#[tokio::test]
async fn a_price_read_from_an_order_row_goes_back_with_its_digits() {
    // The order book read through `orders()`, its row's price sent back through `modify_order`.
    let server = loopback::Server::start().await;
    let c = AsyncTradeSmart::new(
        ID,
        ClientOptions::default()
            .config(ClientConfig {
                base_url: format!("{}/api", server.base),
                ..ClientConfig::default()
            })
            .access_token("synthetic-token-0001"),
    )
    .unwrap();
    let book = c.orders().await.unwrap();
    assert_eq!(book.len(), 1);
    let row = &book[0];
    let price = row.price.unwrap();
    assert_eq!(price.to_string(), "101.10");
    // Two equal decimals parsed separately compare equal, whatever their scale.
    assert_eq!(price, Decimal::from_str_exact("101.1").unwrap());

    let id = c
        .modify_order(
            row.order_id.as_deref().unwrap(),
            ModifyOrderParams::new(
                Exchange::Nse,
                row.tradingsymbol.as_deref().unwrap(),
                row.quantity.unwrap(),
                OrderType::Limit,
                Product::Cnc,
            )
            .price(price),
        )
        .await
        .unwrap();
    assert_eq!(id, ORDER_ID);
    let seen = server.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].0, "/api/ModifyOrder");
    assert!(
        seen[1].1.contains(r#""prc":"101.10","#),
        "the wire text must be exactly 101.10: {}",
        seen[1].1
    );
    c.close().await;
    server.stop().await;
}
