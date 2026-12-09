//! Stream messages (contract §9.2): every fixture frame decodes to its variant; the typed touchline and depth path
//! (straight from the tokens) gives exactly what the tree path gives; unknown, failing and invalid frames.

use bytes::Bytes;

use super::message_gen::{decode_frame, decode_tree};
use super::*;
use crate::core::json::parse_json;
use crate::models::support::{ModelError, ParseContext, TokenFail};
use crate::models::tests::fixture;
use crate::raw::{RawObject, RawValue};
use crate::testsupport::object;

/// Every frame of `ws_messages.json`, by name, as its JSON text.
fn fixture_frames() -> Vec<(String, Bytes)> {
    let root = fixture("ws_messages.json");
    object(&root)
        .iter()
        .map(|(name, v)| {
            let text = object(v).to_json_string();
            (name.to_owned(), Bytes::from(text.into_bytes()))
        })
        .collect()
}

fn decode(frame: &str) -> StreamMessage {
    decode_frame(
        Bytes::copy_from_slice(frame.as_bytes()),
        &mut ParseContext::new(),
    )
    .unwrap_or_else(|f| panic!("{frame}: {}", f.error))
}

/// The tree path for the same frame.
fn decode_by_tree(frame: &Bytes) -> StreamMessage {
    let value = parse_json(frame).unwrap();
    decode_tree(&value, frame, &mut ParseContext::new())
        .unwrap_or_else(|f| panic!("tree: {}", f.error))
}

fn variant(m: &StreamMessage) -> &'static str {
    match m {
        StreamMessage::ConnectAck(_) => "ConnectAck",
        StreamMessage::TouchlineAck(_) => "TouchlineAck",
        StreamMessage::TouchlineFeed(_) => "TouchlineFeed",
        StreamMessage::DepthAck(_) => "DepthAck",
        StreamMessage::DepthFeed(_) => "DepthFeed",
        StreamMessage::OrderUpdate(_) => "OrderUpdate",
        StreamMessage::PositionAck(_) => "PositionAck",
        StreamMessage::PositionUpdate(_) => "PositionUpdate",
        StreamMessage::UnsubscribeAck(_) => "UnsubscribeAck",
        StreamMessage::HeartbeatAck(_) => "HeartbeatAck",
        StreamMessage::Unknown(_) => "Unknown",
    }
}

/// The message's `raw()` (an unknown message is its object).
fn raw_of(m: &StreamMessage) -> &RawObject {
    match m {
        StreamMessage::ConnectAck(x) => x.raw(),
        StreamMessage::TouchlineAck(x) => x.raw(),
        StreamMessage::TouchlineFeed(x) => x.raw(),
        StreamMessage::DepthAck(x) => x.raw(),
        StreamMessage::DepthFeed(x) => x.raw(),
        StreamMessage::OrderUpdate(x) => x.raw(),
        StreamMessage::PositionAck(x) => x.raw(),
        StreamMessage::PositionUpdate(x) => x.raw(),
        StreamMessage::UnsubscribeAck(x) => x.raw(),
        StreamMessage::HeartbeatAck(x) => x.raw(),
        StreamMessage::Unknown(o) => o,
    }
}

#[test]
fn every_fixture_message_decodes_to_its_variant() {
    let want = [
        ("ak", "ConnectAck"),
        ("tk", "TouchlineAck"),
        ("tf", "TouchlineFeed"),
        ("dk", "DepthAck"),
        ("df", "DepthFeed"),
        ("om", "OrderUpdate"),
        ("pk", "PositionAck"),
        ("pm", "PositionUpdate"),
        ("uk", "UnsubscribeAck"),
        ("udk", "UnsubscribeAck"),
        ("uok", "UnsubscribeAck"),
        ("upk", "UnsubscribeAck"),
        ("hk", "HeartbeatAck"),
    ];
    let frames = fixture_frames();
    assert_eq!(frames.len(), 14);
    for (name, frame) in frames {
        let value = parse_json(&frame).unwrap();
        let t = match object(&value).get("t") {
            Some(RawValue::String(t)) => t.clone(),
            other => panic!("{name}: t is {other:?}"),
        };
        let mut pc = ParseContext::new();
        let msg =
            decode_frame(frame.clone(), &mut pc).unwrap_or_else(|f| panic!("{name}: {}", f.error));
        let expected = want.iter().find(|(wt, _)| *wt == t).unwrap().1;
        assert_eq!(variant(&msg), expected, "{name}");
        assert_eq!(msg.message_type(), t, "{name}");
        assert_eq!(raw_of(&msg), object(&value), "{name}: raw");
        assert!(pc.lenient.is_empty() && pc.new_shapes.is_empty(), "{name}");
    }
}

