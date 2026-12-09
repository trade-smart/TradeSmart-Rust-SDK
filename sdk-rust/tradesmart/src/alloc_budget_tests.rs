//! Heap-allocation budgets of the latency paths: a test-only global allocator that counts the
//! allocations of the current thread.
//!
//! Each budget is the number measured when it was set; a change that needs more fails here and must be
//! justified, never absorbed. The touchline budget may never rise above its pass mark of 2.
//!
//! Every measurement is of the steady state: the path runs once untimed first (as the long-running reader or client
//! has), then once counted. Before measuring, each test installs the test-wide `tracing` dispatcher that
//! [`capture_logs`](crate::testsupport::capture_logs) installs, so the callsites' interest is the same whichever test
//! of this binary ran first.
// The one place in the tests that implements an allocator: each `unsafe` block forwards to the system allocator.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;

use bytes::Bytes;
use http::HeaderMap;
use rust_decimal::Decimal;

use crate::client::PlaceOrderParams;
use crate::client::engine::{classified_reply, request_body};
use crate::client::hot_path::{place_order_ack, place_order_payload};
use crate::core::classify::Expect;
use crate::core::fields::UnknownShapes;
use crate::core::jdata::encode_jdata;
use crate::error::Error;
use crate::log::{SafeText, ts_debug};
use crate::models::support::ParseContext;
use crate::models::tests::fixture;
use crate::models::{Exchange, OrderType, Product, TransactionType};
use crate::price::Price;
use crate::stream::{HandOff, StreamMessage, StreamOptions, decode_frame};
use crate::testsupport::{install_global_dispatcher, object};

/// The pass mark for decoding a touchline frame: the budget below may never rise above it.
#[allow(
    dead_code,
    reason = "used only by a const assertion, which Rust 1.85 does not count as a use"
)]
const TOUCHLINE_PASS_MARK: usize = 2;
/// Decoding a touchline feed (`tf`) or acknowledgement (`tk`): read straight from the frame's tokens, every text
/// field a slice of the frame.
const TOUCHLINE_BUDGET: usize = 0;
/// Decoding a depth feed (`df`) or acknowledgement (`dk`).
const DEPTH_BUDGET: usize = 0;
/// Decoding an order update (`om`): through the JSON tree (the tree's keys and values, then the model).
const ORDER_UPDATE_BUDGET: usize = 207;
/// Validating a `PlaceOrder` and encoding its body into a reused buffer (the payload's keys and texts).
const PLACE_ORDER_ENCODE_BUDGET: usize = 31;
/// Building the engine's `PlaceOrder` request body from its payload, once per call as `call` does, with the handle
/// kept for a retry (9 before the buffer was sized up front, which removed its growth): the buffer, the
/// `Bytes` shared header and the encoder's own (its key-path list, number texts). Separate from the reused-buffer
/// encode budget above.
const PLACE_ORDER_BODY_BUDGET: usize = 4;
/// Classifying an `Ok` `PlaceOrder` reply and reading its order id (the reply's JSON tree, then the model).
const PLACE_ORDER_REPLY_BUDGET: usize = 22;
/// Handing one touchline from the sink to `on_touchline`: the box of the handler's future.
const HAND_OFF_BUDGET: usize = 1;
/// Handing one touchline to `on_message` and `on_touchline`: one box per handler call; the copy of the message each
/// call gets allocates nothing (its texts share the frame).
const HAND_OFF_TWO_HANDLERS_BUDGET: usize = 2;

