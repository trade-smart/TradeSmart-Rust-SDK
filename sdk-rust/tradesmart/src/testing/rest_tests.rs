//! The offline broker's REST side from inside the crate: the shared `jData` decoder against the encoding vectors,
//! the reply helpers, the raw HTTP edges a client never produces, and held requests ending with the broker.

use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use rust_decimal::Decimal;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::drills::Drill;
use super::replies::{average_text, price_text, retry_after_seconds};
use super::rest::next_expiry;
use super::{OfflineBroker, invalid_input};
use crate::core::jdata::{decode_jdata, encode_jdata};
use crate::raw::{RawObject, RawValue};
use crate::testsupport::{load_vectors, object, string};

fn dec(text: &str) -> Decimal {
    text.parse().unwrap()
}

/// A vector's `input.payload` (a list of `[key, value]` pairs) as the object the body should decode to: the values
/// are the wire strings and nested objects and lists, as JSON reads them.
fn vector_object_value(pairs: &RawValue) -> RawObject {
    let RawValue::Array(pairs) = pairs else {
        panic!("payload is not a list of pairs: {pairs:?}");
    };
    let mut out = RawObject::new();
    for pair in pairs {
        let RawValue::Array(kv) = pair else {
            panic!("not a pair: {pair:?}");
        };
        out.insert(string(&kv[0]).to_owned(), kv[1].clone());
    }
    out
}

#[test]
fn the_decoder_turns_every_encoded_vector_body_back_into_its_input() {
    let vectors = load_vectors("jdata_encoding.json");
    let mut decoded = 0;
    for case in &vectors.cases {
        let expected = object(&case.expected);
        let Some(body) = expected.get("body") else {
            continue; // a refusal: nothing was encoded
        };
        let input = vector_object_value(object(&case.input).get("payload").unwrap());
        let got = decode_jdata(string(body).as_bytes())
            .unwrap_or_else(|| panic!("{}: not decoded", case.name));
        assert_eq!(got, input, "{}", case.name);
        decoded += 1;
    }
    assert_eq!(decoded, 27, "every success case");
}

#[test]
fn the_decoder_reads_what_the_encoder_writes() {
    let payload = crate::payload::Payload::new()
        .with("uid", "SYNTH01")
        .with("remarks", "50% & more + tax")
        .with("legs", vec![crate::payload::Value::from("a=b")]);
    let mut body = Vec::new();
    encode_jdata(&payload, &mut body).unwrap();
    let got = decode_jdata(&body).unwrap();
    assert_eq!(
        got.get("remarks"),
        Some(&RawValue::String("50% & more + tax".to_owned()))
    );
    assert_eq!(
        got.get("legs"),
        Some(&RawValue::Array(vec![RawValue::String("a=b".to_owned())]))
    );
}

#[test]
fn the_decoder_refuses_a_body_without_one_json_object() {
    for body in [
        "",
        "uid=1",
        "jData=[1]",
        "jData=\"text\"",
        "jData={\"a\":\"1\"} trailing",
        "jData={broken",
    ] {
        assert_eq!(decode_jdata(body.as_bytes()), None, "{body:?}");
    }
    // Another form field before jData is skipped; %-escapes decode, a bad one stays as it is.
    let got = decode_jdata(b"x=1&jData={\"k\":\"%41%zz\"}").unwrap();
    assert_eq!(got.get("k"), Some(&RawValue::String("A%zz".to_owned())));
}

#[test]
fn prices_keep_at_least_two_decimals_and_averages_round_half_up() {
    assert_eq!(price_text(&dec("101.5")), "101.50");
    assert_eq!(price_text(&dec("101")), "101.00");
    assert_eq!(price_text(&dec("0.0525")), "0.0525");
    assert_eq!(average_text(&dec("101.125")), "101.13");
    assert_eq!(average_text(&dec("101.2")), "101.20");
    assert_eq!(average_text(&dec("-2.005")), "-2.01");
}

#[test]
fn retry_after_is_whole_seconds_rounded_up() {
    assert_eq!(retry_after_seconds(Duration::from_millis(500)), "1");
    assert_eq!(retry_after_seconds(Duration::from_secs(2)), "2");
    assert_eq!(retry_after_seconds(Duration::ZERO), "0");
    assert_eq!(retry_after_seconds(Duration::from_millis(2001)), "3");
}

