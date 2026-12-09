//! The HTTP transport: the seam between the client's sans-IO core and the connection pool. It adds
//! the `User-Agent`, checks every header before anything is sent ("build before send", contract §5.2), sends once
//! through the pool and maps a failure to a [`TransportFailure`] ([`super::failure`]).
//!
//! Limits (contract §3.3; Python 2.3.0's response limits), all per attempt:
//!
//! | Limit | Value | On a read | On a state-changing call |
//! |---|---|---|---|
//! | pool wait | read timeout (reads), connect timeout (state-changing) | `pool_timeout`, nothing sent | `pool_timeout`, nothing sent |
//! | connect (DNS, TCP, proxy tunnel, TLS, HTTP/1.1 handshake) | connect timeout | `connect_timeout` | `connect_timeout` |
//! | each wait after the hand-off (the head, which covers writing the request; each body part) | read timeout | `read_timeout` | unknown outcome |
//! | head and body together, from the hand-off | 6 × read timeout | `read_timeout` | unknown outcome |
//! | body | 32 MiB (declared or read; never read past it) | network error, never retried | unknown outcome |
//!
//! The script-master download ([`download_once`]) has its own: 256 MiB and 5 minutes, as Python 2.3.0.
//!
//! No `Accept-Encoding` is sent (no compression: nothing is decoded), and no other header beyond the caller's and the
//! `User-Agent`; hyper adds `Host` and `Content-Length`. `TCP_NODELAY` is set by the connector.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::future::BoxFuture;
use http::HeaderMap;
use http::header::{HeaderValue, USER_AGENT};
use http_body_util::Full;

use super::connect::Connect;
use super::failure::TransportFailure;
use super::pool::{Pool, PoolSettings, ResponseLimits, SendOptions};
use crate::config::ClientConfig;

/// The longest REST response body read (32 MiB, Python 2.3.0): a longer one is abandoned unread.
pub(crate) const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
/// A REST response (head and body) must finish within this many read timeouts of the hand-off (Python 2.3.0).
pub(crate) const DEADLINE_FACTOR: u32 = 6;
/// The longest script-master download read (256 MiB, Python 2.3.0).
pub(crate) const MAX_SCRIPT_MASTER_BYTES: usize = 256 * 1024 * 1024;
/// One script-master download, head and body, must finish within this (5 minutes, Python 2.3.0).
pub(crate) const SCRIPT_MASTER_DEADLINE: Duration = Duration::from_secs(300);

/// The SDK's own `User-Agent` token (contract §3.1): `tradesmart-rust/<version>`.
const SDK_USER_AGENT: &str = concat!("tradesmart-rust/", env!("CARGO_PKG_VERSION"));

/// One REST request, built in full before it is sent: the URL (`{base}/{Endpoint}`), the headers (`Authorization`,
/// `Content-Type`, ...; the transport adds the `User-Agent`) and the body bytes (`jData=...`).
pub(crate) struct PreparedRequest {
    /// The absolute `http` or `https` URL.
    pub(crate) url: http::Uri,
    /// The headers, each value printable ASCII (checked again before sending).
    pub(crate) headers: HeaderMap,
    /// The body.
    pub(crate) body: Bytes,
}

/// A whole response: the status, the headers as received and the body read to its end.
#[derive(Debug)]
pub(crate) struct RawResponse {
    /// The HTTP status (a 3xx too: redirects are never followed).
    pub(crate) status: u16,
    /// The headers as received.
    pub(crate) headers: HeaderMap,
    /// The body.
    pub(crate) body: Bytes,
}

/// Sends one prepared request: the seam between the client and the network (tests put an in-memory transport
/// here). Never sends a request twice, never follows a redirect.
pub(crate) trait Transport: Send + Sync + 'static {
    /// Sends `req` once and reads the whole response. On failure, [`TransportFailure::phase`] tells whether it may
    /// have been sent. Dropping the future after `opts.on_handed_off` ran leaves the outcome unknown.
    fn send(
        &self,
        req: PreparedRequest,
        opts: SendOptions,
    ) -> BoxFuture<'_, Result<RawResponse, TransportFailure>>;

    /// Closes every connection; later sends fail as a closed client (nothing sent). Idempotent.
    fn close(&self);
}

/// The transport over the SDK's own pool (one per client).
pub(crate) struct HttpTransport {
    pool: Pool,
    user_agent: HeaderValue,
}

impl HttpTransport {
    /// The transport of a validated configuration over `connector` (the real one: [`super::TcpTlsConnect`] with
    /// the environment's proxy).
    pub(crate) fn new(config: &ClientConfig, connector: Arc<dyn Connect>) -> Self {
        Self::with_max_body(config, connector, MAX_RESPONSE_BYTES)
    }

