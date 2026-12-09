//! `outcome_words.json`: the order outcome log (contract §5.6) through the client engine, every case: the INFO line
//! without its time, the WARNING, the error class and the number of requests that reached the transport.
//!
//! The vector calls (shared with `transport_failures.rs`): the typed order, GTT and OCO calls (`place_order`,
//! `modify_gtt`, ...) with valid parameters, `limits` through `margins()`, and the `request_*` calls through
//! `request()`. The `invalid_parameters` cases call `place_order` with a quantity of 0, which the call refuses
//! before the engine.
//!
//! A caller's interruption is a dropped future: `keyboard_interrupt` hands the request off and then
//! never answers, and the test drops the call; the error class `KeyboardInterrupt` means "the call was dropped".

use super::skips;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::TimeDelta;

use crate::auth::AccessToken;
use crate::client::params::{
    ModifyGttParams, ModifyOcoParams, ModifyOrderParams, OcoLeg, PlaceGttParams, PlaceOcoParams,
    PlaceOrderParams,
};
use crate::client::{AsyncTradeSmart, ClientOptions, RequestOptions};
use crate::config::{ClientConfig, RateLimitMode};
use crate::core::decimal::parse_decimal_text;
use crate::core::retry::duration_from_seconds;
use crate::error::Error;
use crate::models::{
    Exchange, GttAlertType, GttValidity, OrderType, Product, TransactionType, Validity,
};
use crate::payload::Payload;
use crate::price::Price;
use crate::raw::RawValue;
use crate::testsupport::memory_transport::{MemReply, MemoryTransport};
use crate::testsupport::{capture_logs, load_vectors, logged, object, string, test_env};

/// The synthetic client id and token of the vector clients.
pub(super) const CLIENT_ID: &str = "SYNTH01";
pub(super) const TOKEN: &str = "synthetic-token-0001";

/// The ids the vector calls carry.
pub(super) const ORDER_ID: &str = "26111000000001";
pub(super) const GTT_ALERT_ID: &str = "26111200000010";
pub(super) const OCO_ALERT_ID: &str = "26111800000001";
pub(super) const REQ_GTT_ALERT_ID: &str = "26111200000099";
pub(super) const REQ_OCO_ALERT_ID: &str = "26111800000099";

/// A configuration for the memory transport (the URL is never dialled).
pub(super) fn mem_config() -> ClientConfig {
    ClientConfig {
        base_url: "http://127.0.0.1:1/api".to_owned(),
        ..ClientConfig::default()
    }
}

/// A client over `transport` with `options`.
pub(super) fn mem_client(
    options: ClientOptions,
    transport: &Arc<MemoryTransport>,
) -> AsyncTradeSmart {
    let env = Arc::new(test_env());
    AsyncTradeSmart::with_deps(CLIENT_ID, options, transport.clone(), env).unwrap()
}

/// A limit order of quantity `qty` (the call refuses a quantity below 1 before the engine: no outcome line, nothing
/// sent).
fn order(qty: i64) -> PlaceOrderParams {
    PlaceOrderParams::new(
        Exchange::Nse,
        "RELIANCE-EQ",
        qty,
        TransactionType::Buy,
        Product::Cnc,
        OrderType::Limit,
    )
    .price(Price::text("1440"))
}

fn modify_order() -> ModifyOrderParams {
    ModifyOrderParams::new(
        Exchange::Nse,
        "RELIANCE-EQ",
        1,
        OrderType::Limit,
        Product::Cnc,
    )
    .price(Price::text("1440"))
}

fn gtt() -> PlaceGttParams {
    PlaceGttParams::new(
        Exchange::Nse,
        "RELIANCE-EQ",
        GttAlertType::LtpBelow,
        1,
        TransactionType::Buy,
        Product::Cnc,
        OrderType::Limit,
    )
    .trigger_value(Price::text("1400"))
    .tag("gtt-1")
    .price(Price::text("1400"))
}