#[test]
fn a_login_expires_at_the_first_0600_ist_strictly_after_it() {
    let at = |text: &str| {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    };
    assert_eq!(
        next_expiry(at("2026-12-08T05:59:59+05:30")),
        at("2026-12-08T06:00:00+05:30")
    );
    assert_eq!(
        next_expiry(at("2026-12-08T06:00:00+05:30")),
        at("2026-12-09T06:00:00+05:30")
    );
    assert_eq!(
        next_expiry(Utc.with_ymd_and_hms(2026, 12, 31, 20, 0, 0).unwrap()),
        at("2027-01-01T06:00:00+05:30")
    );
}

#[test]
fn a_setter_refusal_names_the_problem_and_never_the_value() {
    let err = invalid_input("quote field \"lp\" must be a number");
    assert_eq!(err.contract_name(), "ValueError", "{err:?}");
    assert!(err.is_value(), "{err:?}");
    assert!(err.to_string().contains("must be a number"), "{err}");
}

/// One raw HTTP/1.1 exchange with the broker (a request a client never sends), the connection closed after it.
async fn raw_http(broker: &OfflineBroker, request: &str) -> String {
    let address = broker.address();
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    stream.read_to_end(&mut out).await.unwrap();
    String::from_utf8_lossy(&out).into_owned()
}

