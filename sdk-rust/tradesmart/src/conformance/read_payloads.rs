//! `read_payloads.json`: every read method driven through the client over the in-memory transport: the exact
//! endpoint and request body of an accepted call, or the `RequestValidationError` fields of a refused one (with no
//! request sent).
//!
//! Three cases cannot be written in Rust's types and are skipped here, each with its reason (`skips::SKIPS`): a numeric id
//! or token (the parameters are `&str`) and a float time (a `TimeInput` is never built from a float).

use super::skips;
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, NaiveDateTime};

use crate::client::{AsyncTradeSmart, ClientOptions, HistoricalDataOptions, HoldingsOptions};
use crate::config::ClientConfig;
use crate::error::Error;
use crate::models::{Exchange, Product};
use crate::price::Price;
use crate::raw::{RawObject, RawValue};
use crate::testsupport::memory_transport::{MemReply, MemoryTransport};
use crate::testsupport::{load_vectors, object, string, test_env};
use crate::time_input::TimeInput;

const CASES: usize = 32;

/// The reply every call is given: one the call's decoder may accept or refuse; only the request matters here.
fn reply_for(call: &str) -> &'static str {
    match call {
        "search_instruments" | "option_chain" => r#"{"stat":"Ok","values":[]}"#,
        "profile" | "margins" | "quote" | "security_info" | "gtt_alert_types" => r#"{"stat":"Ok"}"#,
        _ => "[]",
    }
}

fn time(v: &RawValue) -> TimeInput {
    match v {
        RawValue::Number(n) => TimeInput::epoch(n.as_str().parse().unwrap()),
        RawValue::String(s) => TimeInput::text(s),
        RawValue::Object(o) => {
            if let Some(RawValue::String(text)) = o.get("datetime") {
                match DateTime::parse_from_rfc3339(text) {
                    Ok(t) => TimeInput::from(t),
                    Err(_) => TimeInput::from(
                        NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S").unwrap(),
                    ),
                }
            } else if let Some(RawValue::String(text)) = o.get("date") {
                TimeInput::from(NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap())
            } else {
                panic!("unknown time argument {o:?}")
            }
        }
        other => panic!("unknown time argument {other:?}"),
    }
}

fn exchange(args: &RawObject) -> Exchange {
    string(args.get("exchange").unwrap()).parse().unwrap()
}

fn text<'a>(args: &'a RawObject, key: &str) -> &'a str {
    string(args.get(key).unwrap())
}

fn number(args: &RawObject, key: &str) -> Option<u32> {
    match args.get(key) {
        Some(RawValue::Number(n)) => Some(n.as_str().parse().unwrap()),
        _ => None,
    }
}

/// Makes the call `name` with `args`; only its error (if any) matters.
async fn make_call(c: &AsyncTradeSmart, name: &str, args: &RawObject) -> Result<(), Error> {
    match name {
        "profile" => c.profile().await.map(drop),
        "margins" => c.margins().await.map(drop),
        "positions" => c.positions().await.map(drop),
        "holdings" => {
            let mut options = HoldingsOptions::default();
            if let Some(p) = args.get("product") {
                options = options.product(string(p).parse::<Product>().unwrap());
            }
            c.holdings(options).await.map(drop)
        }
        "orders" => c.orders().await.map(drop),
        "order_history" => c.order_history(text(args, "order_id")).await.map(drop),
        "trades" => c.trades().await.map(drop),
        "pending_gtts" => c.pending_gtts().await.map(drop),
        "triggered_gtts" => c.triggered_gtts().await.map(drop),
        "gtt_alert_types" => c.gtt_alert_types().await.map(drop),
        "search_instruments" => c.search_instruments(text(args, "text")).await.map(drop),
        "quote" => c.quote(exchange(args), text(args, "token")).await.map(drop),
        "security_info" => c
            .security_info(exchange(args), text(args, "token"))
            .await
            .map(drop),
        "option_chain" => c
            .option_chain(
                exchange(args),
                text(args, "tradingsymbol"),
                Price::text(text(args, "strike_price")),
                number(args, "count").unwrap(),
            )
            .await
            .map(drop),
        "historical_data" => {
            let mut options = HistoricalDataOptions::default();
            if let Some(v) = args.get("from_date") {
                options = options.from(time(v));
            }
            if let Some(v) = args.get("to_date") {
                options = options.to(time(v));
            }
            if let Some(i) = number(args, "interval") {
                options = options.interval(i);
            }
            c.historical_data(exchange(args), text(args, "token"), options)
                .await
                .map(drop)
        }
        "daily_history" => c
            .daily_history(
                exchange(args),
                text(args, "tradingsymbol"),
                time(args.get("from_date").unwrap()),
                time(args.get("to_date").unwrap()),
            )
            .await
            .map(drop),
        other => panic!("no read method {other}"),
    }
}

#[tokio::test]
async fn every_case() {
    let vectors = load_vectors("read_payloads.json");
    assert_eq!(
        vectors.cases.len(),
        CASES,
        "read_payloads.json changed its case count: check this test"
    );
    let mut ran = 0;
    for case in &vectors.cases {
        if let Some(reason) = skips::reach("read_payloads.json", &case.name) {
            assert!(!reason.is_empty());
            continue;
        }
        ran += 1;
        let input = object(&case.input);
        let name = string(input.get("call").unwrap());
        let RawValue::Object(args) = input.get("arguments").unwrap() else {
            panic!("{}: arguments is not an object", case.name);
        };
        let transport = MemoryTransport::new();
        transport.set_fallback(MemReply::ok(reply_for(name)));
        let client = AsyncTradeSmart::with_deps(
            "TEST123",
            ClientOptions::default()
                .config(ClientConfig {
                    base_url: "http://127.0.0.1:1/api".to_owned(),
                    ..ClientConfig::default()
                })
                .access_token("synthetic-token-0001"),
            transport.clone(),
            Arc::new(test_env()),
        )
        .unwrap();
        let result = make_call(&client, name, args).await;
        let expected = object(&case.expected);
        if let Some(error) = expected.get("error") {
            assert_eq!(string(error), "RequestValidationError", "{}", case.name);
            let Err(Error::RequestValidation(refused)) = result else {
                panic!(
                    "{}: want a RequestValidationError, got {result:?}",
                    case.name
                );
            };
            let RawValue::Array(fields) = expected.get("fields").unwrap() else {
                panic!("{}: fields is not a list", case.name);
            };
            let want: Vec<&str> = fields.iter().map(string).collect();
            let got: Vec<&str> = refused
                .errors
                .iter()
                .map(|e| e.loc.first().map_or("", String::as_str))
                .collect();
            assert_eq!(got, want, "{}", case.name);
            assert_eq!(transport.count(), 0, "{}: nothing may be sent", case.name);
        } else {
            let sent = transport.requests();
            assert_eq!(sent.len(), 1, "{}: one request", case.name);
            assert_eq!(
                sent[0].url,
                format!(
                    "http://127.0.0.1:1/api/{}",
                    string(expected.get("endpoint").unwrap())
                ),
                "{}",
                case.name
            );
            assert_eq!(
                sent[0].body,
                string(expected.get("body").unwrap()),
                "{}",
                case.name
            );
        }
    }
    assert_eq!(ran + skips::count("read_payloads.json"), CASES);
    skips::finish("read_payloads.json");
}
