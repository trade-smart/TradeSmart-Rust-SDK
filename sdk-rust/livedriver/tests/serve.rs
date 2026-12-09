//! The driver's protocol loop against real blocking clients of an offline broker (loopback only, synthetic values):
//! every protocol method, the error replies, one SDK request per protocol request, the protocol violations, and
//! stdout carrying nothing but the protocol. Built only with `--cfg tradesmart_livedriver` (the response tap):
//! `sh scripts/livedriver-test.sh`.
#![cfg(tradesmart_livedriver)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use livedriver::errors::MaskingWriter;
use livedriver::protocol::{EXIT_OK, EXIT_VIOLATION, Hello, serve, tap};
use livedriver::values::{Json, parse_json};
use tradesmart::TradeSmart;
use tradesmart::livedriver_tap::{WireTap, tap_responses};
use tradesmart::testing::{Drill, Instrument, OfflineBroker};

const ACCOUNT: &str = "SYNTH01";
const NONCE: &str = "run-nonce-synthetic-0001";

/// An offline broker with the instruments the tests trade, and its runtime.
struct Setup {
    broker: OfflineBroker,
    runtime: tokio::runtime::Runtime,
}

impl Setup {
    fn new() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let broker = runtime
            .block_on(OfflineBroker::start(Some(ACCOUNT)))
            .unwrap();
        broker
            .add_instrument(Instrument::new("NSE", "3045", "ITC-EQ"))
            .unwrap();
        broker
            .add_instrument(
                Instrument::new("NFO", "2003", "NIFTY27NOV27C24000")
                    .lot_size(75)
                    .kind("OPTIDX")
                    .expiry(chrono::NaiveDate::from_ymd_opt(2027, 11, 25).unwrap())
                    .strike(24000.into())
                    .option_type("CE")
                    .underlying("NIFTY")
                    .wire_extra("frzqty", "1801"),
            )
            .unwrap();
        Self { broker, runtime }
    }

    /// A blocking client of the broker (no read retries, a short read timeout for the timeout drill), untapped.
    fn bare_client(&self) -> TradeSmart {
        let mut config = self.broker.config();
        config.max_retries = 0;
        config.read_timeout = Duration::from_millis(400);
        TradeSmart::new(
            self.broker.client_id(),
            self.broker.client_options().config(config),
        )
        .unwrap()
    }

    /// A blocking client with the driver's tap.
    fn client(&self) -> TradeSmart {
        let client = self.bare_client();
        tap_responses(&client, tap(&client)).unwrap();
        client
    }

    fn requests(&self) -> usize {
        self.broker.requests().len()
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        self.runtime.block_on(self.broker.close());
    }
}

fn hello(client: &TradeSmart) -> Hello {
    Hello::new("uat", client.client_id(), NONCE)
}

/// Runs `input` through `serve`: the exit status and the stdout lines, each checked to be exactly one JSON object
/// with `hello`, or `id` and exactly one of `result` / `error` (an independent parser).
fn run(client: &TradeSmart, input: &str) -> (i32, Vec<Json>) {
    run_with_secrets(client, input, &[])
}

/// [`run`] with the secret values the program read from its environment.
fn run_with_secrets(client: &TradeSmart, input: &str, secrets: &[String]) -> (i32, Vec<Json>) {
    let mut out = Vec::new();
    let code = serve(input.as_bytes(), &mut out, client, hello(client), secrets);
    let text = String::from_utf8(out).expect("stdout is UTF-8");
    assert!(text.is_empty() || text.ends_with('\n'), "{text}");
    let lines: Vec<Json> = text
        .lines()
        .map(|line| {
            let checked: serde_json::Value = serde_json::from_str(line).expect(line);
            let object = checked.as_object().expect("a JSON object");
            let shape_ok = if object.contains_key("hello") {
                object.len() == 1
            } else {
                object.contains_key("id")
                    && (object.contains_key("result") != object.contains_key("error"))
            };
            assert!(shape_ok, "not a protocol line: {line}");
            assert!(line.is_ascii(), "{line}");
            parse_json(line.as_bytes()).unwrap()
        })
        .collect();
    (code, lines)
}

/// One request line.
fn req(id: i64, method: &str, args: &str) -> String {
    format!("{{\"id\":{id},\"method\":\"{method}\",\"args\":{args}}}\n")
}

/// Runs one request in a fresh session; its reply and the broker requests it made.
fn one(setup: &Setup, client: &TradeSmart, method: &str, args: &str) -> (Json, usize) {
    let before = setup.requests();
    let (code, lines) = run(client, &req(1, method, args));
    assert_eq!(code, EXIT_OK);
    assert_eq!(lines.len(), 2, "{lines:?}");
    (lines[1].clone(), setup.requests() - before)
}