#[test]
fn the_typed_path_equals_the_tree_path_field_by_field_and_raw() {
    let mut frames: Vec<Bytes> = fixture_frames()
        .into_iter()
        .filter(|(n, _)| ["tk", "tf", "dk", "df"].contains(&n.as_str()))
        .map(|(_, f)| f)
        .collect();
    assert_eq!(frames.len(), 4);
    // Odd but valid frames: t last, a repeated key (the last value wins), containers and escapes in unknown keys,
    // numbers, null, blanks, the ATO sentinel, whitespace.
    for text in [
        r#"{"lp":"1.5","x":{"a":[1,{"b":2}],"c":"\"}"},"e":"NSE","t":"tf","lp":"2.50"}"#,
        "{ \"t\" : \"tk\" , \"tk\" : 22 , \"lp\" : 42949672.95 , \"v\" : null , \"pc\" : \"\" , \"ts\" : \"A\\u00e9\\n\" }",
        r#"{"t":"df","bp1":"","bq1":"4","52h":"1300.00","zz":[],"yy":{},"ft":"0"}"#,
        r#"{"t":"dk","ft":1730966400.9,"ltq":"5.0","ord_msg":"x"}"#,
    ] {
        frames.push(Bytes::copy_from_slice(text.as_bytes()));
    }
    for frame in frames {
        let typed = decode_frame(frame.clone(), &mut ParseContext::new())
            .unwrap_or_else(|f| panic!("{frame:?}: {}", f.error));
        let by_tree = decode_by_tree(&frame);
        assert_eq!(variant(&typed), variant(&by_tree), "{frame:?}");
        assert_ne!(variant(&typed), "Unknown", "{frame:?}");
        assert_eq!(raw_of(&typed), raw_of(&by_tree), "{frame:?}");
        // The typed reader itself (not the tree fallback) reads the frame, field by field (decimals with their
        // scale) as the tree path does.
        let tree = parse_json(&frame).unwrap();
        let diffs = match &typed {
            StreamMessage::TouchlineAck(_) => typed_vs_tree::<TouchlineAck>(&frame, &tree),
            StreamMessage::TouchlineFeed(_) => typed_vs_tree::<TouchlineFeed>(&frame, &tree),
            StreamMessage::DepthAck(_) => typed_vs_tree::<DepthAck>(&frame, &tree),
            StreamMessage::DepthFeed(_) => typed_vs_tree::<DepthFeed>(&frame, &tree),
            other => panic!("{frame:?}: {}", variant(other)),
        };
        assert!(diffs.is_empty(), "{frame:?}: fields differ: {diffs:?}");
    }
}

/// The four typed models: their token reader, their tree parser and the field comparison.
trait Typed: Sized {
    fn tokens(src: &Bytes, pc: &mut ParseContext) -> Result<Self, TokenFail>;
    fn tree(value: &RawValue, src: &Bytes, pc: &mut ParseContext) -> Result<Self, ModelError>;
    fn diffs(&self, other: &Self) -> Vec<&'static str>;
}

macro_rules! typed {
    ($($t:ident),*) => {$(
        impl Typed for $t {
            fn tokens(src: &Bytes, pc: &mut ParseContext) -> Result<Self, TokenFail> {
                $t::decode_tokens(src, pc)
            }
            fn tree(value: &RawValue, src: &Bytes, pc: &mut ParseContext) -> Result<Self, ModelError> {
                $t::parse(value, src, pc)
            }
            fn diffs(&self, other: &Self) -> Vec<&'static str> {
                self.differences(other)
            }
        }
    )*};
}
typed!(TouchlineAck, TouchlineFeed, DepthAck, DepthFeed);

