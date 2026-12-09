//! Loopback tests of the HTTP transport: the User-Agent, redirects, the pool wait, the failure kinds and
//! phases of real failures, the read timeout, the total deadline, the body cap, the pool's re-send scenarios run again
//! through [`HttpTransport`], the proxy tunnel and the script-master download.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::print_stderr
)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::HeaderMap;
use http::header::{CONTENT_TYPE, HeaderValue};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};

use super::connect::{Connect, TcpTlsConnect};
use super::failure::{CLOSED_MESSAGE, TransportFailure};
use super::pool::{Phase, SendOptions};
use super::proxy::ProxySettings;
use super::resend_tests::{
    Action, HoldReadErrors, Received, ScriptServer, fail_post2_on_reused, on_both_runtimes,
    start_tls_server, test_certificate,
};
use super::transport::{
    DEADLINE_FACTOR, HttpTransport, MAX_RESPONSE_BYTES, PreparedRequest, RawResponse, Transport,
    download_once, user_agent_header,
};
use crate::config::ClientConfig;
use crate::core::retry::FailureKind;
use crate::testsupport::{assert_no_task_leak, loopback_url, test_env};

// ----- a scripted loopback server -----

/// What the server does with one request (after reading its head and `Content-Length` body).
#[derive(Clone, Debug)]
enum Script {
    /// Writes these bytes (a whole response) and keeps the connection open.
    Respond(Vec<u8>),
    /// Writes these bytes, then closes the connection.
    RespondThenClose(Vec<u8>),
    /// Never answers; the connection ends when the client closes it.
    Hold,
    /// Resets the connection (no answer).
    Reset,
    /// Closes the connection (no answer).
    Close,
    /// Writes `head`, then one `chunk` every `every`, forever.
    Drip {
        head: Vec<u8>,
        chunk: Vec<u8>,
        every: Duration,
    },
    /// Writes a chunked response of `total` bytes in 1 MiB chunks, without the final chunk, then holds.
    Stream { total: usize },
}