fn post(endpoint: &str, body: &str) -> String {
    format!(
        "POST /NorenWClientAPIv2/{endpoint} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\
         Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

#[tokio::test]
async fn an_unknown_path_is_not_found() {
    let broker = OfflineBroker::start(None).await.unwrap();
    let reply = raw_http(
        &broker,
        "GET /nothing HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(reply.starts_with("HTTP/1.1 404"), "{reply}");
    broker.close().await;
}

#[tokio::test]
async fn a_body_without_jdata_is_refused_and_recorded_and_keeps_the_drill_armed() {
    let broker = OfflineBroker::start(None).await.unwrap();
    broker
        .fail_next("Limits", Drill::Reject("armed".to_owned()))
        .unwrap();
    let reply = raw_http(&broker, &post("Limits", "uid=1")).await;
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    assert!(
        reply.contains("Invalid Input : jData is not a JSON object"),
        "{reply}"
    );
    let requests = broker.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].payload, RawObject::new());
    let reply = raw_http(&broker, &post("Limits", "jData={}")).await;
    assert!(reply.contains("\"emsg\":\"armed\""), "{reply}");
    broker.close().await;
}

#[tokio::test]
async fn a_held_request_ends_when_the_broker_closes() {
    let broker = OfflineBroker::start(None).await.unwrap();
    broker.fail_next("Limits", Drill::TimeoutAfterSend).unwrap();
    let address = broker.address();
    let held = tokio::spawn(async move {
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream
            .write_all(post("Limits", "jData={}").as_bytes())
            .await
            .unwrap();
        let mut out = Vec::new();
        // A reset or an end of stream: either way, no answer.
        let _ = stream.read_to_end(&mut out).await;
        out
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!held.is_finished(), "the request is held");
    broker.close().await;
    let answer = tokio::time::timeout(Duration::from_secs(5), held)
        .await
        .unwrap()
        .unwrap();
    assert!(answer.is_empty(), "{}", String::from_utf8_lossy(&answer));
}

#[tokio::test]
async fn two_brokers_share_nothing() {
    let one = OfflineBroker::start(None).await.unwrap();
    let two = OfflineBroker::start(None).await.unwrap();
    assert_ne!(one.address(), two.address());
    assert_ne!(one.config().instruments_dir, two.config().instruments_dir);
    let client = one.client().unwrap();
    let id = client
        .place_order(crate::PlaceOrderParams::new(
            crate::Exchange::Nse,
            "SBIN-EQ",
            1,
            crate::TransactionType::Buy,
            crate::Product::Mis,
            crate::OrderType::Market,
        ))
        .await
        .unwrap();
    assert_eq!(one.orders().len(), 1);
    assert_eq!(one.orders()[0].id, id);
    assert!(two.orders().is_empty());
    one.close().await;
    two.close().await;
}

#[test]
fn drills_show_what_they_do() {
    assert_eq!(
        format!(
            "{:?}",
            Drill::ServerError {
                status: 503,
                json: false
            }
        ),
        "ServerError { status: 503, json: false }"
    );
}

// ----- the routes, called directly with requests a client never sends -----

use super::replies::field;
use super::rest::{Action, Reply, handle};
use super::state::State;

/// A fresh state and a clock.
fn state() -> (State, DateTime<Utc>) {
    let now = crate::client::utc_now();
    (State::new("SYNTH01", now), now)
}

/// The reply of one call with `json` as the `jData` object.
fn call(state: &State, endpoint: &str, json: &str) -> Reply {
    let body = format!("jData={json}");
    handle(state, endpoint, body.as_bytes(), crate::client::utc_now())
}

/// The reply's body as an object.
fn body_of(reply: &Reply) -> RawObject {
    match crate::core::json::parse_json(&reply.body).unwrap() {
        RawValue::Object(o) => o,
        other => panic!("{other:?}"),
    }
}

fn emsg(reply: &Reply) -> String {
    field(&body_of(reply), "emsg")
}

const LIMIT_ORDER: &str = r#"{"uid":"SYNTH01","exch":"NSE","tsym":"SBIN-EQ","qty":"10","prc":"100","prd":"I","trantype":"B","prctyp":"LMT","ret":"DAY"}"#;

fn placed(state: &State) -> String {
    field(
        &body_of(&call(state, "PlaceOrder", LIMIT_ORDER)),
        "norenordno",
    )
}

#[test]
fn an_unusable_order_is_invalid_input_and_changes_nothing() {
    let (state, _) = state();
    let reply = call(
        &state,
        "PlaceOrder",
        r#"{"qty":"1.5","prctyp":"LMT","prc":"1"}"#,
    );
    assert_eq!(emsg(&reply), "Invalid Input : qty must be a whole number");
    let reply = call(
        &state,
        "PlaceOrder",
        r#"{"qty":"1","prctyp":"LMT","prc":"x"}"#,
    );
    assert_eq!(emsg(&reply), "Invalid Input : prc must be a number");
    let reply = call(
        &state,
        "PlaceOrder",
        r#"{"qty":"1","prctyp":"LMT","blprc":["1"]}"#,
    );
    assert_eq!(emsg(&reply), "Invalid Input : blprc must be a number");
    assert!(state.lock().orders.is_empty());
}

#[test]
fn a_modify_checks_the_quantity_and_follows_the_order_type() {
    let (state, now) = state();
    let id = placed(&state);
    state.lock().fill(&id, dec("100"), Some(4), now).unwrap();
    let modify = |json: &str| call(&state, "ModifyOrder", &json.replace("ID", &id));
    let reply = modify(r#"{"norenordno":"ID","qty":"4"}"#);
    // The refusal text exactly, with no "Invalid Input" prefix.
    assert_eq!(
        emsg(&reply),
        "quantity must be more than the filled quantity 4"
    );
    let reply = modify(r#"{"norenordno":"ID","qty":"x"}"#);
    assert_eq!(emsg(&reply), "Invalid Input : qty must be a number");
    let reply = modify(r#"{"norenordno":"ID","prctyp":"SL-LMT","prc":"99","trgprc":"99.5"}"#);
    assert_eq!(field(&body_of(&reply), "result"), id);
    let order = state.lock().find(&id).cloned().unwrap();
    assert_eq!(order.status, "TRIGGER_PENDING");
    assert_eq!(order.trigger_price, Some(dec("99.5")));
    modify(r#"{"norenordno":"ID","prctyp":"MKT"}"#);
    let order = state.lock().find(&id).cloned().unwrap();
    assert_eq!(
        (order.status.as_str(), order.price, order.trigger_price),
        ("OPEN", None, None)
    );
    let reply = modify(r#"{"norenordno":"ID","trgprc":"x"}"#);
    assert_eq!(emsg(&reply), "Invalid Input : trgprc must be a number");
    // NewAck, New, Fill and two replacements, newest first.
    assert_eq!(order.history.len(), 5);
    assert_eq!(field(&order.history[0], "rpt"), "Replaced");
}

#[test]
fn the_test_side_refuses_fills_that_do_not_fit() {
    let (state, now) = state();
    let id = placed(&state);
    let mut book = state.lock();
    for quantity in [0, 11] {
        assert_eq!(
            book.fill(&id, dec("1"), Some(quantity), now).unwrap_err(),
            "fill quantity must be 1 to 10"
        );
    }
    assert_eq!(book.find(&id).unwrap().history.len(), 2, "nothing changed");
    book.default_place = super::PlaceMode::Pending;
    let payload = decode_jdata(format!("jData={LIMIT_ORDER}").as_bytes()).unwrap();
    let pending = book.place(&payload, now).unwrap();
    let err = book.fill(&pending, dec("1"), None, now).unwrap_err();
    assert!(err.contains("it is PENDING"), "{err}");
    let err = book.trigger(&id, now).unwrap_err();
    assert!(err.contains("not TRIGGER_PENDING"), "{err}");
}

const GTT: &str = r#"{"uid":"SYNTH01","exch":"NSE","tsym":"SBIN-EQ","ai_t":"LTP_B_O","d":"96","validity":"GTT","remarks":"t","trantype":"B","prctyp":"LMT","prd":"C","ret":"DAY","qty":"5","prc":"95"}"#;

#[test]
fn gtt_writes_check_their_fields_and_alert_ids() {
    let (state, _) = state();
    let reply = call(&state, "PlaceGTTOrder", r#"{"exch":"NSE","d":"1"}"#);
    assert_eq!(
        emsg(&reply),
        "Invalid Input : tsym, ai_t, validity, remarks, trantype, prctyp, prd, ret, qty, prc required"
    );
    let reply = call(
        &state,
        "PlaceGTTOrder",
        &GTT.replace("\"d\":\"96\"", "\"d\":\"x\""),
    );
    assert_eq!(emsg(&reply), "Invalid Input : d must be a number");
    let reply = call(
        &state,
        "ModifyGTTOrder",
        &GTT.replacen('{', "{\"al_id\":\"404\",", 1),
    );
    assert_eq!(emsg(&reply), "GTT not found to Modify");
    let id = field(&body_of(&call(&state, "PlaceGTTOrder", GTT)), "al_id");
    let bad_qty = GTT
        .replacen('{', &format!("{{\"al_id\":\"{id}\","), 1)
        .replace("\"qty\":\"5\"", "\"qty\":\"q\"");
    let reply = call(&state, "ModifyGTTOrder", &bad_qty);
    assert_eq!(emsg(&reply), "Invalid Input : qty must be a number");
    // A GTT is never cancelled as an OCO.
    let reply = call(&state, "CancelOCOOrder", &format!("{{\"al_id\":\"{id}\"}}"));
    assert_eq!(field(&body_of(&reply), "stat"), "Invalid Oi");
}

const OCO: &str = r#"{"uid":"SYNTH01","exch":"NSE","tsym":"SBIN-EQ","ai_t":"LMT_BOS_O","validity":"GTT","oivariable":[{"var_name":"x","d":"95"},{"var_name":"y","d":"110"}],"place_order_params":{"trantype":"S","prctyp":"LMT","prd":"C","ret":"DAY","qty":"4","prc":"94.5","remarks":"t"},"place_order_params_leg2":{"trantype":"S","prctyp":"LMT","prd":"C","ret":"DAY","qty":"4","prc":"110"}}"#;

#[test]
fn oco_writes_check_their_triggers_and_legs() {
    let (state, _) = state();
    let triggers = "oivariable required: one trigger each for x and y";
    for (from, to, want) in [
        (
            "\"ai_t\":\"LMT_BOS_O\"",
            "\"ai_t\":\"LTP_A_O\"",
            "ai_t must be one of LMT_BOS_O, LMT_SOB_O",
        ),
        ("{\"var_name\":\"y\"", "{\"var_name\":\"x\"", triggers),
        ("\"d\":\"110\"", "\"d\":\"\"", triggers),
        ("{\"var_name\":\"x\",\"d\":\"95\"},", "", triggers),
        ("{\"var_name\":\"x\",\"d\":\"95\"}", "\"x\"", triggers),
        ("{\"var_name\":\"x\"", "{\"var_name\":\"z\"", triggers),
        ("\"oivariable\"", "\"oi\"", triggers),
        (
            "\"place_order_params_leg2\"",
            "\"leg\"",
            "place_order_params_leg2 required",
        ),
        (
            "\"qty\":\"4\",\"prc\":\"110\"",
            "\"prc\":\"110\"",
            "place_order_params_leg2: qty required",
        ),
        ("\"prc\":\"94.5\"", "\"prc\":\"p\"", "prc must be a number"),
        ("\"exch\":\"NSE\",", "", "exch required"),
    ] {
        let reply = call(&state, "PlaceOCOOrder", &OCO.replace(from, to));
        assert_eq!(emsg(&reply), format!("Invalid Input : {want}"), "{from}");
    }
    let reply = call(
        &state,
        "ModifyOCOOrder",
        &OCO.replace("\"exch\":\"NSE\",", ""),
    );
    assert_eq!(emsg(&reply), "Invalid Input : exch required");
    assert!(state.lock().pending.is_empty());
    let id = field(&body_of(&call(&state, "PlaceOCOOrder", OCO)), "al_id");
    // An OCO is never cancelled as a GTT.
    let reply = call(&state, "CancelGTTOrder", &format!("{{\"al_id\":\"{id}\"}}"));
    assert_eq!(emsg(&reply), "GTT not found to Cancel");
}

#[test]
fn market_data_routes_refuse_unusable_bounds() {
    let (state, _) = state();
    let no_data = "Error Occurred : 5 \"no data\"";
    let reply = call(
        &state,
        "GetOptionChain",
        r#"{"exch":"NFO","tsym":"X","strprc":"a","cnt":"1"}"#,
    );
    assert_eq!(
        emsg(&reply),
        "Invalid Input : strprc and cnt must be numbers"
    );
    let reply = call(
        &state,
        "GetOptionChain",
        r#"{"exch":"NFO","tsym":"X","strprc":"1","cnt":"1"}"#,
    );
    assert_eq!(emsg(&reply), no_data);
    let reply = call(
        &state,
        "TPSeries",
        r#"{"exch":"NSE","token":"1","st":"soon"}"#,
    );
    assert_eq!(
        emsg(&reply),
        "Invalid Input : st and et must be epoch seconds"
    );
    let reply = call(&state, "TPSeries", r#"{"exch":"NSE","token":"1"}"#);
    assert_eq!(emsg(&reply), no_data);
    let reply = call(
        &state,
        "EODChartData",
        r#"{"sym":"NSE:X","from":"1","to":"later"}"#,
    );
    assert_eq!(
        emsg(&reply),
        "Invalid Input : from and to must be epoch seconds"
    );
    let reply = call(&state, "GetSecurityInfo", r#"{"exch":"NSE","token":"1"}"#);
    assert_eq!(reply.status, 400);
}

#[test]
fn candle_times_become_wire_times() {
    let pairs = |time: &str| {
        vec![
            ("time".to_owned(), time.to_owned()),
            ("close".to_owned(), "1".to_owned()),
        ]
    };
    let row = super::replies::candle_row(&pairs("2026-12-01"));
    assert_eq!(field(&row, "time"), "01-12-2026 00:00:00");
    assert_eq!(field(&row, "ssboe"), "1796063400");
    assert_eq!(field(&row, "intc"), "1");
    let row = super::replies::eod_record(&pairs("2026-12-01T23:30:00+05:30"));
    assert_eq!(field(&row, "time"), "01-DEC-2026");
    assert_eq!(field(&row, "ssboe"), "1796083200");
    let row = super::replies::eod_record(&pairs("1 Dec"));
    assert_eq!(
        (field(&row, "time"), field(&row, "ssboe")),
        ("1 Dec".to_owned(), "0".to_owned())
    );
}

#[test]
fn drill_replies_have_their_shapes() {
    let (state, _) = state();
    let arm = |drill: Drill| {
        state
            .lock()
            .drills
            .entry("Limits".to_owned())
            .or_default()
            .push_back(drill);
    };
    arm(Drill::Reject(String::new()));
    assert_eq!(
        emsg(&call(&state, "Limits", "{}")),
        "Rejected by OfflineBroker"
    );
    arm(Drill::RateLimit(None));
    let reply = call(&state, "Limits", "{}");
    assert_eq!((reply.status, reply.retry_after.as_deref()), (429, None));
    arm(Drill::ServerError {
        status: 502,
        json: false,
    });
    let reply = call(&state, "Limits", "{}");
    assert_eq!(reply.status, 502);
    assert_eq!(
        String::from_utf8(reply.body).unwrap(),
        "<html><body><h1>502 Bad Gateway</h1></body></html>"
    );
    arm(Drill::Reject("first".to_owned()));
    arm(Drill::ConnectError);
    assert_eq!(emsg(&call(&state, "Limits", "{}")), "first");
    // A connect error queued behind another drill fires after the request was read: a reset.
    assert_eq!(call(&state, "Limits", "{}").action, Action::Cut);
    assert_eq!(call(&state, "Limits", "{}").status, 200);
}

#[test]
fn a_fixed_reply_overrides_a_route() {
    let (state, _) = state();
    state
        .lock()
        .replies
        .insert("Limits".to_owned(), br#"[{"stat":"Ok"}]"#.to_vec());
    assert_eq!(call(&state, "Limits", "{}").body, br#"[{"stat":"Ok"}]"#);
}

#[test]
fn instruments_derive_their_wire_fields() {
    let row = super::Instrument::new("MCX", "1", "CRUDEOIL-FUT")
        .kind("FUTCOM")
        .tick_size(dec("0.001"))
        .row()
        .unwrap();
    let got: Vec<String> = ["optt", "pp", "ti", "seg", "symname"]
        .iter()
        .map(|k| field(&row, k))
        .collect();
    assert_eq!(got, ["XX", "3", "0.001", "COM", "CRUDEOIL"]);
    assert_eq!(
        super::Instrument::new("NSE", "1", "X")
            .lot_size(0)
            .row()
            .unwrap_err(),
        "lot size must be a positive number"
    );
}

#[test]
fn positions_given_by_the_test_are_checked() {
    let (state, _) = state();
    let book = state.lock();
    let row = |prd: &str| {
        let mut o = RawObject::new();
        o.insert("prd".to_owned(), RawValue::String(prd.to_owned()));
        o.insert("netqty".to_owned(), RawValue::String("2".to_owned()));
        o
    };
    let err = book.position_rows(vec![row("XYZ")]).unwrap_err();
    assert!(err.contains("unknown product"), "{err}");
    let mut amount = row("NRML");
    amount.insert("rpnl".to_owned(), RawValue::String("lots".to_owned()));
    assert_eq!(
        book.position_rows(vec![amount]).unwrap_err(),
        "rpnl must be a number"
    );
    let rows = book.position_rows(vec![row("NRML")]).unwrap();
    assert_eq!(field(&rows[0], "prd"), "M");
    assert_eq!(field(&rows[0], "cfbuyqty"), "2");
}

#[tokio::test]
async fn setters_refuse_values_that_cannot_be_written() {
    let broker = OfflineBroker::start(None).await.unwrap();
    let bad = crate::payload::Payload::new().with("upldprc", crate::Price::text("1_0"));
    let err = broker.set_holdings(vec![bad]).unwrap_err();
    assert!(
        err.to_string().contains("\"upldprc\" must be a number"),
        "{err}"
    );
    let err = OfflineBroker::start(Some("A B")).await.unwrap_err();
    assert!(err.to_string().contains("white space"), "{err}");
    let err = broker.fail_next("", Drill::BadBody).unwrap_err();
    assert!(err.to_string().contains("must not be empty"), "{err}");
    for symbol in ["X", "Y"] {
        broker
            .add_instrument(super::Instrument::new("NSE", "1", symbol))
            .unwrap();
    }
    let client = broker.client().unwrap();
    let info = client
        .security_info(crate::Exchange::Nse, "1")
        .await
        .unwrap();
    // The same exchange and token replace an instrument.
    assert_eq!(info.tradingsymbol.unwrap().as_str(), "Y");
    broker.close().await;
}
