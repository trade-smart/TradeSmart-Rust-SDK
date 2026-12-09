//! The in-memory REST transport of [`OfflineBroker::memory_client`](super::OfflineBroker::memory_client): the broker's
//! routes answered in the process, through the client's own transport seam, with no socket.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use futures_util::future::BoxFuture;
use http::{HeaderMap, HeaderValue};

use super::rest::{Action, REST_PATH, Reply, handle};
use super::state::State;
use crate::client::utc_now;
use crate::net::failure::TransportFailure;
use crate::net::pool::{Phase, SendErrorSource, SendFailure, SendOptions};
use crate::net::transport::{PreparedRequest, RawResponse, Transport};

/// The broker's REST side as a client transport.
pub(crate) struct MemoryRest {
    state: Arc<State>,
    closed: AtomicBool,
}

impl MemoryRest {
    pub(crate) fn new(state: Arc<State>) -> Self {
        Self {
            state,
            closed: AtomicBool::new(false),
        }
    }
}

/// A failed send in `phase` with `error`.
fn failure(phase: Phase, error: SendErrorSource) -> TransportFailure {
    TransportFailure::from_send(&SendFailure { phase, error })
}

/// A reply as the client's transport returns it.
fn response(reply: Reply) -> RawResponse {
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static(reply.content_type),
    );
    if let Some(after) = reply
        .retry_after
        .and_then(|a| HeaderValue::from_str(&a).ok())
    {
        headers.insert(http::header::RETRY_AFTER, after);
    }
    RawResponse {
        status: reply.status,
        headers,
        body: Bytes::from(reply.body),
    }
}

impl Transport for MemoryRest {
    fn send(
        &self,
        req: PreparedRequest,
        mut opts: SendOptions,
    ) -> BoxFuture<'_, Result<RawResponse, TransportFailure>> {
        Box::pin(async move {
            // This client closed, or the broker that built it.
            if self.closed.load(Ordering::SeqCst) || self.state.closed.load(Ordering::SeqCst) {
                return Err(failure(Phase::PoolWait, SendErrorSource::Closed));
            }
            let path = req.url.path().to_owned();
            let Some(endpoint) = path
                .strip_prefix(REST_PATH)
                .and_then(|p| p.strip_prefix('/'))
            else {
                return Ok(response(Reply::plain(404, "Not Found")));
            };
            // Nothing is sent: a definite connect failure, as Python's in-memory reference has it.
            if self.state.lock().take_connect_error(endpoint) {
                let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
                return Err(failure(Phase::Connect, SendErrorSource::Io(refused)));
            }
            if let Some(hand_off) = opts.on_handed_off.take() {
                hand_off();
            }
            let reply = handle(&self.state, endpoint, &req.body, utc_now());
            match reply.action {
                Action::Answer => Ok(response(reply)),
                // The call took effect; the client gets its read timeout at once.
                Action::Hold => Err(failure(Phase::AfterHandOff, SendErrorSource::ReadTimeout)),
                Action::Cut => {
                    let reset = io::Error::from(io::ErrorKind::ConnectionReset);
                    Err(failure(Phase::AfterHandOff, SendErrorSource::Io(reset)))
                }
            }
        })
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}