fn modify_gtt() -> ModifyGttParams {
    ModifyGttParams::new(
        Exchange::Nse,
        "RELIANCE-EQ",
        GttAlertType::LtpBelow,
        1,
        TransactionType::Buy,
        Product::Cnc,
        OrderType::Limit,
    )
    .trigger_value(Price::text("1400"))
    .tag("gtt-1")
    .validity(Validity::Day)
    .alert_validity(GttValidity::Gtt)
    .price(Price::text("1400"))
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
        "RELIANCE-EQ",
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
        "RELIANCE-EQ",
        TransactionType::Buy,
        1,
        Product::Cnc,
        stop_loss,
        target,
    )
    .validity(Validity::Day)
    .alert_validity(GttValidity::Gtt)
}

async fn request(
    c: &AsyncTradeSmart,
    endpoint: &str,
    payload: Payload,
    options: RequestOptions,
) -> Result<(), Error> {
    c.request(endpoint, payload, options).await.map(drop)
}

/// A boxed vector call.
pub(super) type CallFuture<'a> = Pin<Box<dyn Future<Output = Result<(), Error>> + 'a>>;

/// The vector call `name` on `c`.
pub(super) fn vector_call<'a>(c: &'a AsyncTradeSmart, name: &str) -> CallFuture<'a> {
    match name {
        "place_order" => Box::pin(async move { c.place_order(order(1)).await.map(drop) }),
        "invalid_place_order" => Box::pin(async move { c.place_order(order(0)).await.map(drop) }),
        "modify_order" => {
            Box::pin(async move { c.modify_order(ORDER_ID, modify_order()).await.map(drop) })
        }
        "cancel_order" => Box::pin(async move { c.cancel_order(ORDER_ID).await.map(drop) }),
        "exit_order" => {
            Box::pin(async move { c.exit_order(ORDER_ID, Product::Co).await.map(drop) })
        }
        "place_gtt" => Box::pin(async move { c.place_gtt(gtt()).await.map(drop) }),
        "modify_gtt" => {
            Box::pin(async move { c.modify_gtt(GTT_ALERT_ID, modify_gtt()).await.map(drop) })
        }
        "cancel_gtt" => Box::pin(async move { c.cancel_gtt(GTT_ALERT_ID).await.map(drop) }),
        "place_oco" => Box::pin(async move { c.place_oco(oco()).await.map(drop) }),
        "modify_oco" => {
            Box::pin(async move { c.modify_oco(OCO_ALERT_ID, modify_oco()).await.map(drop) })
        }
        "cancel_oco" => Box::pin(async move { c.cancel_oco(OCO_ALERT_ID).await.map(drop) }),
        "request_place_order" => Box::pin(request(
            c,
            "placeorder",
            Payload::new().with("exch", "NSE"),
            RequestOptions::write(),
        )),
        // The vector calls these four without `state_changing` (`read()` here): their known names alone make them
        // writes.
        "request_place_gtt" => Box::pin(request(
            c,
            "placegttorder",
            Payload::new().with("exch", "NSE"),
            RequestOptions::read(),
        )),
        "request_cancel_gtt" => Box::pin(request(
            c,
            "CANCELGTTORDER",
            Payload::new().with("al_id", REQ_GTT_ALERT_ID),
            RequestOptions::read(),
        )),
        "request_cancel_oco" => Box::pin(request(
            c,
            "CANCELOCOORDER",
            Payload::new().with("al_id", REQ_OCO_ALERT_ID),
            RequestOptions::read(),
        )),
        "request_place_iceberg" => Box::pin(request(
            c,
            "placeicebergorder",
            Payload::new().with("exch", "NSE"),
            RequestOptions::read(),
        )),
        "request_order_book_state_changing" => Box::pin(request(
            c,
            "OrderBook",
            Payload::new(),
            RequestOptions::write().expect_list(true),
        )),
        // `margins()`: the typed read of `Limits`.
        "limits" => Box::pin(async move { c.margins().await.map(drop) }),
        other => panic!("no vector call is named {other:?}"),
    }
}

/// How a vector call ended: with a result, or dropped after `interrupted` fired (`KeyboardInterrupt`).
pub(super) enum Ended {
    Returned(Result<(), Error>),
    Dropped,
}

/// Runs `call`, dropping it once the transport hands off a [`MemReply::Interrupt`].
pub(super) async fn run_or_drop(transport: &MemoryTransport, call: CallFuture<'_>) -> Ended {
    tokio::select! {
        biased;
        result = call => Ended::Returned(result),
        () = transport.interrupted() => Ended::Dropped,
    }
}

