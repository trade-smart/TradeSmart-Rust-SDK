//! The benchmark seam: the latency paths on their own, for `benches/` only. Compiled only with
//! `--cfg tradesmart_bench` (set by `scripts/bench-check.sh` through `RUSTFLAGS`), so it is never part of a user's
//! build or of the public API file. Not a stable interface.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use bytes::Bytes;
use futures_core::Stream;
use futures_util::future::BoxFuture;
use http::HeaderMap;

use crate::client::engine::classified_reply;
use crate::client::hot_path::{place_order_ack, place_order_payload};
use crate::client::{AsyncTradeSmart, ClientOptions, PlaceOrderParams};
use crate::core::classify::Expect;
use crate::core::fields::UnknownShapes;
use crate::core::jdata::encode_jdata;
use crate::env::ProcessEnv;
use crate::error::Error;
use crate::models::support::ParseContext;
use crate::net::failure::TransportFailure;
use crate::net::pool::SendOptions;
use crate::net::transport::{PreparedRequest, RawResponse, Transport};
use crate::stream::{AsyncTradeSmartStream, MessageStream, StreamMessage, StreamOptions};

/// The client id the order benchmarks send (synthetic).
pub const CLIENT_ID: &str = "BENCH01";

/// What the stream reader keeps between frames: its parse context.
#[derive(Default)]
pub struct FrameDecoder(ParseContext);

/// Decodes one inbound frame as the stream reader does (`frame` is shared, as the reader's frames are; the decoder
/// gets its own handle of it). A frame that fails its model comes back as [`StreamMessage::Unknown`].
pub fn decode_frame(decoder: &mut FrameDecoder, frame: &Bytes) -> StreamMessage {
    match crate::stream::message_gen::decode_frame(frame.clone(), &mut decoder.0) {
        Ok(message) => message,
        Err(failure) => failure.message,
    }
}

/// Validates `params` and encodes the `PlaceOrder` request body (`jData=...`) into `out`, reused between calls: what
/// `place_order` does before it hands the request to the transport (no algo id configured).
///
/// # Errors
///
/// `Error::RequestValidation` for invalid parameters.
pub fn encode_place_order(params: &PlaceOrderParams, out: &mut Vec<u8>) -> Result<(), Error> {
    let payload = place_order_payload(CLIENT_ID, None, params)?;
    encode_jdata(&payload, out)
}

/// What a client keeps for reading replies: its registry of unknown timestamp shapes; and the reply's headers.
#[derive(Default)]
pub struct ReplyReader {
    shapes: Arc<UnknownShapes>,
    headers: HeaderMap,
}

/// Classifies a `PlaceOrder` reply with HTTP status 200 and reads the order id from it, as `place_order` does with
/// the body the transport returned (the engine's own classification and reply, then the acknowledgement).
///
/// # Errors
///
/// Every error the classification or the acknowledgement gives (`Error::OrderStatusUnknown` for an unreadable
/// success).
pub fn classify_ok(reader: &ReplyReader, body: &[u8]) -> Result<String, Error> {
    // `place_order`'s call: `PlaceOrder`, state-changing, an object, never the empty signal.
    let reply = classified_reply(
        "PlaceOrder",
        200,
        &reader.headers,
        body,
        true,
        Expect::Object,
        false,
    )?;
    place_order_ack(&reply, Arc::clone(&reader.shapes))
}

/// A transport that answers every request at once with HTTP 200 and one fixed body, as a warm connection would,
/// without a network.
struct FixedReply {
    body: Bytes,
}

impl Transport for FixedReply {
    fn send(
        &self,
        req: PreparedRequest,
        mut opts: SendOptions,
    ) -> BoxFuture<'_, Result<RawResponse, TransportFailure>> {
        Box::pin(async move {
            drop(req);
            if let Some(hook) = opts.on_handed_off.take() {
                hook();
            }
            Ok(RawResponse {
                status: 200,
                headers: HeaderMap::new(),
                body: self.body.clone(),
            })
        })
    }

    fn close(&self) {}
}

