//! Instruction-count benchmarks of the latency paths, run under Valgrind's callgrind by gungraun:
//! decoding a touchline, a depth and an order-update frame, the reader → handler hand-off, encoding a `PlaceOrder`
//! and reading its `Ok` reply, the whole `place_order` call over an in-memory transport, and the stream reader's whole
//! per-frame work up to the `messages()` pop. `sh scripts/bench-check.sh` runs them and compares each count with
//! `bench-baseline/instructions.txt`. Each benchmark runs its path once untimed first (the steady state of a
//! long-running process), then once measured; the setup is never counted.
//!
//! Built only with `--cfg tradesmart_bench` (the script sets it); otherwise an empty program.

#[cfg(not(tradesmart_bench))]
fn main() {}

#[cfg(tradesmart_bench)]
#[allow(
    missing_docs,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::print_stdout,
    clippy::float_arithmetic
)]
mod benches {
    use std::hint::black_box;

    use bytes::Bytes;
    use gungraun::{library_benchmark, library_benchmark_group, main};
    use rust_decimal::Decimal;
    use tradesmart::__bench::{
        FrameDecoder, HandOff, OrderCall, ReaderFrame, ReplyReader, classify_ok, decode_frame,
        encode_place_order,
    };
    use tradesmart::{
        Exchange, OrderType, PlaceOrderParams, Price, Product, StreamMessage, TransactionType,
    };