/// Checks how a call ended against a vector's `expected.error` (`null`, a contract class name or
/// `KeyboardInterrupt`).
pub(super) fn check_error(case: &str, ended: &Ended, want: &RawValue) {
    match (ended, want) {
        (Ended::Returned(Ok(())), RawValue::Null) => {}
        (Ended::Dropped, RawValue::String(w)) if w == "KeyboardInterrupt" => {}
        (Ended::Returned(Err(e)), RawValue::String(w)) => {
            assert_eq!(e.contract_name(), w, "{case}: error {e}");
        }
        (Ended::Returned(r), w) => panic!("{case}: returned {r:?}, want {w:?}"),
        (Ended::Dropped, w) => panic!("{case}: dropped, want {w:?}"),
    }
}

/// The JSON number `v` (seconds) as a duration.
fn seconds(v: &RawValue) -> Duration {
    match v {
        RawValue::Number(n) => duration_from_seconds(parse_decimal_text(n.as_str()).unwrap()),
        other => panic!("not a number: {other:?}"),
    }
}

fn int(v: &RawValue) -> u64 {
    match v {
        RawValue::Number(n) => n.as_str().parse().unwrap(),
        other => panic!("not a number: {other:?}"),
    }
}

/// The scripted replies of a case: `{body, status?}` or `{failure}`.
pub(super) fn replies(input: &RawValue) -> Vec<MemReply> {
    let RawValue::Array(items) = object(input).get("replies").unwrap() else {
        panic!("replies is not a list");
    };
    items
        .iter()
        .map(|item| {
            let o = object(item);
            if let Some(f) = o.get("failure") {
                return MemReply::failure(string(f));
            }
            let status = o
                .get("status")
                .map_or(200, |s| u16::try_from(int(s)).unwrap());
            MemReply::status(status, string(o.get("body").unwrap()))
        })
        .collect()
}

/// Checks that `lines` is `want` (`null`: no line) once; `timed` lines end with ` in <ms> ms`, removed first.
fn check_line(case: &str, what: &str, lines: &[String], want: &RawValue, timed: bool) {
    match want {
        RawValue::Null => assert!(
            lines.is_empty(),
            "{case}: {what} lines {lines:?}, want none"
        ),
        RawValue::String(w) => {
            assert_eq!(lines.len(), 1, "{case}: {what} lines {lines:?}, want one");
            let got = if timed {
                let (text, ms) = lines[0].rsplit_once(" in ").unwrap();
                let ms = ms.strip_suffix(" ms").unwrap();
                assert!(
                    ms.bytes().all(|b| b.is_ascii_digit()),
                    "{case}: time {ms:?}"
                );
                text
            } else {
                lines[0].as_str()
            };
            assert_eq!(got, w, "{case}: {what}");
        }
        other => panic!("{case}: {what} is {other:?}"),
    }
}