thread_local! {
    /// Allocations made by this thread (a `const` initialiser: no lazy setup, no destructor, so the allocator can
    /// read it at any time).
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

/// The system allocator, counting every allocation of the calling thread (`realloc` and `alloc_zeroed` go through
/// `alloc` by their default methods, so they count too).
struct Counting;

// SAFETY: every method forwards to `System` with the caller's arguments unchanged, so `System`'s guarantees hold.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // A thread being torn down may no longer reach its locals: then nothing is counted.
        _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
        // SAFETY: the caller's layout is passed on as `GlobalAlloc::alloc` requires.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` was returned by `System.alloc` with this `layout` (every allocation goes through `alloc`).
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Runs `f` and returns its result and the heap allocations it made on this thread.
fn count_allocations<R>(f: impl FnOnce() -> R) -> (R, usize) {
    let before = ALLOCATIONS.with(Cell::get);
    let result = f();
    let after = ALLOCATIONS.with(Cell::get);
    (result, after - before)
}

/// The steady-state allocations of `f`: the dispatcher installed, `f` run once uncounted, then once counted.
fn steady_allocations<R>(mut f: impl FnMut() -> R) -> (R, usize) {
    install_global_dispatcher();
    drop(f());
    count_allocations(f)
}

/// The `ws_messages.json` frame `name` as an already-shared `Bytes` (the reader hands the decoder a frame it shares).
fn shared_frame(name: &str) -> Bytes {
    let root = fixture("ws_messages.json");
    let text = object(object(&root).get(name).unwrap()).to_json_string();
    let frame = Bytes::from(text.into_bytes());
    // The first clone of a vector-backed `Bytes` makes it shared (one allocation); later clones only count.
    drop(frame.clone());
    frame
}

/// The steady-state allocations of decoding the frame `name` with one long-lived parse context, as the reader does.
fn decode_allocations(name: &str) -> (StreamMessage, usize) {
    let frame = shared_frame(name);
    let mut pc = ParseContext::new();
    let (message, allocations) = steady_allocations(|| decode_frame(frame.clone(), &mut pc));
    (message.unwrap(), allocations)
}

fn limit_order() -> PlaceOrderParams {
    PlaceOrderParams::new(
        Exchange::Nse,
        "TESTCO-EQ",
        1,
        TransactionType::Buy,
        Product::Mis,
        OrderType::Limit,
    )
    .price(Price::from(Decimal::new(200_005, 2)))
    .tag("t-1")
}

// The touchline budget never rises above the pass mark.
#[allow(clippy::absurd_extreme_comparisons)]
const _: () = assert!(TOUCHLINE_BUDGET <= TOUCHLINE_PASS_MARK);

/// Fails when `what` took more than `budget` allocations.
fn assert_within(what: &str, allocations: usize, budget: usize) {
    assert!(
        allocations <= budget,
        "{what}: {allocations} allocations, budget {budget}"
    );
}

#[test]
fn decoding_a_touchline_feed_stays_within_its_budget() {
    let (message, allocations) = decode_allocations("tf");
    assert!(
        matches!(message, StreamMessage::TouchlineFeed(_)),
        "{message:?}"
    );
    assert_within("tf", allocations, TOUCHLINE_BUDGET);
}

#[test]
fn decoding_a_touchline_acknowledgement_stays_within_its_budget() {
    let (message, allocations) = decode_allocations("tk");
    assert!(
        matches!(message, StreamMessage::TouchlineAck(_)),
        "{message:?}"
    );
    assert_within("tk", allocations, TOUCHLINE_BUDGET);
}

#[test]
fn decoding_depth_frames_stays_within_their_budget() {
    for name in ["dk", "df"] {
        let (message, allocations) = decode_allocations(name);
        assert!(
            matches!(
                message,
                StreamMessage::DepthAck(_) | StreamMessage::DepthFeed(_)
            ),
            "{name}: {message:?}"
        );
        assert_within(name, allocations, DEPTH_BUDGET);
    }
}

#[test]
fn decoding_an_order_update_stays_within_its_budget() {
    let (message, allocations) = decode_allocations("om");
    assert!(
        matches!(message, StreamMessage::OrderUpdate(_)),
        "{message:?}"
    );
    assert_within("om", allocations, ORDER_UPDATE_BUDGET);
}

#[test]
fn encoding_a_place_order_into_a_reused_buffer_stays_within_its_budget() {
    let params = limit_order();
    let mut out = Vec::with_capacity(512);
    let (result, allocations) = steady_allocations(|| {
        let payload = place_order_payload("BENCH01", None, &params)?;
        encode_jdata(&payload, &mut out)
    });
    result.unwrap();
    assert!(
        out.starts_with(b"jData={"),
        "{}",
        String::from_utf8_lossy(&out)
    );
    assert_within("PlaceOrder encode", allocations, PLACE_ORDER_ENCODE_BUDGET);
}

#[test]
fn building_the_engines_place_order_body_stays_within_its_budget() {
    let payload = place_order_payload("BENCH01", None, &limit_order()).unwrap();
    let (result, allocations) = steady_allocations(|| {
        let body = request_body(&payload)?;
        // `call` keeps one handle for a read's retry and sends the other.
        let kept = body.clone();
        Ok::<_, Error>((body, kept))
    });
    let (body, kept) = result.unwrap();
    assert!(
        body.starts_with(b"jData={\"uid\":\"BENCH01\""),
        "{}",
        String::from_utf8_lossy(&body)
    );
    assert_eq!(body, kept);
    assert_within("PlaceOrder body", allocations, PLACE_ORDER_BODY_BUDGET);
}

#[test]
fn reading_an_ok_place_order_reply_stays_within_its_budget() {
    let body = fixture("place_order_success.json")
        .to_json_string()
        .into_bytes();
    let shapes = Arc::new(UnknownShapes::default());
    let headers = HeaderMap::new();
    let (id, allocations) = steady_allocations(|| {
        let reply = classified_reply(
            "PlaceOrder",
            200,
            &headers,
            &body,
            true,
            Expect::Object,
            false,
        )?;
        place_order_ack(&reply, Arc::clone(&shapes))
    });
    assert_eq!(id.unwrap(), "26110700000001");
    assert_within("PlaceOrder reply", allocations, PLACE_ORDER_REPLY_BUDGET);
}

/// The steady-state allocations of handing a decoded touchline feed to the handlers of `options`.
fn hand_off_allocations(options: StreamOptions) -> usize {
    let hand_off = HandOff::new(options.handlers);
    let (message, _) = decode_allocations("tf");
    let (delivered, allocations) = steady_allocations(|| hand_off.hand_off_one(message.clone()));
    assert!(delivered);
    allocations
}

fn on_touchline(options: StreamOptions) -> StreamOptions {
    options.on_touchline(|msg: StreamMessage| async move {
        drop(std::hint::black_box(msg));
    })
}

#[test]
fn handing_a_touchline_to_its_handler_stays_within_its_budget() {
    let allocations = hand_off_allocations(on_touchline(StreamOptions::default()));
    assert_within("hand-off", allocations, HAND_OFF_BUDGET);
}

#[test]
fn handing_a_touchline_to_two_handlers_stays_within_its_budget() {
    let options =
        on_touchline(StreamOptions::default()).on_message(|msg: StreamMessage| async move {
            drop(std::hint::black_box(msg));
        });
    let allocations = hand_off_allocations(options);
    assert_within(
        "hand-off to two handlers",
        allocations,
        HAND_OFF_TWO_HANDLERS_BUDGET,
    );
}

#[test]
fn a_filtered_out_event_allocates_nothing() {
    let n = 7_u64;
    // No subscriber of this test's own: only the test-wide dispatcher, which enables nothing.
    let ((), allocations) = steady_allocations(|| {
        ts_debug!(T_TRANSPORT, SafeText::owned(format!("filtered {n}")), n = n);
    });
    assert_eq!(allocations, 0, "with no subscriber");
    // A subscriber at INFO: a DEBUG event is filtered out before its message is formatted.
    let subscriber = tracing_subscriber::fmt()
        .with_writer(std::io::sink)
        .with_max_level(tracing::Level::INFO)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let ((), allocations) = steady_allocations(|| {
        ts_debug!(T_TRANSPORT, SafeText::owned(format!("filtered {n}")), n = n);
    });
    assert_eq!(allocations, 0, "with an INFO subscriber");
}

#[test]
fn the_counter_sees_an_allocation() {
    let (v, allocations) = count_allocations(|| vec![1u8; 32]);
    assert_eq!(v.len(), 32);
    assert_eq!(allocations, 1);
}