/// `place_order`'s whole call on a client over an in-memory transport that answers with one fixed reply, on a
/// current-thread runtime: the closed and token checks, validation, the payload and body, the rate limiter, the
/// headers, the transport hand-off, the classification, the acknowledgement and the outcome line (filtered out).
pub struct OrderCall {
    runtime: tokio::runtime::Runtime,
    client: AsyncTradeSmart,
}

impl OrderCall {
    /// A client of [`CLIENT_ID`] with a synthetic token whose every request is answered with `reply`.
    ///
    /// # Errors
    ///
    /// `Error::Configuration` when the runtime or the client cannot be built.
    pub fn new(reply: Vec<u8>) -> Result<Self, Error> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .map_err(|_| Error::configuration("the benchmark runtime could not be built"))?;
        let transport = Arc::new(FixedReply {
            body: Bytes::from(reply),
        });
        let options = ClientOptions::default().access_token("bench-token");
        let client =
            AsyncTradeSmart::with_deps(CLIENT_ID, options, transport, Arc::new(ProcessEnv))?;
        Ok(Self { runtime, client })
    }

    /// One `place_order` of `params`, to its order id.
    ///
    /// # Errors
    ///
    /// Every error `place_order` gives.
    pub fn place(&self, params: PlaceOrderParams) -> Result<String, Error> {
        self.runtime.block_on(self.client.place_order(params))
    }
}

/// The stream reader's work on one frame of the current connection (decode, the snapshot, the engine lock, the
/// chain checks, the sink) and the `messages()` taker's pop of the message it delivered; no connection, no task.
pub struct ReaderFrame {
    stream: AsyncTradeSmartStream,
    messages: MessageStream,
    _writer: tokio::sync::mpsc::UnboundedReceiver<tokio_tungstenite::tungstenite::Message>,
}

impl ReaderFrame {
    /// A stream that was never started, with a `messages()` taker and connection 1 made current.
    ///
    /// # Errors
    ///
    /// Every error `AsyncTradeSmartStream::new` gives.
    pub fn new() -> Result<Self, Error> {
        let options = StreamOptions::default().access_token("bench-token");
        let stream = AsyncTradeSmartStream::new(CLIENT_ID, options)?;
        let messages = stream.messages();
        let writer = stream.bench_engine().bench_attach(1);
        Ok(Self {
            stream,
            messages,
            _writer: writer,
        })
    }

    /// Reads `frame` as the reader does and pops the message it delivered (`None` when none reached `messages()`).
    pub fn frame(&mut self, frame: Bytes) -> Option<StreamMessage> {
        self.stream.bench_engine().bench_frame(1, frame);
        let mut cx = Context::from_waker(Waker::noop());
        match Pin::new(&mut self.messages).poll_next(&mut cx) {
            Poll::Ready(Some(Ok(message))) => Some(message),
            _ => None,
        }
    }
}

/// A stream's delivery with handlers that take the message and finish at once: the reader → dispatcher → handler
/// hand-off of one message, without tokio's task switch.
pub struct HandOff(crate::stream::HandOff);

impl HandOff {
    /// `on_touchline` only, or (with `on_message`) `on_message` and `on_touchline`, so each message is copied once
    /// per handler call.
    #[must_use]
    pub fn new(on_message: bool) -> Self {
        let mut options = StreamOptions::default().on_touchline(|msg: StreamMessage| async move {
            drop(std::hint::black_box(msg));
        });
        if on_message {
            options = options.on_message(|msg: StreamMessage| async move {
                drop(std::hint::black_box(msg));
            });
        }
        Self(crate::stream::HandOff::new(options.handlers))
    }

    /// Hands `msg` to the handlers; `false` when it did not reach them in one step.
    pub fn hand_off_one(&self, msg: StreamMessage) -> bool {
        self.0.hand_off_one(msg)
    }
}
