//! `stream_backlog.json`: the stream's delivery buffer under backpressure (contract §9.7). Every case drives the
//! [`Backlog`] the stream's dispatch queue and `messages()` queue are built on: each `put` is a wire message decoded by
//! the stream's frame decoder (as the reader hands it on), each `take` pops as a consumer would, and the rest is
//! drained at the end. The delivered wire payloads (a merged entry carries its merged fields), the merge count and
//! the two backlog WARNINGs (`merging_started`, `caught_up`, in order) must match.

use super::skips;
use std::convert::Infallible;

use bytes::Bytes;

use crate::models::support::ParseContext;
use crate::raw::{RawObject, RawValue};
use crate::stream::backlog::{Backlog, Item, wire_of};
use crate::stream::decode_frame;
use crate::testsupport::{capture_logs, load_vectors, logged, object, string};

/// The JSON number in `v` as a `usize`.
fn count(v: &RawValue) -> usize {
    match v {
        RawValue::Number(n) => n.as_str().parse().unwrap(),
        other => panic!("not a number: {other:?}"),
    }
}

/// An object's entries as compact JSON, sorted by key (the vectors' objects are written with sorted keys; the
/// delivered ones keep the wire order with merged keys at the end).
fn sorted(o: &RawObject) -> Vec<(String, String)> {
    let mut entries: Vec<(String, String)> = o
        .iter()
        .map(|(k, v)| (k.to_owned(), v.to_json_string()))
        .collect();
    entries.sort();
    entries
}

/// One delivered item's wire payload (the backlog of a `messages()` queue holds no control entries).
fn payload(item: Item<Infallible>) -> Vec<(String, String)> {
    match item {
        Item::Message(msg) => sorted(wire_of(&msg)),
        Item::Control(never) => match never {},
    }
}

/// The backlog WARNINGs logged, as the vector's names.
fn warnings(text: &str) -> Vec<String> {
    logged(text, "WARN", "tradesmart.stream")
        .into_iter()
        .map(|line| {
            if line.starts_with("Stream consumer is falling behind") {
                "merging_started".to_owned()
            } else if line.starts_with("Stream consumer caught up") {
                "caught_up".to_owned()
            } else {
                panic!("unexpected WARNING: {line}")
            }
        })
        .collect()
}

#[test]
fn every_case() {
    let vectors = load_vectors("stream_backlog.json");
    assert_eq!(
        vectors.cases.len(),
        15,
        "a case was added or removed: check this test"
    );
    for case in &vectors.cases {
        skips::ran("stream_backlog.json", &case.name);
        let name = &case.name;
        let input = object(&case.input);
        let expected = object(&case.expected);
        let (logs, guard) = capture_logs();
        let mut backlog: Backlog<Infallible> = Backlog::new(count(input.get("limit").unwrap()));
        let mut delivered = Vec::new();
        let RawValue::Array(ops) = input.get("ops").unwrap() else {
            panic!("{name}: ops is not a list");
        };
        for op in ops {
            let op = object(op);
            if let Some(put) = op.get("put") {
                let frame = Bytes::from(object(put).to_json_string().into_bytes());
                let msg = decode_frame(frame, &mut ParseContext::new()).unwrap();
                backlog.put(msg);
            } else {
                for _ in 0..count(op.get("take").unwrap()) {
                    delivered.push(payload(backlog.pop().unwrap()));
                }
            }
        }
        while let Some(item) = backlog.pop() {
            delivered.push(payload(item));
        }
        drop(guard);

        let RawValue::Array(want) = expected.get("delivered").unwrap() else {
            panic!("{name}: delivered is not a list");
        };
        let want: Vec<_> = want.iter().map(|v| sorted(object(v))).collect();
        assert_eq!(delivered, want, "{name}: delivered");
        assert_eq!(
            backlog.merged(),
            count(expected.get("merged").unwrap()) as u64,
            "{name}: merged"
        );
        let RawValue::Array(want) = expected.get("warnings").unwrap() else {
            panic!("{name}: warnings is not a list");
        };
        let want: Vec<String> = want.iter().map(|w| string(w).to_owned()).collect();
        assert_eq!(warnings(&logs.text()), want, "{name}: warnings");
    }
    skips::finish("stream_backlog.json");
}
