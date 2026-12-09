//! Failure drills: arm one with [`OfflineBroker::fail_next`](super::OfflineBroker::fail_next); it fires once, on the
//! next call of that endpoint.

use std::time::Duration;

/// One armed failure of the offline broker's REST side (contract §16, "REST drills"). Drills queue up per endpoint
/// and each fires once, on the next request of that endpoint: one drill fails one attempt, not one call. The SDK
/// retries a read after a timeout, a reset, a 429 or a 5xx (the broker's configuration keeps the production retry
/// count, 2, with a 1 ms back-off), so with one drill armed that read succeeds on its next attempt. To see the error,
/// arm one drill per attempt (`max_retries + 1`) or set [`max_retries`](crate::ClientConfig::max_retries) to 0.
/// Orders are never retried. Only [`Drill::TimeoutAfterSend`] makes a test wait, for the client's read timeout.
///
/// What each drill produces in the client (a read: once every attempt has failed):
///
/// | Drill | Over loopback ([`client`](super::OfflineBroker::client)) | In memory ([`memory_client`](super::OfflineBroker::memory_client)) |
/// |---|---|---|
/// | [`Reject`](Drill::Reject) | `Not_Ok`: an order gets `Error::OrderRejected`, a read `Error::Api` | the same |
/// | [`TimeoutAfterSend`](Drill::TimeoutAfterSend) | the call takes effect, then no answer: an order gets `Error::OrderStatusUnknown` once the read timeout passes, a read `Error::RequestTimeout` | the same, at once |
/// | [`ConnectError`](Drill::ConnectError) | the connection is reset once the request head arrives: nothing takes effect or is recorded, but the SDK has written the request, so a read gets `Error::Network` and an order `Error::OrderStatusUnknown` | nothing is sent: `Error::Network`, an order too |
/// | [`RateLimit`](Drill::RateLimit) | HTTP 429 with a JSON `Not_Ok` (assumed shape): `Error::RateLimit`, with `retry_after` when given | the same |
/// | [`ServerError`](Drill::ServerError) | the status with an HTML gateway page: an order gets `Error::OrderStatusUnknown`, a read `Error::Server`; with `json` a JSON `Not_Ok`: an order gets `Error::OrderRejected` | the same |
/// | [`BadBody`](Drill::BadBody) | HTTP 200 with a body that is not JSON: a read gets `Error::ResponseParse`, an order `Error::OrderStatusUnknown` | the same |
/// | [`SessionExpired`](Drill::SessionExpired) | HTTP 401 `Not_Ok` "Session Expired": `Error::Authentication` | the same |
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Drill {
    /// The server answers `Not_Ok` with this message as `emsg` (an empty one: "Rejected by OfflineBroker").
    Reject(String),
    /// The call takes effect (an order IS placed), then no answer comes: the request waits until the client's read
    /// timeout ends it (or the broker closes). Set a short [`read_timeout`](crate::ClientConfig::read_timeout), such as
    /// 200 ms, in the configuration of a test that uses it: the default waits 10 s.
    TimeoutAfterSend,
    /// The connection fails before the request takes effect: nothing is executed or recorded.
    ConnectError,
    /// HTTP 429 with a JSON `Not_Ok` body (assumed shape) and, when given, a `Retry-After` header of that many whole
    /// seconds, rounded up.
    RateLimit(Option<Duration>),
    /// An HTTP server error with this status (500 to 599; `fail_next` refuses another): by default a non-JSON HTML
    /// gateway page, as a real 5xx normally is; with `json` a JSON `Not_Ok` body instead (assumed shape).
    ServerError {
        /// The HTTP status, 500 to 599.
        status: u16,
        /// A JSON `Not_Ok` body instead of an HTML page.
        json: bool,
    },
    /// HTTP 200 with a body that is not JSON.
    BadBody,
    /// HTTP 401 with the documented `Not_Ok` "Session Expired :  Invalid Session Key".
    SessionExpired,
}
