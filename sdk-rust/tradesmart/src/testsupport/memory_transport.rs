//! An in-memory [`Transport`] for the client tests: scripted replies, every request recorded, and a hook that runs
//! when a request is handed off (where the real pool hands it to hyper).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use futures_util::future::BoxFuture;
use http::{HeaderMap, HeaderValue};
use tokio::sync::Notify;

use crate::core::retry::FailureKind;
use crate::net::failure::TransportFailure;
use crate::net::pool::{Phase, SendErrorSource, SendFailure, SendOptions};
use crate::net::transport::{PreparedRequest, RawResponse, Transport};

/// One scripted answer.
#[derive(Debug, Clone)]
pub(crate) enum MemReply {
    /// A whole response (handed off first).
    Response {
        status: u16,
        body: Bytes,
        retry_after: Option<String>,
    },
    /// A failed attempt; handed off first when the failure is after the hand-off.
    Failure(TransportFailure),
    /// Handed off, then the SDK's own read timeout (as the pool reports it).
    SdkReadTimeout,
    /// Handed off, then [`MemoryTransport::interrupted`] fires and no answer ever comes (the caller drops the call).
    Interrupt,
    /// Handed off, then no answer ever comes.
    Hold,
}

impl MemReply {
    /// HTTP 200 with `body`.
    pub(crate) fn ok(body: &str) -> Self {
        Self::status(200, body)
    }

    /// HTTP `status` with `body`.
    pub(crate) fn status(status: u16, body: &str) -> Self {
        Self::Response {
            status,
            body: Bytes::copy_from_slice(body.as_bytes()),
            retry_after: None,
        }
    }

    /// The reply for a `transport_failures.json` failure name. `hook_exception` and `hook_sdk_error` (a caller's own
    /// hook, which a Rust client does not have) stand in as the failure table's last row: an unmappable failure after
    /// the hand-off.
    pub(crate) fn failure(name: &str) -> Self {
        use FailureKind as K;
        use Phase as P;
        let (kind, phase) = match name {
            "connect_error" => (K::ConnectError, P::Connect),
            "connect_timeout" => (K::ConnectTimeout, P::Connect),
            "pool_timeout" => (K::PoolTimeout, P::PoolWait),
            "read_timeout" => (K::ReadTimeout, P::AfterHandOff),
            "write_timeout" => (K::WriteTimeout, P::AfterHandOff),
            "connection_reset" => (K::ConnectionReset, P::AfterHandOff),
            "remote_protocol_error" => (K::RemoteProtocolError, P::AfterHandOff),
            "decoding_error" => (K::DecodingError, P::AfterHandOff),
            "hook_exception" | "hook_sdk_error" => (K::Network, P::AfterHandOff),
            "keyboard_interrupt" => return Self::Interrupt,
            other => panic!("no failure is named {other:?}"),
        };
        Self::Failure(TransportFailure::new(kind, phase))
    }
}

/// One request as the transport received it.
#[derive(Debug, Clone)]
pub(crate) struct Recorded {
    /// The URL.
    pub(crate) url: String,
    /// The headers.
    pub(crate) headers: HeaderMap,
    /// The body as text.
    pub(crate) body: String,
}

impl Recorded {
    /// The `Authorization` header as text, if sent.
    pub(crate) fn authorization(&self) -> Option<String> {
        self.headers
            .get(http::header::AUTHORIZATION)
            .map(|v| v.to_str().unwrap().to_owned())
    }
}

type Hook = Box<dyn FnMut() + Send>;

/// The in-memory transport.
#[derive(Default)]
pub(crate) struct MemoryTransport {
    replies: Mutex<VecDeque<MemReply>>,
    fallback: Mutex<Option<MemReply>>,
    requests: Mutex<Vec<Recorded>>,
    hook: Mutex<Option<Hook>>,
    interrupted: Notify,
    closed: AtomicBool,
}

impl MemoryTransport {
    /// An empty transport: every send needs a scripted reply (or a fallback).
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Adds replies, answered in order.
    pub(crate) fn script(&self, replies: impl IntoIterator<Item = MemReply>) {
        self.replies.lock().unwrap().extend(replies);
    }

    /// The reply given once the script is used up.
    pub(crate) fn set_fallback(&self, reply: MemReply) {
        *self.fallback.lock().unwrap() = Some(reply);
    }

    /// Runs `hook` each time a request is handed off (after the engine's own hand-off hook).
    pub(crate) fn on_hand_off(&self, hook: impl FnMut() + Send + 'static) {
        *self.hook.lock().unwrap() = Some(Box::new(hook));
    }

    /// Every request received, in order.
    pub(crate) fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }

    /// How many requests reached the transport.
    pub(crate) fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    /// Forgets the requests received so far.
    pub(crate) fn reset(&self) {
        self.requests.lock().unwrap().clear();
    }

    /// Completes once a [`MemReply::Interrupt`] was handed off.
    pub(crate) async fn interrupted(&self) {
        self.interrupted.notified().await;
    }

    /// Whether [`Transport::close`] was called.
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn next_reply(&self) -> MemReply {
        if let Some(reply) = self.replies.lock().unwrap().pop_front() {
            return reply;
        }
        self.fallback
            .lock()
            .unwrap()
            .clone()
            .expect("the memory transport has no reply scripted")
    }

    fn hand_off(&self, opts: &mut SendOptions) {
        if let Some(hook) = opts.on_handed_off.take() {
            hook();
        }
        if let Some(hook) = self.hook.lock().unwrap().as_mut() {
            hook();
        }
    }
}

impl Transport for MemoryTransport {
    fn send(
        &self,
        req: PreparedRequest,
        mut opts: SendOptions,
    ) -> BoxFuture<'_, Result<RawResponse, TransportFailure>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push(Recorded {
                url: req.url.to_string(),
                headers: req.headers,
                body: String::from_utf8(req.body.to_vec()).unwrap(),
            });
            if self.is_closed() {
                return Err(TransportFailure::from_send(&SendFailure {
                    phase: Phase::PoolWait,
                    error: SendErrorSource::Closed,
                }));
            }
            match self.next_reply() {
                MemReply::Response {
                    status,
                    body,
                    retry_after,
                } => {
                    self.hand_off(&mut opts);
                    let mut headers = HeaderMap::new();
                    if let Some(after) = retry_after {
                        headers.insert(
                            http::header::RETRY_AFTER,
                            HeaderValue::from_str(&after).unwrap(),
                        );
                    }
                    Ok(RawResponse {
                        status,
                        headers,
                        body,
                    })
                }
                MemReply::Failure(failure) => {
                    if failure.sent() {
                        self.hand_off(&mut opts);
                    }
                    Err(failure)
                }
                MemReply::SdkReadTimeout => {
                    self.hand_off(&mut opts);
                    Err(TransportFailure::from_send(&SendFailure {
                        phase: Phase::AfterHandOff,
                        error: SendErrorSource::ReadTimeout,
                    }))
                }
                MemReply::Interrupt => {
                    self.hand_off(&mut opts);
                    self.interrupted.notify_one();
                    std::future::pending().await
                }
                MemReply::Hold => {
                    self.hand_off(&mut opts);
                    std::future::pending().await
                }
            }
        })
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}
