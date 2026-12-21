//! `ws_connect_ack.json`: which `s` of the connect acknowledgement accepts the connection. Every case runs twice:
//! through [`ack_accepted`] on the text, and as a whole `ak` frame decoded by the stream's frame decoder and judged by
//! [`ack_verdict`], the engine's decision (a rejection is `AuthenticationError` with endpoint `WebSocket`).

use super::skips;
use bytes::Bytes;

use crate::models::support::ParseContext;
use crate::raw::{RawObject, RawValue};
use crate::stream::proto::{ack_accepted, ack_verdict};
use crate::stream::{StreamMessage, decode_frame};
use crate::testsupport::{load_vectors, object, string};

#[test]
fn every_case() {
    let vectors = load_vectors("ws_connect_ack.json");
    assert_eq!(
        vectors.cases.len(),
        11,
        "a case was added or removed: check this test"
    );
    for case in &vectors.cases {
        skips::ran("ws_connect_ack.json", &case.name);
        let name = &case.name;
        let s = string(object(&case.input).get("s").unwrap());
        let accepted = object(&case.expected).get("accepted") == Some(&RawValue::Bool(true));
        assert_eq!(ack_accepted(s), accepted, "{name}: {s:?}");

        let mut frame = RawObject::new();
        frame.insert("t".to_owned(), RawValue::String("ak".to_owned()));
        frame.insert("uid".to_owned(), RawValue::String("TEST123".to_owned()));
        frame.insert("s".to_owned(), RawValue::String(s.to_owned()));
        let bytes = Bytes::from(frame.to_json_string().into_bytes());
        let message = decode_frame(bytes, &mut ParseContext::new()).unwrap();
        let StreamMessage::ConnectAck(ack) = message else {
            panic!("{name}: {message:?}");
        };
        match ack_verdict(&ack, "") {
            Ok(()) => assert!(accepted, "{name}"),
            Err(err) => {
                assert!(!accepted, "{name}");
                assert_eq!(err.contract_name(), "AuthenticationError", "{name}");
                assert_eq!(err.as_api().unwrap().endpoint, "WebSocket", "{name}");
                assert!(
                    err.to_string()
                        .starts_with("WebSocket authentication rejected (s="),
                    "{name}: {err}"
                );
            }
        }
    }
    skips::finish("ws_connect_ack.json");
}
