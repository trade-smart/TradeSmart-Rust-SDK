//! Opening the stream's WebSocket connections: the [`Dial`] seam between the stream engine and the network. The
//! SDK's own is [`NetDial`] (a byte stream from the SDK's own [`Connect`], then the WebSocket handshake); the tests
//! dial an in-memory duplex stream through the same handshake ([`DuplexDial`]), so the timing tests run in virtual
//! time.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use http::HeaderMap;
use http::uri::{Authority, Uri};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use super::proto::MAX_MESSAGE_SIZE;
use crate::error::Error;
use crate::net::connect::{BoxedIo, Connect};

/// One open WebSocket connection of the stream.
pub(crate) type WsConn = WebSocketStream<BoxedIo>;

/// Opens one WebSocket connection to `url` with the extra handshake `headers` (the `User-Agent`). A failure is
/// `Error::Network` (`WebSocket connection failed: <kind>`), naming only its kind, never a URL, header or server
/// text. The caller bounds the whole call by the open timeout.
pub(crate) trait Dial: Send + Sync {
    /// Opens and upgrades one connection.
    fn dial<'a>(&'a self, url: &'a str, headers: HeaderMap)
    -> BoxFuture<'a, Result<WsConn, Error>>;
}

/// The SDK's own dialer: a TCP (and, for `wss://`, TLS) connection from a [`Connect`] (the SDK's
/// `TcpTlsConnect`, with `TCP_NODELAY`; behind a proxy, the tunnelling connector of the transport), then the
/// WebSocket handshake with [`ws_config`]: no compression (the handshake offers no extension), the message and frame
/// limits of [`MAX_MESSAGE_SIZE`].
pub(crate) struct NetDial {
    connector: Arc<dyn Connect>,
}

impl NetDial {
    /// A dialer opening its connections through `connector`.
    pub(crate) fn new(connector: Arc<dyn Connect>) -> Self {
        Self { connector }
    }
}

impl Dial for NetDial {
    fn dial<'a>(
        &'a self,
        url: &'a str,
        headers: HeaderMap,
    ) -> BoxFuture<'a, Result<WsConn, Error>> {
        Box::pin(async move {
            let (authority, tls) = target(url)?;
            let io = self
                .connector
                .connect(&authority, tls)
                .await
                .map_err(|_| failed("connection error"))?;
            upgrade(io, url, headers).await
        })
    }
}

/// The WebSocket settings of every stream connection: the message and frame limits (no compression: tungstenite
/// offers none).
pub(crate) fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_SIZE))
        .max_frame_size(Some(MAX_MESSAGE_SIZE))
}

/// The host and port of a `ws://` or `wss://` URL, and whether it uses TLS.
fn target(url: &str) -> Result<(Authority, bool), Error> {
    let uri: Uri = url.parse().map_err(|_| failed("invalid URL"))?;
    let tls = match uri.scheme_str() {
        Some(s) if s.eq_ignore_ascii_case("wss") => true,
        Some(s) if s.eq_ignore_ascii_case("ws") => false,
        _ => return Err(failed("invalid URL")),
    };
    let authority = uri
        .authority()
        .cloned()
        .ok_or_else(|| failed("invalid URL"))?;
    Ok((authority, tls))
}

/// The WebSocket handshake over an open byte stream: the request for `url` with `headers` added, the stream's
/// [`ws_config`].
pub(crate) async fn upgrade(io: BoxedIo, url: &str, headers: HeaderMap) -> Result<WsConn, Error> {
    let mut request = url
        .into_client_request()
        .map_err(|_| failed("invalid URL"))?;
    for (name, value) in &headers {
        request.headers_mut().insert(name, value.clone());
    }
    match tokio_tungstenite::client_async_with_config(request, io, Some(ws_config())).await {
        Ok((ws, _response)) => Ok(ws),
        Err(WsError::Http(response)) => {
            Err(failed(&format!("HTTP {}", response.status().as_u16())))
        }
        Err(WsError::Io(_)) => Err(failed("connection error")),
        Err(_) => Err(failed("handshake error")),
    }
}

/// The error of a failed open, naming its kind.
fn failed(kind: &str) -> Error {
    Error::network(&format!("WebSocket connection failed: {kind}"))
}

#[cfg(test)]
pub(crate) use duplex::DuplexDial;

