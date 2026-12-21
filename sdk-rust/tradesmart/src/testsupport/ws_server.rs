//! A scripted WebSocket server for the stream tests, on `tokio_tungstenite::accept_hdr_async`: the handshake (the
//! request's `User-Agent` kept), text frames both ways, ping and pong, the close handshake and scripted replies. It
//! serves over real loopback ([`LoopbackWsServer`]) and over the in-memory duplex streams of
//! [`DuplexDial`](crate::stream::dial::DuplexDial) ([`DuplexWsServer`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use crate::stream::dial::duplex::DuplexAccepted;

/// What the server read from the client: a text frame, a pong, a close frame, or the end of the connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Received {
    Text(String),
    Pong,
    Close,
    End,
}

/// The server side of one accepted connection.
pub(crate) struct WsPeer<S> {
    ws: WebSocketStream<S>,
    /// The `User-Agent` of the handshake request.
    pub(crate) user_agent: Option<String>,
    fail_client_writes: Option<Arc<AtomicBool>>,
}

/// The server's own limits: large enough for every test frame (the client's limit is what is tested).
fn server_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(8 << 20))
        .max_frame_size(Some(8 << 20))
}

impl<S: AsyncRead + AsyncWrite + Unpin> WsPeer<S> {
    /// Accepts the handshake on `io`.
    pub(crate) async fn accept(io: S) -> Self {
        let mut user_agent = None;
        let callback = |request: &Request, response: Response| {
            user_agent = request
                .headers()
                .get("user-agent")
                .map(|v| v.to_str().unwrap().to_owned());
            Ok(response)
        };
        let ws =
            tokio_tungstenite::accept_hdr_async_with_config(io, callback, Some(server_config()))
                .await
                .unwrap();
        Self {
            ws,
            user_agent,
            fail_client_writes: None,
        }
    }

    /// The next frame from the client (pings are answered by tungstenite and skipped).
    pub(crate) async fn recv(&mut self) -> Received {
        loop {
            match self.ws.next().await {
                Some(Ok(Message::Text(t))) => return Received::Text(t.as_str().to_owned()),
                Some(Ok(Message::Binary(b))) => {
                    return Received::Text(String::from_utf8(b.to_vec()).unwrap());
                }
                Some(Ok(Message::Pong(_))) => return Received::Pong,
                Some(Ok(Message::Close(_))) => return Received::Close,
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return Received::End,
            }
        }
    }

    /// The next text frame from the client; panics on anything else.
    pub(crate) async fn recv_text(&mut self) -> String {
        match self.recv().await {
            Received::Text(t) => t,
            other => panic!("expected a text frame, got {other:?}"),
        }
    }

    /// Sends one text frame.
    pub(crate) async fn send_text(&mut self, text: &str) {
        self.ws.send(Message::text(text)).await.unwrap();
    }

    /// Sends one text frame, ignoring a failure (the client may already be gone).
    pub(crate) async fn try_send_text(&mut self, text: &str) -> bool {
        self.ws.send(Message::text(text)).await.is_ok()
    }

    /// Starts the close handshake with `code`.
    pub(crate) async fn send_close(&mut self, code: u16) {
        let frame = tokio_tungstenite::tungstenite::protocol::CloseFrame {
            code: code.into(),
            reason: "".into(),
        };
        self.ws.send(Message::Close(Some(frame))).await.unwrap();
    }

    /// Sends a ping.
    pub(crate) async fn send_ping(&mut self) {
        self.ws
            .send(Message::Ping(b"p".to_vec().into()))
            .await
            .unwrap();
    }