/// One case on its own paused current-thread runtime, logs captured on this thread.
fn run_case(name: &str, input: &RawValue, expected: &RawValue) {
    let inp = object(input);
    let exp = object(expected);
    let get = |k: &str| inp.get(k).unwrap_or_else(|| panic!("{name}: no input.{k}"));
    let mut config = mem_config();
    config.rate_limit_mode = match string(get("rate_limit_mode")) {
        "wait" => RateLimitMode::Wait,
        "raise" => RateLimitMode::Raise,
        other => panic!("{name}: rate_limit_mode {other}"),
    };
    config.order_rate_limit_max_wait = seconds(get("order_rate_limit_max_wait"));
    config.order_rate_limit_per_minute =
        u32::try_from(int(get("order_rate_limit_per_minute"))).unwrap();
    let mut options = ClientOptions::default().config(config);
    match string(get("token")) {
        "valid" => options = options.access_token(TOKEN),
        "none" => {}
        "expired" => {
            let issued = crate::client::utc_now() - TimeDelta::hours(72);
            options = options.token(AccessToken::new(TOKEN, issued).unwrap());
        }
        other => panic!("{name}: token {other}"),
    }
    let call_name = if matches!(get("invalid_parameters"), RawValue::Bool(true)) {
        "invalid_place_order"
    } else {
        string(get("call"))
    };
    let prior = int(get("prior_orders"));
    let call_at = seconds(get("call_at"));
    let closed = matches!(get("closed"), RawValue::Bool(true));

    let (logs, _guard) = capture_logs();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    rt.block_on(async {
        let transport = MemoryTransport::new();
        let c = mem_client(options, &transport);
        for _ in 0..prior {
            transport.script([MemReply::ok(
                r#"{"stat":"Ok","norenordno":"26111000000000"}"#,
            )]);
            vector_call(&c, "place_order").await.unwrap();
        }
        tokio::time::sleep(call_at).await;
        transport.script(replies(input));
        transport.reset();
        if closed {
            c.close().await;
        }
        let before = logs.text().len();

        let ended = run_or_drop(&transport, vector_call(&c, call_name)).await;

        check_error(name, &ended, exp.get("error").unwrap());
        if let Some(message) = exp.get("message") {
            let Ended::Returned(Err(Error::RateLimit(e))) = &ended else {
                panic!("{name}: not a rate-limit error");
            };
            assert_eq!(
                e.api.http_status, None,
                "{name}: a client-side refusal has no status"
            );
            assert_eq!(e.api.message, string(message), "{name}");
        }
        let text = logs.text()[before..].to_owned();
        check_line(
            name,
            "INFO",
            &logged(&text, "INFO", "tradesmart.orders"),
            exp.get("info").unwrap(),
            true,
        );
        check_line(
            name,
            "WARN",
            &logged(&text, "WARN", "tradesmart.orders"),
            exp.get("warning").unwrap(),
            false,
        );
        assert_eq!(
            transport.count() as u64,
            int(exp.get("requests").unwrap()),
            "{name}: requests that reached the transport"
        );
    });
}

#[test]
fn every_outcome_words_case() {
    let file = load_vectors("outcome_words.json");
    assert_eq!(
        file.cases.len(),
        77,
        "a case was added or removed: check this test"
    );
    for case in &file.cases {
        skips::ran("outcome_words.json", &case.name);
        run_case(&case.name, &case.input, &case.expected);
    }
    skips::finish("outcome_words.json");
}

/// Cancellation spelled out: the call is dropped once its request was handed off; one `unknown` line with the
/// interruption WARNING, one request, nothing resent.
#[test]
fn keyboard_interrupt_after_send_is_unknown() {
    let (logs, _guard) = capture_logs();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    rt.block_on(async {
        let transport = MemoryTransport::new();
        transport.script([MemReply::Interrupt]);
        let c = mem_client(
            ClientOptions::default()
                .config(mem_config())
                .access_token(TOKEN),
            &transport,
        );

        let ended = run_or_drop(&transport, vector_call(&c, "place_order")).await;

        assert!(matches!(ended, Ended::Dropped));
        let text = logs.text();
        let info = logged(&text, "INFO", "tradesmart.orders");
        assert_eq!(info.len(), 1, "{info:?}");
        assert!(
            info[0].starts_with("PlaceOrder unknown order_id=- in "),
            "{info:?}"
        );
        assert_eq!(
            logged(&text, "WARN", "tradesmart.orders"),
            ["PlaceOrder: outcome unknown - check orders()"]
        );
        assert_eq!(transport.count(), 1);
        // The GTT writes name the GTT read.
        transport.reset();
        transport.script([MemReply::Interrupt]);
        let before = logs.text().len();
        let ended = run_or_drop(&transport, vector_call(&c, "cancel_gtt")).await;
        assert!(matches!(ended, Ended::Dropped));
        let text = logs.text()[before..].to_owned();
        let info = logged(&text, "INFO", "tradesmart.orders");
        assert!(
            info[0].starts_with("CancelGTTOrder unknown al_id=26111200000010 in "),
            "{info:?}"
        );
        assert_eq!(
            logged(&text, "WARN", "tradesmart.orders"),
            ["CancelGTTOrder: outcome unknown - check pending_gtts()"]
        );
        assert_eq!(transport.count(), 1);
    });
}