/// An in-memory dialer for the tests (virtual time): each dial makes a `tokio::io::duplex` pair, hands the server
/// half to the test and runs the client handshake on the other half, exactly as [`NetDial`] does after connecting.
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
pub(crate) mod duplex {
    use std::io;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};

    use futures_util::future::BoxFuture;
    use http::HeaderMap;
    use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};
    use tokio::sync::mpsc;
    use tokio::time::Instant;

    use super::{Dial, WsConn, failed, upgrade};
    use crate::error::Error;
    use crate::net::connect::BoxedIo;

    /// The server side of one in-memory connection: the stream, and a switch that makes the client's writes fail.
    pub(crate) struct DuplexAccepted {
        pub(crate) io: DuplexStream,
        pub(crate) fail_client_writes: Arc<AtomicBool>,
    }

    /// The in-memory dialer; see the module comment.
    pub(crate) struct DuplexDial {
        servers: mpsc::UnboundedSender<DuplexAccepted>,
        refuse: Mutex<usize>,
        dials: Mutex<Vec<Instant>>,
    }

    impl DuplexDial {
        /// The dialer and the receiver of the server sides.
        pub(crate) fn new() -> (Self, mpsc::UnboundedReceiver<DuplexAccepted>) {
            let (servers, rx) = mpsc::unbounded_channel();
            let dial = Self {
                servers,
                refuse: Mutex::new(0),
                dials: Mutex::new(Vec::new()),
            };
            (dial, rx)
        }

        /// Refuses the next `n` dials (a connection error, no server side).
        pub(crate) fn refuse_next(&self, n: usize) {
            *self.refuse.lock().unwrap() = n;
        }

        /// When each dial started, refused ones included.
        pub(crate) fn dial_times(&self) -> Vec<Instant> {
            self.dials.lock().unwrap().clone()
        }
    }

    impl Dial for DuplexDial {
        fn dial<'a>(
            &'a self,
            url: &'a str,
            headers: HeaderMap,
        ) -> BoxFuture<'a, Result<WsConn, Error>> {
            Box::pin(async move {
                self.dials.lock().unwrap().push(Instant::now());
                let refused = {
                    let mut refuse = self.refuse.lock().unwrap();
                    let left = refuse.checked_sub(1);
                    *refuse = left.unwrap_or(0);
                    left.is_some()
                };
                if refused {
                    return Err(failed("connection error"));
                }
                let (client, server) = tokio::io::duplex(64 * 1024);
                let fail = Arc::new(AtomicBool::new(false));
                if self
                    .servers
                    .send(DuplexAccepted {
                        io: server,
                        fail_client_writes: fail.clone(),
                    })
                    .is_err()
                {
                    return Err(failed("connection error"));
                }
                let io: BoxedIo = Box::new(FailingIo {
                    inner: client,
                    fail,
                });
                upgrade(io, url, headers).await
            })
        }
    }

    /// A client stream whose writes fail (broken pipe) once its switch is on.
    struct FailingIo {
        inner: DuplexStream,
        fail: Arc<AtomicBool>,
    }

    impl AsyncRead for FailingIo {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for FailingIo {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            if self.fail.load(Ordering::SeqCst) {
                return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
            }
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            if self.fail.load(Ordering::SeqCst) {
                return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
            }
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;
    use crate::net::connect::TcpTlsConnect;
    use crate::testsupport::ws_server::LoopbackWsServer;

    #[test]
    fn the_target_is_the_authority_and_the_scheme() {
        let (a, tls) = target("wss://v2api.example.test/NorenWSAPI/").unwrap();
        assert_eq!(a.as_str(), "v2api.example.test");
        assert!(tls);
        let (a, tls) = target("ws://127.0.0.1:9000/x").unwrap();
        assert_eq!(a.as_str(), "127.0.0.1:9000");
        assert!(!tls);
        for bad in ["http://h/", "h:1", "", "ws:///x"] {
            let err = target(bad).unwrap_err();
            assert!(err.is_network(), "{bad}");
            assert_eq!(err.to_string(), "WebSocket connection failed: invalid URL");
        }
    }

    #[test]
    fn the_limits_are_one_mib_and_far_above_every_fixture_frame() {
        let cfg = ws_config();
        assert_eq!(cfg.max_message_size, Some(1 << 20));
        assert_eq!(cfg.max_frame_size, Some(1 << 20));
        let root = crate::models::tests::fixture("ws_messages.json");
        let largest = crate::testsupport::object(&root)
            .iter()
            .map(|(_, v)| v.to_json_string().len())
            .max()
            .unwrap();
        assert!(largest * 100 < MAX_MESSAGE_SIZE, "{largest}");
    }

    fn net_dial() -> NetDial {
        NetDial::new(Arc::new(TcpTlsConnect::new(&[]).unwrap()))
    }

    #[tokio::test]
    async fn a_refused_port_is_a_connection_error() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let url = crate::testsupport::loopback_url(&format!("ws://127.0.0.1:{port}/"));
        let err = net_dial().dial(&url, HeaderMap::new()).await.err().unwrap();
        assert!(err.is_network());
        assert_eq!(
            err.to_string(),
            "WebSocket connection failed: connection error"
        );
    }

    #[tokio::test]
    async fn a_handshake_answered_with_a_status_names_only_the_status() {
        let server = LoopbackWsServer::bind().await;
        let url = server.url();
        let refuse = async { server.refuse_one(403).await };
        let dial = net_dial();
        let (result, ()) = tokio::join!(dial.dial(&url, HeaderMap::new()), refuse);
        let err = result.err().unwrap();
        assert_eq!(err.to_string(), "WebSocket connection failed: HTTP 403");
    }
}
