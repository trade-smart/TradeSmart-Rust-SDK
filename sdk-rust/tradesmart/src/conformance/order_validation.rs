//! `order_validation.json`: every case through its typed method over the in-memory transport: the endpoint and the
//! exact body bytes sent, or the `Error::RequestValidation` with the vector's fields, nothing sent and no outcome
//! line. The arguments become params through the crate-private [`ParamsBuilder`] (so a vector can leave out an
//! argument that `new(...)` requires).
//!
//! Seven cases cannot be written in Rust and are skipped (pinned in `skips::SKIPS`): an argument of a JSON type the
//! parameter's Rust type cannot hold (a boolean or an integer where the parameter is text, a boolean quantity or
//! trigger value).

use super::skips;
use std::sync::Arc;

use crate::client::params::ParamsBuilder;
use crate::client::{AsyncTradeSmart, ClientOptions};
use crate::error::Error;
use crate::raw::{RawObject, RawValue};
use crate::testsupport::memory_transport::{MemReply, MemoryTransport};
use crate::testsupport::{capture_logs, load_vectors, logged, object, spec_path, string, test_env};

/// The text of a shared fixture.
pub(super) fn fixture(name: &str) -> String {
    let path = spec_path(&format!("test-fixtures/{name}"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// A client of `uid` over a memory transport answering every request with `reply`.
pub(super) fn vector_client(uid: &str, reply: &str) -> (AsyncTradeSmart, Arc<MemoryTransport>) {
    let transport = MemoryTransport::new();
    transport.set_fallback(MemReply::ok(reply));
    let options = ClientOptions::default()
        .config(super::outcome_words::mem_config())
        .access_token(super::outcome_words::TOKEN);
    let c =
        AsyncTradeSmart::with_deps(uid, options, transport.clone(), Arc::new(test_env())).unwrap();
    (c, transport)
}

pub(super) fn run<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

/// The success reply of the endpoint `call` posts to.
fn success_reply(call: &str) -> String {
    fixture(match call {
        "place_order" | "modify_order" => "place_order_success.json",
        "cancel_order" | "exit_order" => "cancel_order_success.json",
        "order_margin" => "order_margin_success.json",
        "place_gtt" => "place_gtt_success.json",
        "modify_gtt" => "modify_gtt_success.json",
        "cancel_gtt" => "cancel_gtt_success.json",
        other => panic!("no call is named {other:?}"),
    })
}

/// Runs the vector call `call` with `args` on `c`.
async fn call(c: &AsyncTradeSmart, call: &str, args: &RawObject) -> Result<(), Error> {
    let b = ParamsBuilder::from_vector(args);
    match call {
        "place_order" => c.place_order(b.place_order()).await.map(drop),
        "modify_order" => c
            .modify_order(b.text("order_id"), b.modify_order())
            .await
            .map(drop),
        "cancel_order" => c.cancel_order(b.text("order_id")).await.map(drop),
        "exit_order" => c
            .exit_order(b.text("order_id"), b.product("product"))
            .await
            .map(drop),
        "order_margin" => c.order_margin(b.order_margin()).await.map(drop),
        "place_gtt" => c.place_gtt(b.place_gtt()).await.map(drop),
        "modify_gtt" => c
            .modify_gtt(b.text("alert_id"), b.modify_gtt())
            .await
            .map(drop),
        "cancel_gtt" => c.cancel_gtt(b.text("alert_id")).await.map(drop),
        other => panic!("no call is named {other:?}"),
    }
}

/// The `loc` path of every entry of a `RequestValidation` error, each whole (in its own order), the paths sorted.
pub(super) fn refused_paths(err: &Error) -> Vec<Vec<String>> {
    let Error::RequestValidation(rve) = err else {
        panic!("{err:?}, want RequestValidation");
    };
    let mut paths: Vec<Vec<String>> = rve.errors.iter().map(|e| e.loc.clone()).collect();
    paths.sort();
    paths
}

/// The paths a vector's `fields` stands for: one single-key path per field, or, for `[]` (a cross-field rule), one
/// entry with no path.
fn field_paths(fields: &[String]) -> Vec<Vec<String>> {
    if fields.is_empty() {
        return vec![Vec::new()];
    }
    let mut paths: Vec<Vec<String>> = fields.iter().map(|f| vec![f.clone()]).collect();
    paths.sort();
    paths
}

/// The argument values an error must never show: every non-enum text or number of four characters or more, at any
/// depth (enum words may be named by a rule's message).
pub(super) fn argument_values(args: &RawObject) -> Vec<String> {
    const ENUM_KEYS: [&str; 7] = [
        "exchange",
        "product",
        "order_type",
        "transaction_type",
        "validity",
        "alert_validity",
        "alert_type",
    ];
    let mut out = Vec::new();
    for (key, value) in args.iter() {
        if ENUM_KEYS.contains(&key) {
            continue;
        }
        let text = match value {
            RawValue::String(s) => s.clone(),
            RawValue::Number(n) => n.as_str().to_owned(),
            RawValue::Object(o) => {
                out.extend(argument_values(o));
                continue;
            }
            _ => continue,
        };
        if text.trim().len() >= 4 {
            out.push(text);
        }
    }
    out
}

/// Checks a refusal: every entry's whole `loc` path is one of `want` (sorted paths), nothing sent, no outcome line, no
/// value in any rendering of the error.
pub(super) fn check_refused(
    case: &str,
    err: &Error,
    want: &[Vec<String>],
    transport: &MemoryTransport,
    log: &str,
    values: &[String],
) {
    assert_eq!(refused_paths(err), want, "{case}: {err:?}");
    assert_eq!(transport.count(), 0, "{case}: a request was sent");
    let info = logged(log, "INFO", "tradesmart.orders");
    assert!(info.is_empty(), "{case}: outcome lines {info:?}");
    for shown in [err.to_string(), format!("{err:?}"), format!("{err:#?}")] {
        for value in values {
            assert!(
                !shown.contains(value.as_str()),
                "{case}: {shown} shows {value:?}"
            );
        }
    }
}

/// The strings of a vector list.
pub(super) fn strings(v: &RawValue) -> Vec<String> {
    let RawValue::Array(items) = v else {
        panic!("not a list: {v:?}");
    };
    items
        .iter()
        .map(|item| match item {
            RawValue::String(s) => s.clone(),
            RawValue::Number(n) => n.as_str().to_owned(),
            other => panic!("list item {other:?}"),
        })
        .collect()
}

#[test]
fn every_order_validation_case() {
    let vectors = load_vectors("order_validation.json");
    assert_eq!(
        vectors.cases.len(),
        103,
        "a case was added or removed: check this test"
    );
    let (mut bodies, mut refusals, mut skipped) = (0, 0, 0);
    for case in &vectors.cases {
        let input = object(&case.input);
        let expected = object(&case.expected);
        if let Some(reason) = skips::reach("order_validation.json", &case.name) {
            // Pinned: the skipped case is still the refusal it was.
            assert_eq!(
                expected.get("error"),
                Some(&RawValue::String("RequestValidationError".to_owned())),
                "{}: {reason}",
                case.name
            );
            skipped += 1;
            continue;
        }
        let name = string(input.get("call").unwrap());
        let args = object(input.get("arguments").unwrap());
        let (logs, _guard) = capture_logs();
        let (c, transport) = vector_client("TEST123", &success_reply(name));
        let result = run(call(&c, name, args));
        if let Some(error) = expected.get("error") {
            assert_eq!(string(error), "RequestValidationError", "{}", case.name);
            let err = result.expect_err(&case.name);
            let want = field_paths(&strings(expected.get("fields").unwrap()));
            check_refused(
                &case.name,
                &err,
                &want,
                &transport,
                &logs.text(),
                &argument_values(args),
            );
            refusals += 1;
            continue;
        }
        result.unwrap_or_else(|e| panic!("{}: {e:?}", case.name));
        let sent = transport.requests();
        assert_eq!(sent.len(), 1, "{}", case.name);
        let endpoint = string(expected.get("endpoint").unwrap());
        assert_eq!(
            sent[0].url,
            format!("http://127.0.0.1:1/api/{endpoint}"),
            "{}",
            case.name
        );
        assert_eq!(
            sent[0].body,
            string(expected.get("body").unwrap()),
            "{}",
            case.name
        );
        bodies += 1;
    }
    assert_eq!(skipped, skips::count("order_validation.json"));
    assert_eq!((bodies, refusals), (48, 48));
    skips::finish("order_validation.json");
}