    /// A file of `specifications/test-fixtures/`.
    fn fixture(name: &str) -> serde_json::Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../specifications/test-fixtures")
            .join(name);
        let text = std::fs::read_to_string(&path).expect("fixture");
        serde_json::from_str(&text).expect("fixture JSON")
    }

    /// The `ws_messages.json` frame `name`, already shared (as the reader's frames are).
    fn frame(name: &str) -> Bytes {
        let text = serde_json::to_string(&fixture("ws_messages.json")[name]).expect("frame");
        let frame = Bytes::from(text.into_bytes());
        drop(frame.clone());
        frame
    }

    /// Whether a decoded message is the variant a benchmark measures (never `Unknown`: a frame that failed its model).
    type Expected = fn(&StreamMessage) -> bool;

    fn touchline_feed(message: &StreamMessage) -> bool {
        matches!(message, StreamMessage::TouchlineFeed(_))
    }

    fn depth_feed(message: &StreamMessage) -> bool {
        matches!(message, StreamMessage::DepthFeed(_))
    }

    fn order_update(message: &StreamMessage) -> bool {
        matches!(message, StreamMessage::OrderUpdate(_))
    }

    /// A decoder that has decoded `name` once (into the `expected` variant, else the setup fails), that frame and
    /// the check.
    fn decoder(name: &str, expected: Expected) -> (FrameDecoder, Bytes, Expected) {
        let frame = frame(name);
        let mut decoder = FrameDecoder::default();
        let message = decode_frame(&mut decoder, &frame);
        assert!(expected(&message), "{name} decoded as {message:?}");
        (decoder, frame, expected)
    }

    #[library_benchmark]
    #[bench::touchline_feed(decoder("tf", touchline_feed))]
    #[bench::depth_feed(decoder("df", depth_feed))]
    #[bench::order_update(decoder("om", order_update))]
    fn decode(
        (mut decoder, frame, expected): (FrameDecoder, Bytes, Expected),
    ) -> (StreamMessage, FrameDecoder, Bytes) {
        let message = decode_frame(&mut decoder, black_box(&frame));
        // A broken decode fails the run instead of showing up as a drop in the count.
        assert!(expected(&message), "decoded as {message:?}");
        // Returned, so their drops are not counted.
        black_box((message, decoder, frame))
    }

    /// The hand-off (with `on_message` too, or `on_touchline` only) after one message went through (delivered, else
    /// the setup fails), and a decoded touchline feed.
    fn hand_off(on_message: bool) -> (HandOff, StreamMessage) {
        let hand_off = HandOff::new(on_message);
        let (mut decoder, frame, _) = decoder("tf", touchline_feed);
        let message = decode_frame(&mut decoder, &frame);
        assert!(touchline_feed(&message), "tf decoded as {message:?}");
        assert!(hand_off.hand_off_one(message.clone()), "not delivered");
        (hand_off, message)
    }

    #[library_benchmark]
    #[bench::on_touchline(hand_off(false))]
    #[bench::on_message_and_on_touchline(hand_off(true))]
    fn hand_off_one((hand_off, message): (HandOff, StreamMessage)) -> HandOff {
        let delivered = hand_off.hand_off_one(black_box(message));
        // A message that did not reach the handlers fails the run instead of showing up as a drop in the count.
        assert!(delivered, "not delivered");
        black_box(hand_off)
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

    /// Whether `out` holds a `PlaceOrder` body.
    fn is_place_order_body(out: &[u8]) -> bool {
        out.starts_with(b"jData={\"uid\":\"BENCH01\"")
    }

    /// A limit order and a buffer that already held its body once.
    fn order() -> (PlaceOrderParams, Vec<u8>) {
        let params = limit_order();
        let mut out = Vec::new();
        encode_place_order(&params, &mut out).expect("valid order");
        assert!(
            is_place_order_body(&out),
            "{}",
            String::from_utf8_lossy(&out)
        );
        (params, out)
    }

    #[library_benchmark]
    #[bench::limit(order())]
    fn encode_place_order_body(
        (params, mut out): (PlaceOrderParams, Vec<u8>),
    ) -> (PlaceOrderParams, Vec<u8>) {
        encode_place_order(black_box(&params), &mut out).expect("valid order");
        assert!(is_place_order_body(&out), "not a PlaceOrder body");
        black_box((params, out))
    }

    /// The order id of `place_order_success.json`.
    const ORDER_ID: &str = "26110700000001";

    /// A reply reader that has read the `Ok` `PlaceOrder` reply once (its order id, else the setup fails), and that
    /// reply.
    fn place_reply() -> (ReplyReader, Vec<u8>) {
        let body = serde_json::to_vec(&fixture("place_order_success.json")).expect("reply");
        let reader = ReplyReader::default();
        assert_eq!(classify_ok(&reader, &body).expect("an order id"), ORDER_ID);
        (reader, body)
    }

    #[library_benchmark]
    #[bench::ok(place_reply())]
    fn classify_place_order_reply(
        (reader, body): (ReplyReader, Vec<u8>),
    ) -> (String, ReplyReader, Vec<u8>) {
        let id = classify_ok(&reader, black_box(&body)).expect("an order id");
        assert!(id == ORDER_ID, "another order id");
        black_box((id, reader, body))
    }

    /// A client whose transport answers the `Ok` `PlaceOrder` reply, after one whole `place_order` (its order id, else
    /// the setup fails), and a limit order.
    fn order_call() -> (OrderCall, PlaceOrderParams) {
        let reply = serde_json::to_vec(&fixture("place_order_success.json")).expect("reply");
        let call = OrderCall::new(reply).expect("client");
        assert_eq!(call.place(limit_order()).expect("an order id"), ORDER_ID);
        (call, limit_order())
    }

    // `place_order` end to end except the network: everything `encode_place_order_body` and
    // `classify_place_order_reply` measure, plus the engine, the rate limiter, the headers and token, the transport
    // hand-off, the acknowledgement and the drops.
    #[library_benchmark]
    #[bench::limit(order_call())]
    fn place_order_call((call, params): (OrderCall, PlaceOrderParams)) -> (String, OrderCall) {
        let id = call.place(black_box(params)).expect("an order id");
        assert!(id == ORDER_ID, "another order id");
        black_box((id, call))
    }

    /// A reader that has read one touchline frame into `messages()` (popped, else the setup fails), and that frame.
    fn reader() -> (ReaderFrame, Bytes) {
        let mut reader = ReaderFrame::new().expect("stream");
        let frame = frame("tf");
        let message = reader.frame(frame.clone()).expect("delivered");
        assert!(touchline_feed(&message), "tf decoded as {message:?}");
        (reader, frame)
    }

    // The reader's whole per-frame work on a touchline feed (decode, the snapshot merge, the engine lock, the chain
    // checks, the sink) and the `messages()` taker's pop.
    #[library_benchmark]
    #[bench::touchline_feed(reader())]
    fn reader_frame((mut reader, frame): (ReaderFrame, Bytes)) -> (StreamMessage, ReaderFrame) {
        let message = reader.frame(black_box(frame)).expect("delivered");
        assert!(touchline_feed(&message), "decoded as {message:?}");
        black_box((message, reader))
    }

    library_benchmark_group!(
        name = latency,
        benchmarks = [
            decode,
            hand_off_one,
            encode_place_order_body,
            classify_place_order_reply,
            place_order_call,
            reader_frame
        ]
    );

    main!(library_benchmark_groups = latency);

    pub(crate) fn run() {
        main();
    }
}

#[cfg(tradesmart_bench)]
fn main() {
    benches::run();
}