/// A minimal HTTP/1.1 server on `127.0.0.1:0`: records every request head, answers by its script.
struct TestServer {
    base: String,
    heads: Arc<Mutex<Vec<String>>>,
    accepted: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

type ScriptFn = Arc<dyn Fn(usize) -> Script + Send + Sync>;

impl TestServer {
    /// Starts the server; `script(n)` decides the answer to the `n`-th request (0-based, over all connections).
    async fn start(script: impl Fn(usize) -> Script + Send + Sync + 'static) -> Self {
        let script: ScriptFn = Arc::new(script);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = loopback_url(&format!("http://{}", listener.local_addr().unwrap()));
        let heads = Arc::new(Mutex::new(Vec::new()));
        let accepted = Arc::new(AtomicUsize::new(0));
        let task = tokio::spawn({
            let heads = heads.clone();
            let accepted = accepted.clone();
            async move {
                let mut conns = JoinSet::new();
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        return;
                    };
                    accepted.fetch_add(1, Ordering::SeqCst);
                    conns.spawn(serve(stream, script.clone(), heads.clone()));
                }
            }
        });
        Self {
            base,
            heads,
            accepted,
            task,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn heads(&self) -> Vec<String> {
        self.heads.lock().unwrap().clone()
    }

    fn requests(&self) -> usize {
        self.heads.lock().unwrap().len()
    }

    fn connections(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

async fn serve(stream: TcpStream, script: ScriptFn, heads: Arc<Mutex<Vec<String>>>) {
    let mut reader = BufReader::new(stream);
    loop {
        let mut head = String::new();
        let mut length = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                return;
            }
            if let Some((name, value)) = line.trim_end().split_once(':') {
                if name.trim().eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
            let end = line == "\r\n";
            head.push_str(&line);
            if end {
                break;
            }
        }
        let mut body = vec![0u8; length];
        if reader.read_exact(&mut body).await.is_err() {
            return;
        }
        let index = {
            let mut heads = heads.lock().unwrap();
            heads.push(head);
            heads.len() - 1
        };
        let stream = reader.get_mut();
        match script(index) {
            Script::Respond(bytes) => {
                if stream.write_all(&bytes).await.is_err() {
                    return;
                }
            }
            Script::RespondThenClose(bytes) => {
                let _ = stream.write_all(&bytes).await;
                let _ = stream.shutdown().await;
                return;
            }
            Script::Hold => {
                let mut sink = [0u8; 64];
                while reader.read(&mut sink).await.unwrap_or(0) > 0 {}
                return;
            }
            Script::Reset => {
                let stream = reader.into_inner();
                let _ = stream.set_zero_linger();
                return;
            }
            Script::Close => return,
            Script::Drip { head, chunk, every } => {
                if stream.write_all(&head).await.is_err() {
                    return;
                }
                loop {
                    tokio::time::sleep(every).await;
                    if stream.write_all(&chunk).await.is_err() {
                        return;
                    }
                }
            }
            Script::Stream { total } => {
                let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
                if stream.write_all(head).await.is_err() {
                    return;
                }
                let block = vec![b'a'; 1024 * 1024];
                let mut left = total;
                while left > 0 {
                    let n = left.min(block.len());
                    let mut chunk = format!("{n:x}\r\n").into_bytes();
                    chunk.extend_from_slice(&block[..n]);
                    chunk.extend_from_slice(b"\r\n");
                    if stream.write_all(&chunk).await.is_err() {
                        return;
                    }
                    left -= n;
                }
                let mut sink = [0u8; 64];
                while reader.read(&mut sink).await.unwrap_or(0) > 0 {}
                return;
            }
        }
    }
}

fn ok() -> Script {
    Script::Respond(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec())
}

// ----- the client side -----

fn config() -> ClientConfig {
    ClientConfig {
        connect_timeout: Duration::from_secs(5),
        read_timeout: Duration::from_secs(10),
        ..ClientConfig::default()
    }
}

fn tcp() -> Arc<dyn Connect> {
    Arc::new(TcpTlsConnect::new(&[]).unwrap())
}

fn transport(config: &ClientConfig) -> HttpTransport {
    HttpTransport::new(config, tcp())
}

fn prepared(url: &str) -> PreparedRequest {
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    PreparedRequest {
        url: url.parse().unwrap(),
        headers,
        body: Bytes::from_static(br#"jData={"n":"synthetic"}"#),
    }
}

/// What one send returned and whether its hand-off hook ran.
struct Sent {
    result: Result<RawResponse, TransportFailure>,
    handed_off: bool,
    elapsed: Duration,
}

impl Sent {
    fn failure(&self) -> TransportFailure {
        match &self.result {
            Ok(r) => panic!("expected a failure, got HTTP {}", r.status),
            Err(f) => *f,
        }
    }

    fn describe(&self) -> String {
        match &self.result {
            Ok(r) => format!("status {}", r.status),
            Err(f) => format!("{f:?}"),
        }
    }
}

async fn send(t: &dyn Transport, url: &str, state_changing: bool) -> Sent {
    let flag = Arc::new(AtomicBool::new(false));
    let hook = flag.clone();
    let opts = SendOptions {
        state_changing,
        on_handed_off: Some(Box::new(move || hook.store(true, Ordering::SeqCst))),
    };
    let start = Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(60), t.send(prepared(url), opts))
        .await
        .expect("the send did not finish within 60 s");
    Sent {
        result,
        handed_off: flag.load(Ordering::SeqCst),
        elapsed: start.elapsed(),
    }
}

async fn write(t: &dyn Transport, url: &str) -> Sent {
    send(t, url, true).await
}

async fn read(t: &dyn Transport, url: &str) -> Sent {
    send(t, url, false).await
}

// ----- User-Agent and headers -----

#[test]
fn the_user_agent_is_the_sdk_token_with_a_configured_value_in_front() {
    let token = format!("tradesmart-rust/{}", crate::VERSION);
    assert_eq!(token, "tradesmart-rust/2.3.0");
    for (configured, sent) in [
        ("tradesmart-rust/2.3.0", "tradesmart-rust/2.3.0".to_owned()),
        ("my-app/1.0", format!("my-app/1.0 {token}")),
        (
            "my-app/1.0 tradesmart-rust/2.3.0",
            "my-app/1.0 tradesmart-rust/2.3.0".to_owned(),
        ),
        ("", token.clone()),
        ("   ", token.clone()),
        (" my-app ", format!("my-app  {token}")),
    ] {
        assert_eq!(
            user_agent_header(configured).to_str().unwrap(),
            sent,
            "{configured:?}"
        );
    }
}

#[tokio::test]
async fn every_request_carries_the_user_agent_and_no_compression_header() {
    let srv = TestServer::start(|_| ok()).await;
    for (configured, expected) in [
        (None, "tradesmart-rust/2.3.0"),
        (Some("my-app/1.0"), "my-app/1.0 tradesmart-rust/2.3.0"),
    ] {
        let mut cfg = config();
        if let Some(c) = configured {
            cfg.user_agent = c.to_owned();
        }
        let t = transport(&cfg);
        let sent = read(&t, &srv.url("/Limits")).await;
        assert_eq!(sent.result.unwrap().status, 200);
        let head = srv.heads().last().unwrap().to_ascii_lowercase();
        assert!(head.starts_with("post /limits http/1.1\r\n"), "{head}");
        assert!(
            head.contains(&format!(
                "\r\nuser-agent: {}\r\n",
                expected.to_ascii_lowercase()
            )),
            "{head}"
        );
        assert_eq!(head.matches("user-agent:").count(), 1, "{head}");
        assert!(!head.contains("accept-encoding"), "{head}");
        assert!(head.contains("\r\ncontent-length: 23\r\n"), "{head}");
        t.close();
    }
    srv.stop().await;
}

#[tokio::test]
async fn a_header_value_that_is_not_printable_ascii_is_a_build_failure_and_nothing_is_sent() {
    let srv = TestServer::start(|_| ok()).await;
    let t = transport(&config());
    let mut req = prepared(&srv.url("/PlaceOrder"));
    req.headers.insert(
        http::header::AUTHORIZATION,
        HeaderValue::from_bytes(b"Bearer caf\xc3\xa9").unwrap(),
    );
    let failure = t
        .send(
            req,
            SendOptions {
                state_changing: true,
                on_handed_off: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(failure.kind, FailureKind::Other);
    assert!(!failure.sent());
    let err = failure.to_error(true, "PlaceOrder");
    assert!(err.is_configuration(), "{err:?}");
    let text = err.to_string();
    assert!(
        text.contains("PlaceOrder: the request could not be built"),
        "{text}"
    );
    assert!(text.contains("nothing was sent"), "{text}");
    assert!(!text.contains("caf"), "{text}");
    assert_eq!(srv.connections(), 0);
    t.close();
    srv.stop().await;
}

// ----- redirects -----

#[tokio::test]
async fn a_307_to_another_host_is_returned_and_the_other_host_is_never_called() {
    let other = TestServer::start(|_| ok()).await;
    let location = other.url("/PlaceOrder");
    let srv = TestServer::start(move |_| {
        Script::Respond(
            format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n"
            )
            .into_bytes(),
        )
    })
    .await;
    let t = transport(&config());
    for state_changing in [true, false] {
        let sent = send(&t, &srv.url("/PlaceOrder"), state_changing).await;
        let response = sent.result.unwrap();
        assert_eq!(response.status, 307);
        assert_eq!(
            response.headers["location"],
            other.url("/PlaceOrder").as_str()
        );
    }
    assert_eq!(srv.requests(), 2);
    assert_eq!(other.connections(), 0, "the redirect target was called");
    t.close();
    srv.stop().await;
    other.stop().await;
}

// ----- the pool wait -----

#[tokio::test]
async fn a_state_changing_send_fails_with_the_pool_timeout_after_the_connect_timeout() {
    let srv = TestServer::start(|_| Script::Hold).await;
    let cfg = ClientConfig {
        max_connections: 1,
        max_keepalive_connections: 1,
        connect_timeout: Duration::from_millis(400),
        read_timeout: Duration::from_secs(30),
        ..ClientConfig::default()
    };
    let t = Arc::new(transport(&cfg));
    let held = tokio::spawn({
        let t = t.clone();
        let url = srv.url("/Held");
        async move { read(t.as_ref(), &url).await.result.is_ok() }
    });
    while srv.requests() == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let sent = write(t.as_ref(), &srv.url("/PlaceOrder")).await;
    let failure = sent.failure();
    assert_eq!(failure.kind, FailureKind::PoolTimeout, "{failure:?}");
    assert_eq!(failure.phase, Phase::PoolWait);
    assert!(!failure.sent());
    assert!(!sent.handed_off);
    assert!(
        sent.elapsed >= Duration::from_millis(400) && sent.elapsed < Duration::from_secs(3),
        "{:?}",
        sent.elapsed
    );
    assert_eq!(srv.requests(), 1, "the waiting order reached the server");
    let err = failure.to_error(true, "PlaceOrder");
    assert!(err.is_request_timeout(), "{err:?}");
    assert!(err.to_string().contains("nothing was sent"), "{err}");
    held.abort();
    t.close();
    srv.stop().await;
}

// ----- failure kinds and phases of real failures -----

#[tokio::test]
async fn a_refused_port_fails_in_the_connect_phase() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = loopback_url(&format!(
        "http://{}/PlaceOrder",
        listener.local_addr().unwrap()
    ));
    drop(listener);
    let t = transport(&config());
    let sent = write(&t, &url).await;
    let failure = sent.failure();
    assert_eq!(failure.phase, Phase::Connect);
    assert_eq!(failure.kind, FailureKind::ConnectError);
    assert!(!sent.handed_off);
    assert!(!failure.sent());
    assert!(failure.to_error(true, "PlaceOrder").is_network());
    assert!(failure.kind.retried());
    t.close();
}

#[tokio::test]
async fn a_reset_after_the_body_is_a_connection_reset_after_the_hand_off() {
    let srv = TestServer::start(|_| Script::Reset).await;
    let t = transport(&config());
    let sent = write(&t, &srv.url("/PlaceOrder")).await;
    let failure = sent.failure();
    assert_eq!(failure.phase, Phase::AfterHandOff, "{}", sent.describe());
    assert_eq!(failure.kind, FailureKind::ConnectionReset);
    assert!(sent.handed_off);
    assert!(failure.sent());
    assert_eq!(srv.requests(), 1);
    assert_eq!(srv.connections(), 1);
    let err = failure.to_error(true, "PlaceOrder");
    assert!(err.is_order_status_unknown(), "{err:?}");
    assert!(
        err.to_string().contains("check orders() before retrying"),
        "{err}"
    );
    assert!(failure.to_error(false, "Limits").is_network());
    t.close();
    srv.stop().await;
}

#[tokio::test]
async fn a_connection_closed_without_an_answer_is_a_connection_reset() {
    let srv = TestServer::start(|_| Script::Close).await;
    let t = transport(&config());
    let sent = write(&t, &srv.url("/PlaceOrder")).await;
    let failure = sent.failure();
    assert_eq!(failure.phase, Phase::AfterHandOff);
    assert_eq!(failure.kind, FailureKind::ConnectionReset);
    assert_eq!(srv.requests(), 1);
    t.close();
    srv.stop().await;
}

#[tokio::test]
async fn a_body_shorter_than_its_length_is_a_connection_reset() {
    let srv = TestServer::start(|_| {
        Script::RespondThenClose(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc".to_vec())
    })
    .await;
    let t = transport(&config());
    let sent = write(&t, &srv.url("/PlaceOrder")).await;
    let failure = sent.failure();
    assert_eq!(failure.phase, Phase::AfterHandOff);
    assert_eq!(failure.kind, FailureKind::ConnectionReset);
    assert!(
        failure
            .to_error(true, "PlaceOrder")
            .is_order_status_unknown()
    );
    t.close();
    srv.stop().await;
}

#[tokio::test]
async fn a_response_that_is_not_http_is_a_remote_protocol_error() {
    let srv = TestServer::start(|_| Script::Respond(b"NOT HTTP AT ALL\r\n\r\n".to_vec())).await;
    let t = transport(&config());
    let sent = write(&t, &srv.url("/PlaceOrder")).await;
    let failure = sent.failure();
    assert_eq!(failure.phase, Phase::AfterHandOff);
    assert_eq!(failure.kind, FailureKind::RemoteProtocolError);
    assert!(
        failure
            .to_error(true, "PlaceOrder")
            .is_order_status_unknown()
    );
    assert!(failure.to_error(false, "Limits").is_network());
    t.close();
    srv.stop().await;
}

// ----- the read timeout and the total deadline -----

#[tokio::test]
async fn a_server_that_never_answers_times_out_after_the_read_timeout() {
    let srv = TestServer::start(|_| Script::Hold).await;
    let cfg = ClientConfig {
        read_timeout: Duration::from_millis(300),
        ..config()
    };
    let t = transport(&cfg);
    for state_changing in [false, true] {
        let sent = send(&t, &srv.url("/PlaceOrder"), state_changing).await;
        let failure = sent.failure();
        assert_eq!(failure.phase, Phase::AfterHandOff);
        assert_eq!(failure.kind, FailureKind::ReadTimeout);
        assert!(
            sent.elapsed >= Duration::from_millis(300) && sent.elapsed < Duration::from_secs(3),
            "{:?}",
            sent.elapsed
        );
        let err = failure.to_error(state_changing, "PlaceOrder");
        if state_changing {
            assert!(err.is_order_status_unknown(), "{err:?}");
            let source = std::error::Error::source(&err).expect("the SDK's timeout as the source");
            assert_eq!(source.to_string(), "the SDK's read timeout elapsed");
        } else {
            assert!(err.is_request_timeout(), "{err:?}");
            assert!(std::error::Error::source(&err).is_none());
            assert!(failure.kind.retried());
        }
    }
    assert_eq!(srv.requests(), 2);
    t.close();
    srv.stop().await;
}

#[tokio::test]
async fn a_body_that_drips_slower_than_the_deadline_fails_at_six_read_timeouts() {
    assert_eq!(DEADLINE_FACTOR, 6);
    let srv = TestServer::start(|_| Script::Drip {
        head: b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec(),
        chunk: b"1\r\na\r\n".to_vec(),
        every: Duration::from_millis(50),
    })
    .await;
    let cfg = ClientConfig {
        read_timeout: Duration::from_millis(200),
        ..config()
    };
    let t = transport(&cfg);
    let sent = read(&t, &srv.url("/Limits")).await;
    let failure = sent.failure();
    assert_eq!(failure.phase, Phase::AfterHandOff);
    assert_eq!(failure.kind, FailureKind::ReadTimeout);
    assert!(
        sent.elapsed >= Duration::from_millis(1200) && sent.elapsed < Duration::from_millis(3000),
        "{:?}",
        sent.elapsed
    );
    assert!(failure.to_error(false, "Limits").is_request_timeout());
    let sent = write(&t, &srv.url("/PlaceOrder")).await;
    assert!(
        sent.failure()
            .to_error(true, "PlaceOrder")
            .is_order_status_unknown()
    );
    t.close();
    srv.stop().await;
}

// ----- the body cap -----

#[tokio::test]
async fn a_declared_body_over_32_mib_fails_at_once_without_reading_it() {
    assert_eq!(MAX_RESPONSE_BYTES, 32 * 1024 * 1024);
    let srv = TestServer::start(|_| Script::Drip {
        head: format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            33 * 1024 * 1024
        )
        .into_bytes(),
        chunk: vec![b'a'; 16],
        every: Duration::from_secs(1),
    })
    .await;
    let t = transport(&config());
    let sent = read(&t, &srv.url("/Limits")).await;
    let failure = sent.failure();
    assert!(
        sent.elapsed < Duration::from_millis(900),
        "{:?}",
        sent.elapsed
    );
    assert_eq!(failure.phase, Phase::AfterHandOff);
    assert_eq!(failure.too_large(), Some(MAX_RESPONSE_BYTES));
    assert_eq!(failure.kind, FailureKind::Other, "never retried");
    let err = failure.to_error(false, "Limits");
    assert!(err.is_network(), "{err:?}");
    assert!(
        err.to_string().contains("longer than 33554432 bytes"),
        "{err}"
    );
    let sent = write(&t, &srv.url("/PlaceOrder")).await;
    let err = sent.failure().to_error(true, "PlaceOrder");
    assert!(err.is_order_status_unknown(), "{err:?}");
    t.close();
    srv.stop().await;
}

#[tokio::test]
async fn a_streamed_33_mib_body_fails_at_the_cap_without_waiting_for_its_end() {
    let srv = TestServer::start(|_| Script::Stream {
        total: 33 * 1024 * 1024,
    })
    .await;
    let t = transport(&config());
    let sent = read(&t, &srv.url("/Limits")).await;
    let failure = sent.failure();
    assert_eq!(failure.too_large(), Some(MAX_RESPONSE_BYTES), "{failure:?}");
    assert!(sent.elapsed < Duration::from_secs(9), "{:?}", sent.elapsed);
    t.close();
    srv.stop().await;
}

#[tokio::test]
async fn a_body_at_the_cap_is_read_whole_and_one_byte_more_is_refused() {
    let body = |n: usize| {
        // Three chunks, so the parts are joined.
        let a = n / 3;
        let b = n / 3;
        let c = n - a - b;
        let mut out = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        for (len, byte) in [(a, b'x'), (b, b'y'), (c, b'z')] {
            out.extend_from_slice(format!("{len:x}\r\n").as_bytes());
            out.extend(std::iter::repeat_n(byte, len));
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b"0\r\n\r\n");
        out
    };
    let srv =
        TestServer::start(move |i| Script::Respond(body(if i == 0 { 1000 } else { 1001 }))).await;
    let t = HttpTransport::with_max_body(&config(), tcp(), 1000);
    let sent = read(&t, &srv.url("/Limits")).await;
    let response = sent.result.unwrap();
    assert_eq!(response.body.len(), 1000);
    let expected: Vec<u8> = std::iter::repeat_n(b'x', 333)
        .chain(std::iter::repeat_n(b'y', 333))
        .chain(std::iter::repeat_n(b'z', 334))
        .collect();
    assert_eq!(response.body.as_ref(), expected.as_slice());
    let sent = read(&t, &srv.url("/Limits")).await;
    assert_eq!(sent.failure().too_large(), Some(1000));
    t.close();
    srv.stop().await;
}

// ----- close -----

#[tokio::test]
async fn a_send_after_close_is_refused_and_nothing_is_sent() {
    let srv = TestServer::start(|_| ok()).await;
    let t = transport(&config());
    t.close();
    t.close();
    let sent = write(&t, &srv.url("/PlaceOrder")).await;
    let failure = sent.failure();
    assert!(!failure.sent());
    assert!(!sent.handed_off);
    let err = failure.to_error(true, "PlaceOrder");
    assert!(err.is_configuration(), "{err:?}");
    assert_eq!(err.to_string(), CLOSED_MESSAGE);
    assert_eq!(srv.connections(), 0);
    srv.stop().await;
}

#[tokio::test]
async fn the_transport_is_send_and_sync_and_its_send_future_is_send() {
    fn assert_sync<T: Send + Sync>(_: &T) {}
    fn assert_send<F: std::future::Future + Send>(_: &F) {}
    let t = transport(&config());
    assert_sync(&t);
    let fut = t.send(
        prepared("http://127.0.0.1:9/never"),
        SendOptions {
            state_changing: true,
            on_handed_off: None,
        },
    );
    assert_send(&fut);
    drop(fut);
    let shared: Arc<dyn Transport> = Arc::new(transport(&config()));
    shared.close();
    t.close();
}

// ----- the pool's re-send scenarios, through the transport -----

fn script_transport() -> HttpTransport {
    transport(&config())
}

async fn post1(t: &HttpTransport, srv: &ScriptServer) {
    let sent = write(t, &srv.url("/post1")).await;
    assert_eq!(sent.result.expect("POST 1 must succeed").status, 200);
}

fn outcome(test: &str, runtime: &str, srv: &ScriptServer, sent: &Sent) {
    eprintln!(
        "OUTCOME transport {test} [{runtime}]: /post2 received {:?}; result {}; handed off {}",
        srv.received_of("/post2"),
        sent.describe(),
        sent.handed_off
    );
}

#[test]
fn transport_resend_reset_after_body() {
    on_both_runtimes(|rt| {
        Box::pin(async move {
            let srv = ScriptServer::start(None, fail_post2_on_reused(Action::ResetAfterBody)).await;
            let t = script_transport();
            post1(&t, &srv).await;
            let sent = write(&t, &srv.url("/post2")).await;
            outcome("reset_after_body", rt, &srv, &sent);
            assert_eq!(
                srv.received_of("/post2"),
                vec![Received {
                    conn: 1,
                    path: "/post2".into()
                }]
            );
            let failure = sent.failure();
            assert_eq!(failure.phase, Phase::AfterHandOff);
            assert_eq!(failure.kind, FailureKind::ConnectionReset);
            assert!(
                failure
                    .to_error(true, "PlaceOrder")
                    .is_order_status_unknown()
            );
            assert_eq!(srv.connections(), 1);
            t.close();
            srv.stop().await;
        })
    });
}

#[test]
fn transport_resend_idle_close_race() {
    on_both_runtimes(|rt| {
        Box::pin(async move {
            let srv =
                ScriptServer::start(None, fail_post2_on_reused(Action::CloseAfterRequestLine))
                    .await;
            let t = script_transport();
            post1(&t, &srv).await;
            let sent = write(&t, &srv.url("/post2")).await;
            outcome("idle_close_race", rt, &srv, &sent);
            let received = srv.received_of("/post2");
            assert!(received.len() <= 1 && received.iter().all(|r| r.conn == 1));
            let failure = sent.failure();
            assert_eq!(failure.phase, Phase::AfterHandOff);
            assert!(
                failure
                    .to_error(true, "PlaceOrder")
                    .is_order_status_unknown()
            );
            assert_eq!(srv.connections(), 1);
            t.close();
            srv.stop().await;
        })
    });
}

#[test]
fn transport_resend_nothing_written() {
    on_both_runtimes(|rt| {
        Box::pin(async move {
            let srv = ScriptServer::start(None, fail_post2_on_reused(Action::Answer)).await;
            let t = script_transport();
            post1(&t, &srv).await;
            srv.reset_idle_connections();
            tokio::time::sleep(Duration::from_millis(200)).await;
            let sent = write(&t, &srv.url("/post2")).await;
            outcome("nothing_written", rt, &srv, &sent);
            let received = srv.received_of("/post2");
            match &sent.result {
                Ok(response) => {
                    assert_eq!(response.status, 200);
                    assert_eq!(
                        received,
                        vec![Received {
                            conn: 2,
                            path: "/post2".into()
                        }]
                    );
                }
                Err(failure) => {
                    assert!(received.is_empty(), "{received:?}");
                    assert_eq!(srv.connections(), 1);
                    let err = failure.to_error(true, "PlaceOrder");
                    match failure.phase {
                        Phase::NotHandedOff => assert!(err.is_network(), "{err:?}"),
                        Phase::AfterHandOff => assert!(err.is_order_status_unknown(), "{err:?}"),
                        other => panic!("{other:?}"),
                    }
                }
            }
            t.close();
            srv.stop().await;
        })
    });
}

#[test]
fn transport_resend_nothing_written_forced_race() {
    on_both_runtimes(|rt| {
        Box::pin(async move {
            let srv = ScriptServer::start(None, fail_post2_on_reused(Action::Answer)).await;
            let connector: Arc<dyn Connect> =
                Arc::new(HoldReadErrors(TcpTlsConnect::new(&[]).unwrap()));
            let t = HttpTransport::new(&config(), connector);
            post1(&t, &srv).await;
            srv.reset_idle_connections();
            tokio::time::sleep(Duration::from_millis(200)).await;
            let sent = write(&t, &srv.url("/post2")).await;
            outcome("nothing_written_forced_race", rt, &srv, &sent);
            assert!(srv.received_of("/post2").is_empty());
            assert_eq!(srv.connections(), 1);
            let failure = sent.failure();
            let err = failure.to_error(true, "PlaceOrder");
            match failure.phase {
                Phase::AfterHandOff => assert!(err.is_order_status_unknown(), "{err:?}"),
                Phase::NotHandedOff => assert!(err.is_network(), "{err:?}"),
                other => panic!("{other:?}"),
            }
            t.close();
            srv.stop().await;
        })
    });
}

#[test]
fn transport_resend_idle_expiry() {
    on_both_runtimes(|rt| {
        Box::pin(async move {
            let srv = ScriptServer::start(
                Some(Duration::from_secs(1)),
                fail_post2_on_reused(Action::Answer),
            )
            .await;
            let t = script_transport();
            post1(&t, &srv).await;
            tokio::time::sleep(Duration::from_secs(3)).await;
            let sent = write(&t, &srv.url("/post2")).await;
            outcome("idle_expiry", rt, &srv, &sent);
            assert_eq!(sent.result.as_ref().map(|r| r.status).ok(), Some(200));
            assert_eq!(
                srv.received_of("/post2"),
                vec![Received {
                    conn: 2,
                    path: "/post2".into()
                }]
            );
            t.close();
            srv.stop().await;
        })
    });
}

#[test]
fn transport_dropped_after_hand_off_discards_the_connection() {
    on_both_runtimes(|rt| {
        Box::pin(async move {
            let handle = tokio::runtime::Handle::current();
            let baseline = handle.metrics().num_alive_tasks();
            let srv = ScriptServer::start(
                None,
                Arc::new(|path: &str, _| {
                    if path == "/slow" {
                        Action::Hold
                    } else {
                        Action::Answer
                    }
                }),
            )
            .await;
            let t = script_transport();
            post1(&t, &srv).await;
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            let opts = SendOptions {
                state_changing: true,
                on_handed_off: Some(Box::new(move || {
                    let _ = tx.send(());
                })),
            };
            let fut = t.send(prepared(&srv.url("/slow")), opts);
            tokio::select! {
                biased;
                _ = rx => {}
                r = fut => panic!("the held request finished: {:?}", r.map(|r| r.status)),
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            let sent = write(&t, &srv.url("/post3")).await;
            let slow: Vec<usize> = srv.received_of("/slow").iter().map(|r| r.conn).collect();
            eprintln!(
                "OUTCOME transport dropped [{rt}]: /slow on {slow:?}; next {}",
                sent.describe()
            );
            assert!(slow.is_empty() || slow == vec![1], "{slow:?}");
            assert_eq!(sent.result.as_ref().map(|r| r.status).ok(), Some(200));
            assert_eq!(
                srv.received_of("/post3"),
                vec![Received {
                    conn: 2,
                    path: "/post3".into()
                }]
            );
            t.close();
            srv.stop().await;
            assert_no_task_leak(&handle, baseline).await;
        })
    });
}

// ----- the proxy tunnel -----

/// One tunnel a proxy opened: the `CONNECT` target and its `Proxy-Authorization`.
type Tunnel = (String, Option<String>);

/// A loopback `CONNECT` proxy: answers every tunnel request with `status` (a whole status line); on 200 it connects
/// to the (loopback) target and relays both ways. Records each `CONNECT` target and its `Proxy-Authorization`.
struct TestProxy {
    url: String,
    tunnels: Arc<Mutex<Vec<Tunnel>>>,
    task: JoinHandle<()>,
}

impl TestProxy {
    async fn start(status: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = loopback_url(&format!("http://{}", listener.local_addr().unwrap()));
        let tunnels = Arc::new(Mutex::new(Vec::new()));
        let task = tokio::spawn({
            let tunnels = tunnels.clone();
            async move {
                let mut conns = JoinSet::new();
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        return;
                    };
                    let tunnels = tunnels.clone();
                    conns.spawn(async move {
                        let mut reader = BufReader::new(stream);
                        let mut first = String::new();
                        reader.read_line(&mut first).await.unwrap();
                        let mut auth = None;
                        loop {
                            let mut line = String::new();
                            reader.read_line(&mut line).await.unwrap();
                            if line == "\r\n" || line.is_empty() {
                                break;
                            }
                            if let Some((name, value)) = line.trim_end().split_once(':') {
                                if name.eq_ignore_ascii_case("proxy-authorization") {
                                    auth = Some(value.trim().to_owned());
                                }
                            }
                        }
                        let mut parts = first.split_whitespace();
                        assert_eq!(parts.next(), Some("CONNECT"));
                        let target = parts.next().unwrap().to_owned();
                        tunnels.lock().unwrap().push((target.clone(), auth));
                        let mut client = reader.into_inner();
                        client.write_all(status.as_bytes()).await.unwrap();
                        client.write_all(b"\r\n\r\n").await.unwrap();
                        if !status.contains(" 200 ") {
                            return;
                        }
                        loopback_url(&format!("http://{target}"));
                        let mut upstream = TcpStream::connect(target).await.unwrap();
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                    });
                }
            }
        });
        Self { url, tunnels, task }
    }

    fn tunnels(&self) -> Vec<Tunnel> {
        self.tunnels.lock().unwrap().clone()
    }
}

fn proxied(
    cert: rustls::pki_types::CertificateDer<'static>,
    vars: &[(&str, &str)],
) -> HttpTransport {
    let mut env = test_env();
    for (k, v) in vars {
        env.set(k, v);
    }
    let connector = TcpTlsConnect::new(&[cert])
        .unwrap()
        .with_proxy(ProxySettings::from_env(&env));
    HttpTransport::new(&config(), Arc::new(connector))
}

#[tokio::test]
async fn an_https_request_goes_through_one_connect_tunnel_of_the_environment_proxy() {
    let proxy = TestProxy::start("HTTP/1.1 200 Connection established").await;
    let (cert, key) = test_certificate();
    let (base, server) = start_tls_server(cert.clone(), key, &[&rustls::version::TLS13]).await;
    let t = proxied(cert, &[("HTTPS_PROXY", proxy.url.as_str())]);
    let sent = write(&t, &format!("{base}/PlaceOrder")).await;
    assert_eq!(sent.result.unwrap().status, 200);
    let (path, _) = server.await.unwrap().expect("the server saw the request");
    assert_eq!(path, "/PlaceOrder");
    let target = base.trim_start_matches("https://").to_owned();
    assert_eq!(proxy.tunnels(), vec![(target, None)]);
    t.close();
    proxy.task.abort();
}

#[tokio::test]
async fn no_proxy_naming_the_host_bypasses_the_proxy() {
    let proxy = TestProxy::start("HTTP/1.1 200 Connection established").await;
    let (cert, key) = test_certificate();
    let (base, server) = start_tls_server(cert.clone(), key, &[&rustls::version::TLS13]).await;
    let t = proxied(
        cert,
        &[
            ("HTTPS_PROXY", proxy.url.as_str()),
            ("NO_PROXY", "127.0.0.1"),
        ],
    );
    let sent = write(&t, &format!("{base}/PlaceOrder")).await;
    assert_eq!(sent.result.unwrap().status, 200);
    assert!(server.await.unwrap().is_some());
    assert!(proxy.tunnels().is_empty(), "{:?}", proxy.tunnels());
    t.close();
    proxy.task.abort();
}

#[tokio::test]
async fn a_refused_tunnel_fails_in_the_connect_phase_and_nothing_reaches_the_server() {
    let proxy = TestProxy::start("HTTP/1.1 407 Proxy Authentication Required").await;
    let (cert, key) = test_certificate();
    let (base, server) = start_tls_server(cert.clone(), key, &[&rustls::version::TLS13]).await;
    let t = proxied(
        cert,
        &[(
            "HTTPS_PROXY",
            &format!(
                "http://user:p%40ss@{}",
                proxy.url.trim_start_matches("http://")
            ),
        )],
    );
    let sent = write(&t, &format!("{base}/PlaceOrder")).await;
    let failure = sent.failure();
    assert_eq!(failure.phase, Phase::Connect);
    assert_eq!(failure.kind, FailureKind::ConnectError);
    assert!(!sent.handed_off);
    assert!(failure.to_error(true, "PlaceOrder").is_network());
    let tunnels = proxy.tunnels();
    assert_eq!(tunnels.len(), 1);
    // user:p@ss
    assert_eq!(tunnels[0].1.as_deref(), Some("Basic dXNlcjpwQHNz"));
    server.abort();
    t.close();
    proxy.task.abort();
}

#[tokio::test]
async fn a_plain_http_request_never_uses_the_https_proxy() {
    let proxy = TestProxy::start("HTTP/1.1 200 Connection established").await;
    let srv = TestServer::start(|_| ok()).await;
    let mut env = test_env();
    env.set("HTTPS_PROXY", &proxy.url);
    let connector = TcpTlsConnect::new(&[])
        .unwrap()
        .with_proxy(ProxySettings::from_env(&env));
    let t = HttpTransport::new(&config(), Arc::new(connector));
    assert_eq!(
        read(&t, &srv.url("/Limits")).await.result.unwrap().status,
        200
    );
    assert!(proxy.tunnels().is_empty());
    t.close();
    srv.stop().await;
    proxy.task.abort();
}

#[tokio::test]
async fn an_unusable_https_proxy_setting_is_a_configuration_error_and_nothing_is_sent() {
    let srv = TestServer::start(|_| ok()).await;
    let url = srv.url("/PlaceOrder").replacen("http://", "https://", 1);
    for setting in [
        "socks5://user:s3cr3t@127.0.0.1:1080",
        "https://127.0.0.1:3128",
    ] {
        let mut env = test_env();
        env.set("HTTPS_PROXY", setting);
        let connector = TcpTlsConnect::new(&[])
            .unwrap()
            .with_proxy(ProxySettings::from_env(&env));
        let t = HttpTransport::new(&config(), Arc::new(connector));
        for state_changing in [true, false] {
            let sent = send(&t, &url, state_changing).await;
            let failure = sent.failure();
            assert!(!failure.sent(), "{setting}");
            assert!(!sent.handed_off);
            assert!(!failure.kind.retried(), "{setting}: {failure:?}");
            let err = failure.to_error(state_changing, "PlaceOrder");
            assert!(err.is_configuration(), "{setting}: {err:?}");
            assert_eq!(FailureKind::of_error(&err), FailureKind::Other);
            let text = err.to_string();
            assert_eq!(
                text,
                "PlaceOrder: the HTTPS_PROXY setting is not an http:// proxy URL; nothing was sent"
            );
            assert!(!text.contains("s3cr3t") && !text.contains("127.0.0.1"));
        }
        t.close();
    }
    assert_eq!(srv.connections(), 0);
    srv.stop().await;
}

// ----- the script-master download -----

#[tokio::test]
async fn a_download_is_one_get_on_a_fresh_connection_with_the_user_agent() {
    let srv = TestServer::start(|_| {
        Script::Respond(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nPK\x03\x04".to_vec())
    })
    .await;
    let cfg = config();
    for _ in 0..2 {
        let response = download_once(
            &cfg,
            tcp(),
            &srv.url("/NSE_symbols.txt.zip"),
            HeaderMap::new(),
        )
        .await
        .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body.as_ref(), b"PK\x03\x04");
    }
    assert_eq!(
        srv.connections(),
        2,
        "each download opens its own connection"
    );
    let head = srv.heads()[0].to_ascii_lowercase();
    assert!(
        head.starts_with("get /nse_symbols.txt.zip http/1.1\r\n"),
        "{head}"
    );
    assert!(
        head.contains("\r\nuser-agent: tradesmart-rust/2.3.0\r\n"),
        "{head}"
    );
    srv.stop().await;
}

#[tokio::test]
async fn a_download_redirect_is_returned_not_followed() {
    let other = TestServer::start(|_| ok()).await;
    let location = other.url("/x.zip");
    let srv = TestServer::start(move |_| {
        Script::Respond(
            format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n")
                .into_bytes(),
        )
    })
    .await;
    let response = download_once(
        &config(),
        tcp(),
        &srv.url("/NSE_symbols.txt.zip"),
        HeaderMap::new(),
    )
    .await
    .unwrap();
    assert_eq!(response.status, 302);
    assert_eq!(other.connections(), 0);
    srv.stop().await;
    other.stop().await;
}

#[tokio::test]
async fn a_download_of_an_invalid_url_is_a_build_failure() {
    for url in ["not a url", "ftp://127.0.0.1/x.zip", "/relative.zip"] {
        let failure = download_once(&config(), tcp(), url, HeaderMap::new())
            .await
            .unwrap_err();
        assert!(!failure.sent(), "{url}");
        assert!(
            failure
                .to_error(false, "script master download")
                .is_configuration(),
            "{url}"
        );
    }
}