/// The fields in which the typed reader and the tree parser disagree on `frame` (both must succeed).
fn typed_vs_tree<M: Typed>(frame: &Bytes, tree: &RawValue) -> Vec<&'static str> {
    let typed = M::tokens(frame, &mut ParseContext::new())
        .unwrap_or_else(|e| panic!("{frame:?}: the typed reader failed: {e:?}"));
    let by_tree = M::tree(tree, frame, &mut ParseContext::new()).unwrap();
    typed.diffs(&by_tree)
}

#[test]
fn the_typed_reader_refuses_a_failing_and_an_invalid_frame() {
    let mut pc = ParseContext::new();
    let failing = Bytes::from_static(br#"{"t":"tf","lp":"x"}"#);
    assert!(matches!(
        TouchlineFeed::decode_tokens(&failing, &mut pc),
        Err(TokenFail::Model)
    ));
    for invalid in [
        &br#"{"t":"tf","lp":"1""#[..],
        b"[1]",
        br#"{"t":"dk"} x"#,
        b"",
    ] {
        let frame = Bytes::copy_from_slice(invalid);
        assert!(
            matches!(
                DepthAck::decode_tokens(&frame, &mut pc),
                Err(TokenFail::Invalid)
            ),
            "{invalid:?}"
        );
    }
    // A field that differs is named.
    let a = TouchlineAck::decode_tokens(&Bytes::from_static(br#"{"t":"tk","lp":"1.10"}"#), &mut pc)
        .unwrap();
    let b = TouchlineAck::decode_tokens(&Bytes::from_static(br#"{"t":"tk","lp":"1.1"}"#), &mut pc)
        .unwrap();
    assert_eq!(a.differences(&b), ["last_price", "raw"]);
    assert!(a.differences(&a.clone()).is_empty());
}

#[test]
fn text_fields_of_a_typed_frame_share_the_frame() {
    // `tk` holds a JSON escape (backslash, `u0032`: the digit 2).
    let text = [
        r#"{"t":"tf","e":"NSE","tk":"2"#,
        "\\",
        r#"u0032","ts":"ACC-EQ"}"#,
    ]
    .concat();
    let frame = Bytes::from(text.into_bytes());
    let m = TouchlineFeed::decode_tokens(&frame, &mut ParseContext::new()).unwrap();
    let range = frame.as_ptr() as usize..frame.as_ptr() as usize + frame.len();
    for text in [
        &m.t,
        m.exchange.as_ref().unwrap(),
        m.tradingsymbol.as_ref().unwrap(),
    ] {
        assert!(
            range.contains(&(text.as_ptr() as usize)),
            "{text:?} is a copy"
        );
    }
    // An escaped string is unescaped (a copy).
    assert_eq!(m.token.as_deref(), Some("22"));
    assert!(!range.contains(&(m.token.as_ref().unwrap().as_ptr() as usize)));
}

#[test]
fn typed_touchline_fields() {
    let StreamMessage::TouchlineFeed(m) = decode(
        r#"{"t":"tf","e":"NSE","tk":"22","lp":"1156.50","v":"819900","bq1":"5","ft":"1730966401"}"#,
    ) else {
        panic!("not a touchline feed")
    };
    assert_eq!(m.t, "tf");
    assert_eq!(m.exchange.as_deref(), Some("NSE"));
    assert_eq!(m.token.as_deref(), Some("22"));
    assert_eq!(m.last_price.unwrap().to_string(), "1156.50");
    assert_eq!(m.volume.unwrap().to_string(), "819900");
    assert_eq!(m.bq1, Some(5));
    assert_eq!(m.ft.unwrap().timestamp(), 1_730_966_401);
    assert!(m.extra().is_empty());
    assert!(std::ptr::eq(m.raw(), m.raw()));
    // The ATO sentinel is no price.
    let StreamMessage::TouchlineFeed(m) = decode(r#"{"t":"tf","lp":"42949672.95"}"#) else {
        panic!()
    };
    assert_eq!(m.last_price, None);
}

#[test]
fn a_repeated_t_dispatches_on_the_last_value() {
    let msg = decode(r#"{"t":"tf","lp":"1","t":"om","norenordno":"7"}"#);
    let StreamMessage::OrderUpdate(u) = msg else {
        panic!("{msg:?}")
    };
    assert_eq!(u.order_id.as_deref(), Some("7"));
}

#[test]
fn an_unknown_type_is_an_unknown_message() {
    let msg = decode(r#"{"t":"zz","a":"1"}"#);
    let StreamMessage::Unknown(o) = &msg else {
        panic!("{msg:?}")
    };
    assert_eq!(msg.message_type(), "zz");
    assert_eq!(o.to_json_string(), r#"{"t":"zz","a":"1"}"#);

    let msg = decode(r#"{"t":5,"susertoken":"abc"}"#);
    assert_eq!(msg.message_type(), "");
    let StreamMessage::Unknown(o) = &msg else {
        panic!("{msg:?}")
    };
    assert_eq!(o.to_json_string(), r#"{"t":5,"susertoken":"***"}"#);
    assert_eq!(decode(r#"{"a":1}"#).message_type(), "");
}

#[test]
fn a_frame_that_is_not_a_json_object_is_unknown_with_its_text() {
    for text in ["not json", "[1,2]", r#"{"t":"tf","lp":"1""#, r#""tk""#, ""] {
        let msg = decode(text);
        let StreamMessage::Unknown(o) = &msg else {
            panic!("{text}: {msg:?}")
        };
        assert_eq!(o.keys().collect::<Vec<_>>(), ["text"], "{text}");
        assert_eq!(o.get("text"), Some(&RawValue::String(text.to_owned())));
        assert_eq!(msg.message_type(), "");
    }
    let msg = decode_frame(Bytes::from_static(b"\xff{"), &mut ParseContext::new()).unwrap();
    assert_eq!(
        raw_of(&msg).get("text"),
        Some(&RawValue::String("\u{fffd}{".to_owned()))
    );
}

#[test]
fn a_message_that_fails_its_model_is_an_unknown_message_and_the_failure() {
    for frame in [
        r#"{"t":"tk","lp":"x"}"#,
        r#"{"lp":"x","t":"df"}"#,
        r#"{"t":"hk","ft":"soon"}"#,
    ] {
        let failure = decode_frame(
            Bytes::copy_from_slice(frame.as_bytes()),
            &mut ParseContext::new(),
        )
        .unwrap_err();
        let StreamMessage::Unknown(o) = &failure.message else {
            panic!("{frame}")
        };
        assert_eq!(o.to_json_string(), *frame);
        assert!(!failure.error.fields().is_empty(), "{frame}");
        assert!(!failure.error.to_string().contains("\"x\""), "{frame}");
    }
    let failure = decode_frame(
        Bytes::from_static(br#"{"t":"tk","lp":"x"}"#),
        &mut ParseContext::new(),
    )
    .unwrap_err();
    assert_eq!(failure.message.message_type(), "tk");
    assert_eq!(failure.error.fields(), ["lp".to_owned()]);
    // A protected key of a lenient stream record fails it too.
    let failure = decode_frame(
        Bytes::from_static(br#"{"t":"om","status":[]}"#),
        &mut ParseContext::new(),
    )
    .unwrap_err();
    assert!(failure.error.is_protected());
}

#[test]
fn a_lenient_stream_field_is_none_and_reported() {
    let mut pc = ParseContext::new();
    let msg = decode_frame(
        Bytes::from_static(br#"{"t":"om","norenordno":"1","prc":"abc"}"#),
        &mut pc,
    )
    .unwrap();
    let StreamMessage::OrderUpdate(u) = msg else {
        panic!()
    };
    assert_eq!(u.price, None);
    assert_eq!(pc.lenient.len(), 1);
    assert_eq!(pc.lenient[0].subject, "OrderUpdate");
    assert_eq!(pc.lenient[0].keys, ["prc"]);
}

#[test]
fn a_list_of_objects_keeps_the_objects() {
    let msg = decode(r#"{"t":"pm","child_orders":[{"norenordno":12}]}"#);
    let StreamMessage::PositionUpdate(u) = msg else {
        panic!()
    };
    assert_eq!(u.child_orders.len(), 1);
    assert_eq!(u.child_orders[0].to_json_string(), r#"{"norenordno":12}"#);
}

#[test]
fn debug_of_an_unknown_message_is_cleaned_and_redacted() {
    let msg = decode("{\"t\":\"zz\",\"note\":\"Bearer abc\\u001b\",\"code\":\"x\"}");
    let text = format!("{msg:?}");
    assert!(text.starts_with("Unknown("), "{text}");
    assert!(!text.contains("abc") && !text.contains('\u{1b}'), "{text}");
}