    /// The same with another body cap (tests lower it).
    pub(crate) fn with_max_body(
        config: &ClientConfig,
        connector: Arc<dyn Connect>,
        max_body: usize,
    ) -> Self {
        let settings = PoolSettings {
            max_connections: config.max_connections,
            max_idle: config.max_keepalive_connections,
            idle_timeout: config.keepalive_expiry,
            connect_timeout: config.connect_timeout,
            limits: ResponseLimits {
                read_timeout: config.read_timeout,
                deadline: config.read_timeout.saturating_mul(DEADLINE_FACTOR),
                max_body,
            },
        };
        Self {
            pool: Pool::new(settings, connector),
            user_agent: user_agent_header(&config.user_agent),
        }
    }
}

impl Transport for HttpTransport {
    fn send(
        &self,
        req: PreparedRequest,
        opts: SendOptions,
    ) -> BoxFuture<'_, Result<RawResponse, TransportFailure>> {
        Box::pin(async move {
            let request = build(http::Method::POST, req, &self.user_agent)?;
            let response = self
                .pool
                .send(request, opts)
                .await
                .map_err(|f| TransportFailure::from_send(&f))?;
            Ok(raw(response))
        })
    }

    fn close(&self) {
        self.pool.close();
    }
}

/// The `User-Agent` sent on REST, the WebSocket handshake and the script-master downloads (contract §3.1, Python's
/// `header_user_agent`; the SDK's only builder of it): the configured value as is when it holds the
/// SDK token, else the configured value with the token after a space (stripped), so a configured value is a prefix.
/// The configuration is checked to be printable ASCII; should it not be, the SDK token alone is sent.
pub(crate) fn user_agent_header(configured: &str) -> HeaderValue {
    let text = if configured.contains(SDK_USER_AGENT) {
        configured.to_owned()
    } else {
        format!("{configured} {SDK_USER_AGENT}").trim().to_owned()
    };
    HeaderValue::from_str(&text).unwrap_or(HeaderValue::from_static(SDK_USER_AGENT))
}

/// Why `headers` cannot be sent (a value that is not printable ASCII or tab), or `None`. The reason names no value.
fn header_problem(headers: &HeaderMap) -> Option<&'static str> {
    headers
        .values()
        .any(|v| {
            v.as_bytes()
                .iter()
                .any(|&b| b != b'\t' && !(0x20..=0x7e).contains(&b))
        })
        .then_some("a header value is not printable ASCII")
}

/// The request hyper gets: `method`, the URL, the caller's headers checked, the `User-Agent` set.
fn build(
    method: http::Method,
    req: PreparedRequest,
    user_agent: &HeaderValue,
) -> Result<http::Request<Full<Bytes>>, TransportFailure> {
    if let Some(reason) = header_problem(&req.headers) {
        return Err(TransportFailure::build(reason));
    }
    let mut request = http::Request::new(Full::new(req.body));
    *request.method_mut() = method;
    *request.uri_mut() = req.url;
    *request.headers_mut() = req.headers;
    request.headers_mut().insert(USER_AGENT, user_agent.clone());
    Ok(request)
}

fn raw(response: http::Response<Bytes>) -> RawResponse {
    let (parts, body) = response.into_parts();
    RawResponse {
        status: parts.status.as_u16(),
        headers: parts.headers,
        body,
    }
}

/// One script-master download (contract §8.1): a single `GET` of `url` with `headers` (the conditional header) and
/// the `User-Agent`, on a new connection closed afterwards, never retried and never redirected (a 3xx comes back as
/// the response). The connect timeout bounds the connect, the read timeout each wait, and the whole download is
/// capped at [`MAX_SCRIPT_MASTER_BYTES`] within [`SCRIPT_MASTER_DEADLINE`]. A URL that is not absolute `http(s)` is a
/// build failure (nothing sent).
pub(crate) async fn download_once(
    config: &ClientConfig,
    connector: Arc<dyn Connect>,
    url: &str,
    headers: HeaderMap,
) -> Result<RawResponse, TransportFailure> {
    let url: http::Uri = url
        .parse()
        .map_err(|_| TransportFailure::build("invalid URL"))?;
    if !matches!(url.scheme_str(), Some("http" | "https")) || url.host().is_none() {
        return Err(TransportFailure::build("invalid URL"));
    }
    let settings = PoolSettings {
        max_connections: 1,
        max_idle: 0,
        idle_timeout: config.keepalive_expiry,
        connect_timeout: config.connect_timeout,
        limits: ResponseLimits {
            read_timeout: config.read_timeout,
            deadline: SCRIPT_MASTER_DEADLINE,
            max_body: MAX_SCRIPT_MASTER_BYTES,
        },
    };
    let pool = Pool::new(settings, connector);
    let req = PreparedRequest {
        url,
        headers,
        body: Bytes::new(),
    };
    let request = build(
        http::Method::GET,
        req,
        &user_agent_header(&config.user_agent),
    )?;
    let opts = SendOptions {
        state_changing: false,
        on_handed_off: None,
    };
    let result = pool.send(request, opts).await;
    pool.close();
    result.map(raw).map_err(|f| TransportFailure::from_send(&f))
}