fn s<'a>(value: &'a Json, key: &str) -> &'a str {
    value
        .get(key)
        .and_then(Json::as_str)
        .unwrap_or_else(|| panic!("{key} in {value:?}"))
}

fn result_id(reply: &Json) -> String {
    assert!(reply.get("error").is_none(), "{reply:?}");
    s(reply, "result").to_owned()
}

fn error_type(reply: &Json) -> String {
    s(
        reply
            .get("error")
            .unwrap_or_else(|| panic!("no error: {reply:?}")),
        "type",
    )
    .to_owned()
}

/// No account-id key anywhere in `value`.
fn assert_no_account_keys(value: &Json) {
    match value {
        Json::Object(fields) => {
            for (key, item) in fields {
                let lower = key.to_ascii_lowercase();
                assert!(
                    !["client_id", "user_id", "account_id", "uid", "actid"]
                        .contains(&lower.as_str()),
                    "{key} in {value:?}"
                );
                assert_no_account_keys(item);
            }
        }
        Json::Array(items) => items.iter().for_each(assert_no_account_keys),
        _ => {}
    }
}

/// A write reply: the id, `raw` without account ids holding `id_key` = the id, an integer `http_status`.
fn assert_write_reply(reply: &Json, id_key: &str) -> String {
    let id = result_id(reply);
    let raw = reply.get("raw").expect("raw is mandatory");
    assert_no_account_keys(raw);
    assert_eq!(s(raw, id_key), id);
    assert_eq!(reply.get("http_status").and_then(Json::as_i64), Some(200));
    id
}

const ORDER: &str = r#"{"exchange":"NSE","tradingsymbol":"ITC-EQ","quantity":1,"transaction_type":"BUY","product":"CNC","order_type":"LIMIT","price":"360.05","tag":"synth-1"}"#;
const MODIFY: &str = r#"{"exchange":"NSE","tradingsymbol":"ITC-EQ","quantity":1,"order_type":"LIMIT","product":"CNC","price":"361.00"}"#;
const GTT: &str = r#"{"exchange":"NSE","tradingsymbol":"ITC-EQ","alert_type":"LTP_B_O","trigger_value":"300","quantity":1,"transaction_type":"BUY","product":"CNC","order_type":"LIMIT","price":"300","validity":"DAY","alert_validity":"GTT","tag":"synth-gtt"}"#;
const OCO: &str = r#"{"exchange":"NSE","tradingsymbol":"ITC-EQ","transaction_type":"SELL","quantity":1,"product":"CNC","stop_loss":{"trigger_value":"95","price":"94.5","order_type":"LMT"},"target":{"trigger_value":"105","price":"105","order_type":"LMT"},"validity":"DAY","alert_validity":"GTT","tag":"synth-oco"}"#;
const SLICED: &str = r#"{"exchange":"NFO","tradingsymbol":"NIFTY27NOV27C24000","quantity":3600,"transaction_type":"BUY","product":"NRML","order_type":"LIMIT","price":"100.00","tag":"synth-sl","max_slices":5,"max_slice_quantity":1800}"#;

fn with_alert(args: &str, alert: &str) -> String {
    format!("{{\"alert_id\":\"{alert}\",{}", &args[1..])
}

fn with_order(args: &str, order: &str) -> String {
    format!("{{\"order_id\":\"{order}\",{}", &args[1..])
}

// ---- the handshake and the end of the input ----

#[test]
fn the_hello_comes_first_and_end_of_input_exits_0() {
    let setup = Setup::new();
    let client = setup.client();
    let (code, lines) = run(&client, "");
    assert_eq!(code, EXIT_OK);
    assert_eq!(lines.len(), 1);
    let hello = lines[0].get("hello").unwrap();
    assert_eq!(s(hello, "sdk"), "rust");
    assert_eq!(s(hello, "version"), tradesmart::VERSION);
    assert_eq!(s(hello, "version"), "2.3.0");
    assert_eq!(s(hello, "environment"), "uat");
    assert_eq!(s(hello, "client_id"), ACCOUNT);
    assert_eq!(s(hello, "run"), NONCE);
    assert_eq!(hello.get("protocol").and_then(Json::as_i64), Some(2));
    assert_eq!(setup.requests(), 0);
}

#[test]
fn an_untapped_client_is_refused_with_no_output() {
    let setup = Setup::new();
    let client = setup.bare_client();
    let mut out = Vec::new();
    let code = serve(
        req(1, "orders", "{}").as_bytes(),
        &mut out,
        &client,
        hello(&client),
        &[],
    );
    assert_eq!(code, EXIT_VIOLATION);
    assert!(out.is_empty());
    assert_eq!(setup.requests(), 0);
}