    /// Reads the connect frame (`{"t":"a",...}`) and returns it.
    pub(crate) async fn expect_auth(&mut self) -> String {
        let frame = self.recv_text().await;
        assert!(frame.starts_with(r#"{"t":"a","#), "{frame}");
        frame
    }

    /// Reads the connect frame and accepts it with `{"t":"ak","s":"OK"}` (as the live server sends it).
    pub(crate) async fn auth_ok(&mut self) {
        self.expect_auth().await;
        self.send_text(r#"{"t":"ak","uid":"TEST123","s":"OK"}"#)
            .await;
    }

    /// Answers heartbeats with `hk` until the client sends anything else, which is returned.
    pub(crate) async fn answer_heartbeats_until_other(&mut self) -> Received {
        loop {
            match self.recv().await {
                Received::Text(t) if t == r#"{"t":"h"}"# => {
                    self.send_text(r#"{"t":"hk","ft":"1730966400"}"#).await;
                }
                other => return other,
            }
        }
    }

    /// Completes the close handshake the client started, then reads to the end.
    pub(crate) async fn finish(mut self) {
        while !matches!(self.recv().await, Received::End) {}
    }

    /// Makes the client's writes on this connection fail (duplex connections only).
    pub(crate) fn fail_client_writes(&self) {
        self.fail_client_writes
            .as_ref()
            .expect("a duplex connection")
            .store(true, Ordering::SeqCst);
    }
}

impl WsPeer<tokio::io::DuplexStream> {
    /// Drops the connection without a close frame (the client sees the stream end).
    pub(crate) fn drop_connection(self) {
        drop(self);
    }
}

/// A WebSocket server on a loopback port (real sockets: tests on it run in real time).
pub(crate) struct LoopbackWsServer {
    listener: TcpListener,
}

impl LoopbackWsServer {
    /// Binds `127.0.0.1` on a free port.
    pub(crate) async fn bind() -> Self {
        Self {
            listener: TcpListener::bind("127.0.0.1:0").await.unwrap(),
        }
    }

    /// The server's `ws://` URL.
    pub(crate) fn url(&self) -> String {
        let port = self.listener.local_addr().unwrap().port();
        crate::testsupport::loopback_url(&format!("ws://127.0.0.1:{port}/NorenWSAPI/"))
    }

    /// Accepts one connection and its handshake.
    pub(crate) async fn accept(&self) -> WsPeer<TcpStream> {
        let (tcp, _) = self.listener.accept().await.unwrap();
        WsPeer::accept(tcp).await
    }

    /// Accepts one connection and answers its handshake request with `status` and no upgrade.
    pub(crate) async fn refuse_one(&self, status: u16) {
        let (mut tcp, _) = self.listener.accept().await.unwrap();
        let mut buf = vec![0u8; 4096];
        let mut seen = Vec::new();
        while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = tokio::io::AsyncReadExt::read(&mut tcp, &mut buf)
                .await
                .unwrap();
            if n == 0 {
                return;
            }
            seen.extend_from_slice(&buf[..n]);
        }
        let reply = format!(
            "HTTP/1.1 {status} Forbidden\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        );
        tcp.write_all(reply.as_bytes()).await.unwrap();
        tcp.shutdown().await.unwrap();
    }
}

/// The server side of [`DuplexDial`](crate::stream::dial::DuplexDial): accepts each connection dialled.
pub(crate) struct DuplexWsServer {
    rx: mpsc::UnboundedReceiver<DuplexAccepted>,
}

impl DuplexWsServer {
    /// The server of the receiver `DuplexDial::new` returned.
    pub(crate) fn new(rx: mpsc::UnboundedReceiver<DuplexAccepted>) -> Self {
        Self { rx }
    }

    /// Accepts the next connection dialled and its handshake.
    pub(crate) async fn accept(&mut self) -> WsPeer<tokio::io::DuplexStream> {
        let accepted = self.rx.recv().await.expect("a dial");
        let mut peer = WsPeer::accept(accepted.io).await;
        peer.fail_client_writes = Some(accepted.fail_client_writes);
        peer
    }

    /// Whether a connection was dialled and not yet accepted.
    pub(crate) fn has_pending(&mut self) -> bool {
        !self.rx.is_empty()
    }
}