// ---- the writes ----

#[test]
fn every_write_carries_its_wire_body_and_status_and_makes_one_request() {
    let setup = Setup::new();
    let client = setup.client();

    let (reply, sent) = one(&setup, &client, "place_order", ORDER);
    let order = assert_write_reply(&reply, "norenordno");
    assert_eq!(sent, 1);
    let (reply, sent) = one(&setup, &client, "modify_order", &with_order(MODIFY, &order));
    assert_eq!(assert_write_reply(&reply, "result"), order);
    assert_eq!(sent, 1);
    let (reply, sent) = one(
        &setup,
        &client,
        "cancel_order",
        &format!(r#"{{"order_id":"{order}"}}"#),
    );
    assert_eq!(assert_write_reply(&reply, "result"), order);
    assert_eq!(sent, 1);

    let cover = ORDER
        .replace("\"CNC\"", "\"CO\"")
        .replace("synth-1", "synth-co");
    let cover = cover.replace("}", r#","book_loss_price":"350.00"}"#);
    let (reply, _) = one(&setup, &client, "place_order", &cover);
    let co = assert_write_reply(&reply, "norenordno");
    let (reply, sent) = one(
        &setup,
        &client,
        "exit_order",
        &format!(r#"{{"order_id":"{co}","product":"CO"}}"#),
    );
    assert_eq!(sent, 1);
    assert!(reply.get("raw").is_some(), "{reply:?}");

    let (reply, sent) = one(&setup, &client, "place_gtt", GTT);
    let alert = assert_write_reply(&reply, "al_id");
    assert_eq!(sent, 1);
    let changed = GTT.replace("\"300\"", "\"290\"");
    let (reply, sent) = one(&setup, &client, "modify_gtt", &with_alert(&changed, &alert));
    assert_eq!(assert_write_reply(&reply, "al_id"), alert);
    assert_eq!(sent, 1);
    let (reply, sent) = one(
        &setup,
        &client,
        "cancel_gtt",
        &format!(r#"{{"alert_id":"{alert}"}}"#),
    );
    assert_eq!(assert_write_reply(&reply, "al_id"), alert);
    assert_eq!(sent, 1);

    let (reply, sent) = one(&setup, &client, "place_oco", OCO);
    let oco = assert_write_reply(&reply, "al_id");
    assert_eq!(sent, 1);
    let moved = OCO
        .replace("\"95\"", "\"96\"")
        .replace(r#","tag":"synth-oco""#, "");
    let (reply, sent) = one(&setup, &client, "modify_oco", &with_alert(&moved, &oco));
    assert_eq!(assert_write_reply(&reply, "al_id"), oco);
    assert_eq!(sent, 1);
    let (reply, sent) = one(
        &setup,
        &client,
        "cancel_oco",
        &format!(r#"{{"alert_id":"{oco}"}}"#),
    );
    assert_eq!(assert_write_reply(&reply, "al_id"), oco);
    assert_eq!(sent, 1);
}

#[test]
fn an_invalid_oi_is_an_order_rejected_error_with_its_raw_body() {
    let setup = Setup::new();
    let client = setup.client();
    let (reply, _) = one(&setup, &client, "place_oco", OCO);
    let oco = result_id(&reply);
    let cancel = format!(r#"{{"alert_id":"{oco}"}}"#);
    let input = format!(
        "{}{}",
        req(1, "cancel_oco", &cancel),
        req(2, "cancel_oco", &cancel)
    );
    let (code, lines) = run(&client, &input);
    assert_eq!(code, EXIT_OK);
    assert_eq!(lines.len(), 3);
    result_id(&lines[1]);
    let error = lines[2].get("error").unwrap();
    assert_eq!(s(error, "type"), "OrderRejectedError");
    assert_eq!(s(error, "stat"), "Invalid Oi");
    assert_eq!(s(error.get("raw").unwrap(), "stat"), "Invalid Oi");
    assert!(error.get("http_status").and_then(Json::as_i64).is_some());
    assert_eq!(error.get("sliced_result"), Some(&Json::Null));
    assert_eq!(error.get("fields"), Some(&Json::Array(Vec::new())));
}

#[test]
fn a_rejection_is_definite_and_the_driver_goes_on() {
    let setup = Setup::new();
    let client = setup.client();
    setup
        .broker
        .fail_next("PlaceOrder", Drill::Reject("RMS:Margin Exceeds".to_owned()))
        .unwrap();
    let input = format!(
        "{}{}",
        req(1, "place_order", ORDER),
        req(2, "place_order", ORDER)
    );
    let before = setup.requests();
    let (code, lines) = run(&client, &input);
    assert_eq!(code, EXIT_OK);
    let error = lines[1].get("error").unwrap();
    assert_eq!(s(error, "type"), "OrderRejectedError");
    assert_eq!(s(error, "stat"), "Not_Ok");
    assert_eq!(s(error, "emsg"), "RMS:Margin Exceeds");
    assert_eq!(s(error.get("raw").unwrap(), "stat"), "Not_Ok");
    assert_no_account_keys(error.get("raw").unwrap());
    assert_eq!(error.get("http_status").and_then(Json::as_i64), Some(200));
    assert_write_reply(&lines[2], "norenordno");
    // One request each: the rejected place is never resent.
    assert_eq!(setup.requests() - before, 2);
}

#[test]
fn an_ambiguous_write_is_order_status_unknown_and_the_driver_goes_on() {
    let setup = Setup::new();
    let client = setup.client();
    setup
        .broker
        .fail_next("PlaceOrder", Drill::TimeoutAfterSend)
        .unwrap();
    let input = format!("{}{}", req(1, "place_order", ORDER), req(2, "orders", "{}"));
    let before = setup.requests();
    let (code, lines) = run(&client, &input);
    assert_eq!(code, EXIT_OK);
    assert_eq!(error_type(&lines[1]), "OrderStatusUnknownError");
    assert!(lines[2].get("result").is_some(), "{:?}", lines[2]);
    // One place (it took effect: the drill answers late) and one read: never a resend.
    assert_eq!(setup.requests() - before, 2);
}

#[test]
fn a_rate_limited_write_says_it_was_sent() {
    let setup = Setup::new();
    let client = setup.client();
    setup
        .broker
        .fail_next("PlaceOrder", Drill::RateLimit(None))
        .unwrap();
    let (reply, _) = one(&setup, &client, "place_order", ORDER);
    let error = reply.get("error").unwrap();
    assert_eq!(s(error, "type"), "RateLimitError");
    assert_eq!(error.get("sent"), Some(&Json::Bool(true)));
    assert_eq!(error.get("http_status").and_then(Json::as_i64), Some(429));
}

#[test]
fn a_bad_body_on_a_write_is_unknown_with_the_body_as_raw_text() {
    let setup = Setup::new();
    let client = setup.client();
    setup
        .broker
        .fail_next("CancelOrder", Drill::BadBody)
        .unwrap();
    let (reply, sent) = one(
        &setup,
        &client,
        "cancel_order",
        r#"{"order_id":"240101000000001"}"#,
    );
    let error = reply.get("error").unwrap();
    assert_eq!(s(error, "type"), "OrderStatusUnknownError");
    assert!(
        matches!(error.get("raw"), Some(Json::String(_))),
        "{error:?}"
    );
    assert_eq!(error.get("http_status").and_then(Json::as_i64), Some(200));
    assert_eq!(sent, 1, "never resent");
}

// ---- sliced orders ----

#[test]
fn a_sliced_order_carries_one_wire_body_per_placed_slice() {
    let setup = Setup::new();
    let client = setup.client();
    let (reply, _) = one(&setup, &client, "place_sliced_order", SLICED);
    let result = reply.get("result").unwrap_or_else(|| panic!("{reply:?}"));
    assert_eq!(result.get("complete"), Some(&Json::Bool(true)));
    assert_eq!(result.get("error"), Some(&Json::Null));
    assert_eq!(
        result.get("requested_quantity").and_then(Json::as_i64),
        Some(3600)
    );
    assert_eq!(
        result.get("placed_quantity").and_then(Json::as_i64),
        Some(3600)
    );
    assert_eq!(
        result.get("unsent_quantity").and_then(Json::as_i64),
        Some(0)
    );
    let Some(Json::Array(ids)) = result.get("order_ids") else {
        panic!("{result:?}")
    };
    let Some(Json::Array(slices)) = result.get("slices") else {
        panic!("{result:?}")
    };
    let Some(Json::Array(quantities)) = result.get("slice_quantities") else {
        panic!("{result:?}")
    };
    assert_eq!(quantities.len(), 2);
    assert_eq!(ids.len(), 2);
    assert_eq!(slices.len(), ids.len());
    for (slice, id) in slices.iter().zip(ids) {
        assert_eq!(slice.get("order_id"), Some(id));
        let raw = slice.get("raw").unwrap();
        assert_no_account_keys(raw);
        assert_eq!(raw.get("norenordno"), Some(id));
        assert_eq!(slice.get("http_status").and_then(Json::as_i64), Some(200));
    }
}

#[test]
fn a_sliced_order_whose_first_slice_is_rejected_returns_incomplete_with_its_error() {
    let setup = Setup::new();
    let client = setup.client();
    setup
        .broker
        .fail_next("PlaceOrder", Drill::Reject(String::new()))
        .unwrap();
    let (reply, _) = one(&setup, &client, "place_sliced_order", SLICED);
    let result = reply.get("result").unwrap_or_else(|| panic!("{reply:?}"));
    assert_eq!(result.get("complete"), Some(&Json::Bool(false)));
    assert_eq!(result.get("order_ids"), Some(&Json::Array(Vec::new())));
    assert_eq!(result.get("slices"), Some(&Json::Array(Vec::new())));
    assert_eq!(
        s(result.get("error").unwrap(), "type"),
        "OrderRejectedError"
    );
}

#[test]
fn a_sliced_order_with_an_ambiguous_slice_is_unknown_with_its_partial_result() {
    let setup = Setup::new();
    let client = setup.client();
    // The first slice is sent and its answer never comes: the run stops there, raised with the partial result.
    setup
        .broker
        .fail_next("PlaceOrder", Drill::TimeoutAfterSend)
        .unwrap();
    let (reply, _) = one(&setup, &client, "place_sliced_order", SLICED);
    let error = reply.get("error").unwrap_or_else(|| panic!("{reply:?}"));
    assert_eq!(s(error, "type"), "OrderStatusUnknownError");
    let partial = error.get("sliced_result").unwrap();
    assert_eq!(partial.get("complete"), Some(&Json::Bool(false)));
    assert_eq!(partial.get("error"), Some(&Json::Null));
    let Some(Json::Array(ids)) = partial.get("order_ids") else {
        panic!("{partial:?}")
    };
    let Some(Json::Array(slices)) = partial.get("slices") else {
        panic!("{partial:?}")
    };
    assert!(ids.is_empty());
    assert_eq!(ids.len(), slices.len());
}

// ---- reads ----

#[test]
fn every_read_answers_with_a_contract_shaped_result() {
    let setup = Setup::new();
    let client = setup.client();
    setup
        .broker
        .set_quote("NSE", "3045", &[("lp", "360.05"), ("v", "1000")])
        .unwrap();
    let (reply, _) = one(&setup, &client, "place_order", ORDER);
    let order = result_id(&reply);
    let order_arg = format!(r#"{{"order_id":"{order}"}}"#);
    let reads: Vec<(&str, String)> = vec![
        ("profile", "{}".to_owned()),
        ("margins", "{}".to_owned()),
        ("positions", "{}".to_owned()),
        ("holdings", "{}".to_owned()),
        ("orders", "{}".to_owned()),
        ("order_history", order_arg),
        ("trades", "{}".to_owned()),
        ("pending_gtts", "{}".to_owned()),
        ("triggered_gtts", "{}".to_owned()),
        ("gtt_alert_types", "{}".to_owned()),
        ("search_instruments", r#"{"text":"ITC"}"#.to_owned()),
        ("quote", r#"{"exchange":"NSE","token":"3045"}"#.to_owned()),
        ("security_info", r#"{"exchange":"NSE","token":"3045"}"#.to_owned()),
        (
            "historical_data",
            r#"{"exchange":"NSE","token":"3045","from_date":"2026-12-01T09:15:00+05:30","to_date":"2026-12-01T15:30:00+05:30","interval":"5"}"#.to_owned(),
        ),
        (
            "daily_history",
            r#"{"exchange":"NSE","tradingsymbol":"ITC-EQ","from_date":"2026-11-01","to_date":"2026-12-01"}"#.to_owned(),
        ),
        ("instruments", r#"{"exchange":"NSE"}"#.to_owned()),
        (
            "request",
            r#"{"endpoint":"OrderBook","payload":{"uid":"SYNTH01"},"state_changing":false,"expect":"list"}"#.to_owned(),
        ),
    ];
    for (method, args) in reads {
        let (reply, sent) = one(&setup, &client, method, &args);
        assert!(reply.get("error").is_none(), "{method}: {reply:?}");
        let result = reply.get("result").unwrap();
        assert_no_account_keys(result);
        if method != "instruments" {
            assert_eq!(sent, 1, "{method}");
        }
        if method == "orders" {
            let Json::Array(rows) = result else {
                panic!("{result:?}")
            };
            let row = &rows[0];
            assert_eq!(
                row.get("order_id").and_then(Json::as_str),
                Some(order.as_str())
            );
            assert_eq!(row.get("price").and_then(Json::as_str), Some("360.05"));
            assert!(row.get("raw").is_some(), "{row:?}");
        }
        if method == "profile" {
            assert!(result.get("uname").is_some(), "{result:?}");
            assert!(result.get("raw").is_some(), "{result:?}");
        }
    }
}

// ---- refused arguments and validation ----

#[test]
fn a_refused_argument_is_a_value_error_and_sends_nothing() {
    let setup = Setup::new();
    let client = setup.client();
    for args in [
        ORDER.replace("\"360.05\"", "360.05"), // a price as a binary float
        ORDER.replace("}", r#","colour":"blue"}"#), // an argument the method does not take
        ORDER.replace("\"quantity\":1", "\"quantity\":\"1\""), // a quantity as text
    ] {
        let (reply, sent) = one(&setup, &client, "place_order", &args);
        let error = reply.get("error").unwrap();
        assert_eq!(s(error, "type"), "ValueError", "{args}");
        assert_eq!(error.get("raw"), Some(&Json::Null));
        assert_eq!(sent, 0);
    }
}

#[test]
fn a_request_validation_error_names_its_fields_sorted() {
    let setup = Setup::new();
    let client = setup.client();
    let args = ORDER.replace("\"quantity\":1", "\"quantity\":0");
    let (reply, sent) = one(&setup, &client, "place_order", &args);
    let error = reply.get("error").unwrap();
    assert_eq!(s(error, "type"), "RequestValidationError");
    let Some(Json::Array(fields)) = error.get("fields") else {
        panic!("{error:?}")
    };
    assert!(!fields.is_empty());
    let names: Vec<&str> = fields.iter().filter_map(Json::as_str).collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted);
    assert_eq!(sent, 0);
}

// ---- protocol violations ----

#[test]
fn a_protocol_violation_exits_1_with_no_reply_and_no_call() {
    let setup = Setup::new();
    let client = setup.client();
    for input in [
        "not json\n".to_owned(),
        "[1,2]\n".to_owned(),
        "{\"method\":\"orders\"}\n".to_owned(),
        "{\"id\":1.5,\"method\":\"orders\"}\n".to_owned(),
        "{\"id\":1}\n".to_owned(),
        "{\"id\":1,\"method\":\"orders\",\"args\":[]}\n".to_owned(),
        req(1, "no_such_method", "{}"),
        req(1, "orders", "{}").trim_end().to_owned(),
        "{\"id\":1,\"method\":\"orders\"} {}\n".to_owned(),
    ] {
        let before = setup.requests();
        let (code, lines) = run(&client, &input);
        assert_eq!(code, EXIT_VIOLATION, "{input}");
        assert_eq!(lines.len(), 1, "only the hello: {input}");
        assert_eq!(setup.requests(), before, "{input}");
    }
}

#[test]
fn a_violation_after_good_requests_still_exits_1() {
    let setup = Setup::new();
    let client = setup.client();
    let input = format!("{}{}", req(1, "orders", "{}"), req(2, "place_ordr", ORDER));
    let (code, lines) = run(&client, &input);
    assert_eq!(code, EXIT_VIOLATION);
    assert_eq!(lines.len(), 2);
}

// ---- stdout is the protocol: a failing tap, an unclear write, log lines ----

/// A tap that panics in `on_response` while `armed` is set (once), and otherwise is the driver's own.
fn panicking_client(setup: &Setup, armed: Arc<AtomicBool>) -> TradeSmart {
    let client = setup.bare_client();
    let inner = tap(&client);
    let on_response = inner.on_response;
    let wrapped = WireTap {
        on_send: inner.on_send,
        on_response: Box::new(move |entry| {
            if armed.swap(false, Ordering::SeqCst) {
                panic!("synthetic tap failure");
            }
            on_response(entry);
        }),
    };
    tap_responses(&client, wrapped).unwrap();
    client
}

/// How a faulty tap misreports the first request (the driver's own tap from then on).
#[derive(Clone, Copy)]
enum Misreport {
    /// The response is never passed on.
    DropResponse,
    /// The response is passed on twice.
    DoubleResponse,
    /// The hand-off is never passed on (the response is).
    DropSend,
    /// The hand-off is passed on twice (the response once).
    DoubleSend,
    /// The response is passed on as another endpoint's.
    WrongEndpoint,
}

/// A client whose tap wraps the driver's own and misreports the first request as `how` says.
fn misreporting_client(setup: &Setup, how: Misreport) -> TradeSmart {
    let client = setup.bare_client();
    let inner = tap(&client);
    let on_send = inner.on_send;
    let on_response = inner.on_response;
    let send_armed = Arc::new(AtomicBool::new(true));
    let response_armed = Arc::new(AtomicBool::new(true));
    let wrapped = WireTap {
        on_send: Box::new(move |endpoint, state_changing| {
            let first = send_armed.swap(false, Ordering::SeqCst);
            match how {
                Misreport::DropSend if first => {}
                Misreport::DoubleSend if first => {
                    on_send(endpoint, state_changing);
                    on_send(endpoint, state_changing);
                }
                _ => on_send(endpoint, state_changing),
            }
        }),
        on_response: Box::new(move |mut entry| {
            let first = response_armed.swap(false, Ordering::SeqCst);
            match how {
                Misreport::DropResponse if first => {}
                Misreport::DoubleResponse if first => {
                    on_response(entry.clone());
                    on_response(entry);
                }
                Misreport::WrongEndpoint if first => {
                    entry.endpoint = "OrderBook".to_owned();
                    on_response(entry);
                }
                _ => on_response(entry),
            }
        }),
    };
    tap_responses(&client, wrapped).unwrap();
    client
}

/// A write whose wire body the tap misreports is an unknown outcome, never a success built from the id alone; the
/// request reached the server once, and the next request is served normally.
fn assert_misreported_write_is_unknown(how: Misreport) {
    let setup = Setup::new();
    let client = misreporting_client(&setup, how);
    let input = format!(
        "{}{}",
        req(1, "place_order", ORDER),
        req(2, "place_order", ORDER)
    );
    let before = setup.requests();
    let (code, lines) = run(&client, &input);
    assert_eq!(code, EXIT_OK);
    assert_eq!(lines.len(), 3);
    let error = lines[1]
        .get("error")
        .unwrap_or_else(|| panic!("{:?}", lines[1]));
    assert_eq!(s(error, "type"), "OrderStatusUnknownError");
    assert!(
        s(error, "message").contains("wire body was not seen exactly once"),
        "{error:?}"
    );
    assert!(lines[1].get("result").is_none());
    assert_write_reply(&lines[2], "norenordno");
    assert_eq!(
        setup.requests() - before,
        2,
        "one request each, never a resend"
    );
}

#[test]
fn a_write_whose_wire_body_was_not_seen_is_unknown() {
    assert_misreported_write_is_unknown(Misreport::DropResponse);
}

#[test]
fn a_write_whose_wire_body_was_seen_twice_is_unknown() {
    assert_misreported_write_is_unknown(Misreport::DoubleResponse);
}

#[test]
fn a_write_whose_hand_off_was_not_seen_is_unknown() {
    assert_misreported_write_is_unknown(Misreport::DropSend);
}

#[test]
fn a_write_whose_hand_off_was_seen_twice_is_unknown() {
    assert_misreported_write_is_unknown(Misreport::DoubleSend);
}

#[test]
fn a_write_whose_wire_body_came_from_another_endpoint_is_unknown() {
    assert_misreported_write_is_unknown(Misreport::WrongEndpoint);
}

#[test]
fn a_tap_that_panics_after_a_write_was_sent_is_unknown_and_the_next_request_is_served() {
    let setup = Setup::new();
    let armed = Arc::new(AtomicBool::new(true));
    let client = panicking_client(&setup, Arc::clone(&armed));
    let input = format!(
        "{}{}",
        req(1, "place_order", ORDER),
        req(2, "place_order", ORDER)
    );
    let before = setup.requests();
    let (code, lines) = run(&client, &input);
    assert_eq!(code, EXIT_OK);
    assert_eq!(lines.len(), 3);
    assert_eq!(error_type(&lines[1]), "OrderStatusUnknownError");
    assert_write_reply(&lines[2], "norenordno");
    assert_eq!(setup.requests() - before, 2, "never a resend");
}

#[test]
fn a_tap_that_panics_on_a_read_is_a_network_error() {
    let setup = Setup::new();
    let armed = Arc::new(AtomicBool::new(true));
    let client = panicking_client(&setup, armed);
    let input = format!("{}{}", req(1, "orders", "{}"), req(2, "orders", "{}"));
    let (code, lines) = run(&client, &input);
    assert_eq!(code, EXIT_OK);
    assert_eq!(error_type(&lines[1]), "NetworkError");
    assert!(lines[2].get("result").is_some());
}

/// A `MakeWriter` into a shared buffer, through the driver's masking writer.
#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Write for Buffer {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn log_lines_go_to_the_log_writer_masked_never_to_stdout() {
    let setup = Setup::new();
    let client = setup.client();
    let token = client.access_token().unwrap().value().expose().to_owned();
    assert!(token.len() >= 8);
    let buffer = Buffer::default();
    let writer = MaskingWriter::new(buffer.clone(), [token.clone(), NONCE.to_owned()]);
    let subscriber = tracing_subscriber::fmt()
        .with_writer(writer)
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .finish();
    // An unknown method named after the token: the violation is logged (masked before the long name is cut, so no
    // part of the token is left), nothing reaches stdout but the hello and the one reply.
    let input = format!("{}{}", req(1, "orders", "{}"), req(2, &token, "{}"));
    let (code, lines) = tracing::subscriber::with_default(subscriber, || run(&client, &input));
    assert_eq!(code, EXIT_VIOLATION);
    assert_eq!(lines.len(), 2);
    let logged = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    assert!(logged.contains("protocol violation"), "{logged}");
    assert!(!logged.contains(&token[..12]), "{logged}");
    assert!(logged.contains("***"), "{logged}");
}

/// A token given as text in the environment (`TRADESMART_ACCESS_TOKEN`) is not an `AccessToken` the client holds, and
/// the app and secret keys never are: the values the program read from its environment are masked on stdout too,
/// in an error's `message` and `emsg`, whatever form the text echoes them in.
#[test]
fn the_environment_secrets_are_masked_on_stdout_too() {
    const ENV_TOKEN: &str = "synthetic-env-text-token-0001";
    const APP_KEY: &str = "SYNTH-APP-KEY-0001";
    const SECRET_KEY: &str = "synthetic-secret-key-0001";
    let setup = Setup::new();
    let client = setup.client();
    let echo = format!("session {ENV_TOKEN} for {APP_KEY} with {SECRET_KEY} refused");
    setup
        .broker
        .fail_next("PlaceOrder", Drill::Reject(echo.clone()))
        .unwrap();
    let secrets = [ENV_TOKEN, APP_KEY, SECRET_KEY].map(str::to_owned);
    let (code, lines) = run_with_secrets(&client, &req(1, "place_order", ORDER), &secrets);
    assert_eq!(code, EXIT_OK);
    let error = lines[1].get("error").unwrap();
    assert_eq!(s(error, "type"), "OrderRejectedError");
    assert_eq!(s(error, "emsg"), "session *** for *** with *** refused");
    let message = s(error, "message");
    for secret in &secrets {
        assert!(
            !message
                .to_ascii_lowercase()
                .contains(&secret.to_ascii_lowercase()),
            "{message}"
        );
    }
    // Without them (the masker of the client's own values only) the echo would reach stdout as it is.
    setup
        .broker
        .fail_next("PlaceOrder", Drill::Reject(echo.clone()))
        .unwrap();
    let (_, lines) = run(&client, &req(1, "place_order", ORDER));
    assert_eq!(s(lines[1].get("error").unwrap(), "emsg"), echo);
}

#[test]
fn the_masking_writer_masks_a_synthetic_token_in_any_case() {
    let buffer = Buffer::default();
    let mut writer = MaskingWriter::new(buffer.clone(), ["Synthetic-Token-123".to_owned()]);
    writer
        .write_all(b"token synthetic-token-123 and Authorization: Bearer abc.def and \"susertoken\":\"xyz\" and app_key=k1\n")
        .unwrap();
    let logged = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    assert!(
        !logged.to_ascii_lowercase().contains("synthetic-token-123"),
        "{logged}"
    );
    assert!(!logged.contains("abc.def"), "{logged}");
    assert!(!logged.contains("xyz"), "{logged}");
    assert!(!logged.contains("k1"), "{logged}");
    assert!(logged.contains("***"), "{logged}");
}

// ---- the protocol request and the harness's raw request ----

#[test]
fn a_raw_state_changing_request_is_a_write() {
    let setup = Setup::new();
    let client = setup.client();
    setup
        .broker
        .fail_next("CancelOrder", Drill::TimeoutAfterSend)
        .unwrap();
    let args = r#"{"endpoint":"CancelOrder","payload":{"norenordno":"240101000000001"},"state_changing":true}"#;
    let (reply, _) = one(&setup, &client, "request", args);
    assert_eq!(error_type(&reply), "OrderStatusUnknownError");
}

#[test]
fn exactly_one_sdk_request_per_protocol_request_over_a_session() {
    let setup = Setup::new();
    let client = setup.client();
    let input = [
        req(1, "place_order", ORDER),
        req(2, "orders", "{}"),
        req(3, "place_gtt", GTT),
        req(4, "pending_gtts", "{}"),
        req(5, "trades", "{}"),
    ]
    .concat();
    let before = setup.requests();
    let (code, lines) = run(&client, &input);
    assert_eq!(code, EXIT_OK);
    assert_eq!(lines.len(), 6);
    for (n, line) in lines.iter().skip(1).enumerate() {
        assert_eq!(line.get("id").and_then(Json::as_i64), Some(n as i64 + 1));
    }
    assert_eq!(setup.requests() - before, 5);
}
