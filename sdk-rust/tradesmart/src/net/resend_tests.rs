//! Loopback proof that the pool never sends a state-changing request twice.
//!
//! Each scenario runs over a scripted HTTP/1.1 server on a raw loopback listener, so the test decides exactly when a
//! connection is answered, closed or reset. POST 1 is answered on a kept-alive connection; POST 2 then goes out on
//! that pooled connection, which fails in the scenario's way. The server fails a request only on a reused connection
//! and answers on a new one, so a re-send on another connection would succeed there and be counted. Every scenario
//! runs on a `current_thread` and on a multi-thread runtime, and prints one `OUTCOME` line (run with `--nocapture`)
//! that the 20-run loop of the task tallies.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::print_stderr
)]

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use bytes::Bytes;
use futures_util::future::BoxFuture;
use http_body_util::Full;
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

use super::connect::{BoxedIo, Connect, TcpTlsConnect};
use super::pool::{Phase, Pool, PoolSettings, ResponseLimits, SendFailure, SendOptions};
use crate::testsupport::{assert_no_task_leak, loopback_url};

// ----- the scripted server -----

/// What the scripted server does with one request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    /// Answers 200 with the body `ok` and keeps the connection open.
    Answer,
    /// Answers 307 with a `Location` header and keeps the connection open.
    Redirect,
    /// Reads the whole request, body included, then resets the connection (no answer).
    ResetAfterBody,
    /// Closes the connection right after reading the request line.
    CloseAfterRequestLine,
    /// Reads the whole request and never answers; the connection ends when the client closes it.
    Hold,
}

/// One request line the server read: the 1-based connection number (in accept order) and the path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Received {
    pub(super) conn: usize,
    pub(super) path: String,
}

/// Picks the action for a request; the flag is true when the connection served a request before.
pub(super) type Decide = Arc<dyn Fn(&str, bool) -> Action + Send + Sync>;

/// A minimal HTTP/1.1 server on `127.0.0.1:0`, counting requests per connection.
pub(super) struct ScriptServer {
    base: String,
    received: Arc<Mutex<Vec<Received>>>,
    accepted: Arc<Mutex<usize>>,
    reset_idle: watch::Sender<u64>,
    task: JoinHandle<()>,
}

impl ScriptServer {
    /// Starts the server. `idle_close` closes a connection that waits that long for its next request line.
    pub(super) async fn start(idle_close: Option<Duration>, decide: Decide) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = loopback_url(&format!("http://{}", listener.local_addr().unwrap()));
        let received = Arc::new(Mutex::new(Vec::new()));
        let accepted = Arc::new(Mutex::new(0usize));
        let (reset_idle, reset_rx) = watch::channel(0u64);
        let task = tokio::spawn({
            let received = received.clone();
            let accepted = accepted.clone();
            async move {
                let mut conns = JoinSet::new();
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        return;
                    };
                    let number = {
                        let mut n = accepted.lock().unwrap();
                        *n += 1;
                        *n
                    };
                    conns.spawn(serve(
                        stream,
                        number,
                        decide.clone(),
                        received.clone(),
                        idle_close,
                        reset_rx.clone(),
                    ));
                }
            }
        });
        Self {
            base,
            received,
            accepted,
            reset_idle,
            task,
        }
    }

    pub(super) fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// The request lines read for `path`, in order.
    pub(super) fn received_of(&self, path: &str) -> Vec<Received> {
        self.received
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.path == path)
            .cloned()
            .collect()
    }

    pub(super) fn connections(&self) -> usize {
        *self.accepted.lock().unwrap()
    }

    /// Resets every connection that is waiting for its next request line.
    pub(super) fn reset_idle_connections(&self) {
        self.reset_idle.send_modify(|g| *g += 1);
    }

    /// Stops the server: the accept loop and every connection task end.
    pub(super) async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

/// Closes `stream` with a TCP reset instead of an orderly close.
fn reset(stream: TcpStream) {
    let _ = stream.set_zero_linger();
    drop(stream);
}

/// What ended the wait for the next request line.
enum Next {
    Line(io::Result<usize>),
    Idle,
    Reset,
}

async fn serve(
    stream: TcpStream,
    number: usize,
    decide: Decide,
    received: Arc<Mutex<Vec<Received>>>,
    idle_close: Option<Duration>,
    mut reset_rx: watch::Receiver<u64>,
) {
    reset_rx.mark_unchanged();
    let mut reader = BufReader::new(stream);
    let mut served = 0usize;
    loop {
        let mut line = String::new();
        let next = {
            let read = reader.read_line(&mut line);
            let idle = async {
                match idle_close {
                    Some(d) => tokio::time::sleep(d).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                r = read => Next::Line(r),
                () = idle => Next::Idle,
                _ = reset_rx.changed() => Next::Reset,
            }
        };
        match next {
            Next::Line(Ok(n)) if n > 0 => {}
            Next::Reset => return reset(reader.into_inner()),
            Next::Line(_) | Next::Idle => return,
        }
        let mut fields = line.split_whitespace();
        let (Some(_method), Some(path), Some(_version)) =
            (fields.next(), fields.next(), fields.next())
        else {
            return;
        };
        let path = path.to_owned();
        received.lock().unwrap().push(Received {
            conn: number,
            path: path.clone(),
        });
        let action = decide(&path, served > 0);
        if action == Action::CloseAfterRequestLine {
            return;
        }
        let mut length = 0usize;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).await.unwrap_or(0) == 0 {
                return;
            }
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                if name.trim().eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
        }
        let mut body = vec![0u8; length];
        if reader.read_exact(&mut body).await.is_err() {
            return;
        }
        let answer: &[u8] = match action {
            Action::ResetAfterBody => return reset(reader.into_inner()),
            Action::Hold => {
                let mut sink = [0u8; 64];
                while reader.read(&mut sink).await.unwrap_or(0) > 0 {}
                return;
            }
            Action::Redirect => {
                b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /redirect-target\r\nContent-Length: 0\r\n\r\n"
            }
            Action::Answer | Action::CloseAfterRequestLine => {
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\nok"
            }
        };
        if reader.get_mut().write_all(answer).await.is_err() {
            return;
        }
        served += 1;
    }
}

/// Answers POST 1 and every request on a new connection; fails `/post2` with `action` on a reused connection.
pub(super) fn fail_post2_on_reused(action: Action) -> Decide {
    Arc::new(move |path, reused| {
        if path == "/post2" && reused {
            action
        } else {
            Action::Answer
        }
    })
}

// ----- the client side -----

fn settings() -> PoolSettings {
    PoolSettings {
        max_connections: 4,
        max_idle: 4,
        idle_timeout: Duration::from_secs(30),
        connect_timeout: Duration::from_secs(5),
        limits: ResponseLimits {
            read_timeout: Duration::from_secs(10),
            deadline: Duration::from_secs(60),
            max_body: 32 * 1024 * 1024,
        },
    }
}

fn tcp_pool() -> Pool {
    Pool::new(settings(), Arc::new(TcpTlsConnect::new(&[]).unwrap()))
}

fn post(url: &str) -> http::Request<Full<Bytes>> {
    http::Request::post(url)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Full::new(Bytes::from_static(br#"jData={"n":"synthetic"}"#)))
        .unwrap()
}

/// What the client saw for one state-changing POST.
struct Sent {
    result: Result<http::Response<Bytes>, SendFailure>,
    handed_off: bool,
}

impl Sent {
    fn phase(&self) -> Option<Phase> {
        self.result.as_ref().err().map(|f| f.phase)
    }

    fn describe(&self) -> String {
        match &self.result {
            Ok(r) => format!("status {}", r.status().as_u16()),
            Err(f) => format!("{:?} ({:?})", f.phase, f.error),
        }
    }
}

/// Sends one state-changing POST through `pool`, recording whether the hand-off hook ran.
async fn send_write(pool: &Pool, url: &str) -> Sent {
    let flag = Arc::new(AtomicBool::new(false));
    let hook_flag = flag.clone();
    let opts = SendOptions {
        state_changing: true,
        on_handed_off: Some(Box::new(move || hook_flag.store(true, Ordering::SeqCst))),
    };
    let result = tokio::time::timeout(Duration::from_secs(10), pool.send(post(url), opts))
        .await
        .expect("the send did not finish within 10 s");
    Sent {
        result,
        handed_off: flag.load(Ordering::SeqCst),
    }
}

/// Runs `scenario` once on a `current_thread` runtime and once on a multi-thread runtime.
pub(super) fn on_both_runtimes(scenario: fn(&'static str) -> BoxFuture<'static, ()>) {
    let current = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    current.block_on(scenario("current_thread"));
    let multi = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    multi.block_on(scenario("multi_thread"));
}

fn outcome(test: &str, runtime: &str, srv: &ScriptServer, path: &str, sent: &Sent) {
    let conns: Vec<usize> = srv.received_of(path).iter().map(|r| r.conn).collect();
    eprintln!(
        "OUTCOME {test} [{runtime}]: {path} received {} time(s) on connection(s) {conns:?}; result {}; handed off {}",
        conns.len(),
        sent.describe(),
        sent.handed_off
    );
}

/// POST 1 on a new connection, answered and kept alive.
async fn post1(pool: &Pool, srv: &ScriptServer) {
    let sent = send_write(pool, &srv.url("/post1")).await;
    let response = sent.result.expect("POST 1 must succeed");
    assert_eq!(response.status(), 200);
    assert_eq!(response.body().as_ref(), b"ok");
    assert_eq!(srv.received_of("/post1").len(), 1);
}

// ----- the scenarios -----

/// (a) POST 2's body arrives in full on the reused connection, then the server resets it without answering.
#[test]
fn resend_reset_after_body() {
    on_both_runtimes(|rt| {
        Box::pin(async move {
            let srv = ScriptServer::start(None, fail_post2_on_reused(Action::ResetAfterBody)).await;
            let pool = tcp_pool();
            post1(&pool, &srv).await;
            let sent = send_write(&pool, &srv.url("/post2")).await;
            outcome("resend_reset_after_body", rt, &srv, "/post2", &sent);
            assert_eq!(
                srv.received_of("/post2"),
                vec![Received {
                    conn: 1,
                    path: "/post2".into()
                }],
                "POST 2 must reach the server exactly once, on the pooled connection"
            );
            assert_eq!(sent.phase(), Some(Phase::AfterHandOff));
            assert!(sent.handed_off);
            assert_eq!(
                srv.connections(),
                1,
                "no second connection may be opened for POST 2"
            );
            pool.close();
            srv.stop().await;
        })
    });
}

/// (b) The server closes the reused idle connection right after reading POST 2's request line.
#[test]
fn resend_idle_close_race() {
    on_both_runtimes(|rt| {
        Box::pin(async move {
            let srv =
                ScriptServer::start(None, fail_post2_on_reused(Action::CloseAfterRequestLine))
                    .await;
            let pool = tcp_pool();
            post1(&pool, &srv).await;
            let sent = send_write(&pool, &srv.url("/post2")).await;
            outcome("resend_idle_close_race", rt, &srv, "/post2", &sent);
            let received = srv.received_of("/post2");
            assert!(
                received.len() <= 1,
                "POST 2 received {} times",
                received.len()
            );
            assert!(
                received.iter().all(|r| r.conn == 1),
                "POST 2 on {received:?}"
            );
            assert_eq!(sent.phase(), Some(Phase::AfterHandOff));
            assert!(sent.handed_off);
            assert_eq!(
                srv.connections(),
                1,
                "no second connection may be opened for POST 2"
            );
            pool.close();
            srv.stop().await;
        })
    });
}

/// (c) The server resets the idle connection before POST 2: the pool must notice it closed (POST 2 then goes out
/// once on a new connection) or get the request back from hyper (`NotHandedOff`, nothing sent). Never twice. Should
/// the 200 ms pause not be enough for hyper to see the reset, POST 2 goes to the dead connection and fails after the
/// hand-off with nothing received: also safe (the caller treats it as unknown), so it is accepted too.
#[test]
fn resend_nothing_written() {
    on_both_runtimes(|rt| {
        Box::pin(async move {
            let srv = ScriptServer::start(None, fail_post2_on_reused(Action::Answer)).await;
            let pool = tcp_pool();
            post1(&pool, &srv).await;
            srv.reset_idle_connections();
            tokio::time::sleep(Duration::from_millis(200)).await;
            let sent = send_write(&pool, &srv.url("/post2")).await;
            outcome("resend_nothing_written", rt, &srv, "/post2", &sent);
            let received = srv.received_of("/post2");
            match &sent.result {
                Ok(response) => {
                    assert_eq!(response.status(), 200);
                    assert_eq!(
                        received,
                        vec![Received {
                            conn: 2,
                            path: "/post2".into()
                        }]
                    );
                    assert!(sent.handed_off);
                }
                Err(failure) => {
                    assert!(
                        matches!(failure.phase, Phase::NotHandedOff | Phase::AfterHandOff),
                        "{:?}: {:?}",
                        failure.phase,
                        failure.error
                    );
                    assert!(received.is_empty(), "POST 2 on {received:?}");
                    assert_eq!(
                        srv.connections(),
                        1,
                        "no second connection may be opened for POST 2"
                    );
                }
            }
            pool.close();
            srv.stop().await;
        })
    });
}

/// (c, forced) As (c), but the client's connections hold a read error or end of stream back until the next write,
/// so hyper cannot notice the reset while the connection is idle: POST 2 is handed to the dead pooled connection.
/// Nothing reaches the server and the outcome is an error (after the hand-off, so the caller treats it as unknown).
#[test]
fn resend_nothing_written_forced_race() {
    on_both_runtimes(|rt| {
        Box::pin(async move {
            let srv = ScriptServer::start(None, fail_post2_on_reused(Action::Answer)).await;
            let connector = HoldReadErrors(TcpTlsConnect::new(&[]).unwrap());
            let pool = Pool::new(settings(), Arc::new(connector));
            post1(&pool, &srv).await;
            srv.reset_idle_connections();
            tokio::time::sleep(Duration::from_millis(200)).await;
            let sent = send_write(&pool, &srv.url("/post2")).await;
            outcome(
                "resend_nothing_written_forced_race",
                rt,
                &srv,
                "/post2",
                &sent,
            );
            let received = srv.received_of("/post2");
            assert!(received.is_empty(), "POST 2 on {received:?}");
            assert_eq!(
                srv.connections(),
                1,
                "no second connection may be opened for POST 2"
            );
            match sent.phase() {
                Some(Phase::AfterHandOff) => assert!(sent.handed_off),
                Some(Phase::NotHandedOff) => {}
                other => panic!("POST 2: {other:?}, {}", sent.describe()),
            }
            pool.close();
            srv.stop().await;
        })
    });
}

/// (d) The server closes connections idle for 1 s; POST 2, three seconds later, succeeds on a new connection.
#[test]
fn resend_idle_expiry() {
    on_both_runtimes(|rt| {
        Box::pin(async move {
            let srv = ScriptServer::start(
                Some(Duration::from_secs(1)),
                fail_post2_on_reused(Action::Answer),
            )
            .await;
            let pool = tcp_pool();
            post1(&pool, &srv).await;
            tokio::time::sleep(Duration::from_secs(3)).await;
            let sent = send_write(&pool, &srv.url("/post2")).await;
            outcome("resend_idle_expiry", rt, &srv, "/post2", &sent);
            let response = sent
                .result
                .as_ref()
                .expect("POST 2 must succeed on a new connection");
            assert_eq!(response.status(), 200);
            assert_eq!(
                srv.received_of("/post2"),
                vec![Received {
                    conn: 2,
                    path: "/post2".into()
                }]
            );
            pool.close();
            srv.stop().await;
        })
    });
}

/// A 307 comes back as the response; the redirect target is never called.
#[test]
fn redirect_not_followed() {
    on_both_runtimes(|rt| {
        Box::pin(async move {
            let srv = ScriptServer::start(
                None,
                Arc::new(|path: &str, _| {
                    if path == "/post1" {
                        Action::Redirect
                    } else {
                        Action::Answer
                    }
                }),
            )
            .await;
            let pool = tcp_pool();
            for state_changing in [true, false] {
                let opts = SendOptions {
                    state_changing,
                    on_handed_off: None,
                };
                let response = pool.send(post(&srv.url("/post1")), opts).await.unwrap();
                assert_eq!(response.status(), 307);
                assert_eq!(response.headers()["location"], "/redirect-target");
            }
            eprintln!(
                "OUTCOME redirect_not_followed [{rt}]: /post1 received {} time(s), /redirect-target received {} time(s)",
                srv.received_of("/post1").len(),
                srv.received_of("/redirect-target").len()
            );
            assert_eq!(srv.received_of("/post1").len(), 2);
            assert!(srv.received_of("/redirect-target").is_empty());
            pool.close();
            srv.stop().await;
        })
    });
}

/// The `send` future is dropped after the hand-off: the connection is discarded (never pooled again), the request
/// reached the server once, the next send uses a new connection, and no task is left after `close()`.
#[test]
fn dropped_response_discards_connection() {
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
            let pool = tcp_pool();
            post1(&pool, &srv).await;

            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            let opts = SendOptions {
                state_changing: true,
                on_handed_off: Some(Box::new(move || {
                    let _ = tx.send(());
                })),
            };
            let send = pool.send(post(&srv.url("/slow")), opts);
            tokio::select! {
                biased;
                _ = rx => {}
                r = send => panic!("the held request finished: {:?}", r.map(|r| r.status())),
            }
            // The send future is dropped here, after the hand-off. Its connection task is aborted with it, so hyper
            // may or may not have written the request by then (possibly sent: at most once).
            tokio::time::sleep(Duration::from_millis(100)).await;

            let sent = send_write(&pool, &srv.url("/post3")).await;
            let slow: Vec<usize> = srv.received_of("/slow").iter().map(|r| r.conn).collect();
            eprintln!(
                "OUTCOME dropped_response_discards_connection [{rt}]: /slow received {} time(s) on {slow:?}; next send {} on connection(s) {:?}",
                slow.len(),
                sent.describe(),
                srv.received_of("/post3")
                    .iter()
                    .map(|r| r.conn)
                    .collect::<Vec<_>>()
            );
            assert!(
                slow.is_empty() || slow == vec![1],
                "the dropped request reaches the server at most once, on the pooled connection: {slow:?}"
            );
            assert_eq!(
                sent.result.as_ref().map(|r| r.status().as_u16()).ok(),
                Some(200)
            );
            assert_eq!(
                srv.received_of("/post3"),
                vec![Received {
                    conn: 2,
                    path: "/post3".into()
                }],
                "the dropped request's connection must not be reused"
            );
            pool.close();
            srv.stop().await;
            assert_no_task_leak(&handle, baseline).await;
        })
    });
}

// ----- TLS -----

/// A self-signed certificate for `127.0.0.1`, generated here (never a committed key): (certificate, key).
pub(super) fn test_certificate() -> (
    rustls::pki_types::CertificateDer<'static>,
    rustls::pki_types::PrivateKeyDer<'static>,
) {
    let certified = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).unwrap();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der());
    (certified.cert.der().clone(), key.into())
}

/// A one-connection TLS server that answers one request with 200 `ok`; returns the base URL and a handle whose
/// result is the request path and the ALPN protocol the server negotiated (`None` when the handshake failed).
pub(super) async fn start_tls_server(
    cert: rustls::pki_types::CertificateDer<'static>,
    key: rustls::pki_types::PrivateKeyDer<'static>,
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> (String, JoinHandle<Option<(String, Option<Vec<u8>>)>>) {
    let mut config = rustls::ServerConfig::builder_with_provider(super::tls::ring_provider())
        .with_protocol_versions(versions)
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = loopback_url(&format!("https://{}", listener.local_addr().unwrap()));
    let task = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.ok()?;
        let tls = acceptor.accept(tcp).await.ok()?;
        let alpn = tls.get_ref().1.alpn_protocol().map(<[u8]>::to_vec);
        let mut reader = BufReader::new(tls);
        let mut line = String::new();
        reader.read_line(&mut line).await.ok()?;
        let path = line.split_whitespace().nth(1)?.to_owned();
        let mut length = 0usize;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).await.ok()?;
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                if name.trim().eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().ok()?;
                }
            }
        }
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body).await.ok()?;
        reader
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .await
            .ok()?;
        reader.get_mut().flush().await.ok()?;
        Some((path, alpn))
    });
    (base, task)
}

/// One round trip over rustls, trusting a test certificate added through `extra_roots`; the client offers
/// `http/1.1` only, so a server that also offers `h2` negotiates `http/1.1`.
#[tokio::test]
async fn tls_round_trip() {
    for versions in [
        &[&rustls::version::TLS13][..],
        &[&rustls::version::TLS12][..],
    ] {
        let (cert, key) = test_certificate();
        let (base, server) = start_tls_server(cert.clone(), key, versions).await;
        let pool = Pool::new(settings(), Arc::new(TcpTlsConnect::new(&[cert]).unwrap()));
        let sent = send_write(&pool, &format!("{base}/tls")).await;
        let response = sent.result.expect("the TLS round trip must succeed");
        assert_eq!(response.status(), 200);
        assert_eq!(response.body().as_ref(), b"ok");
        let (path, alpn) = server.await.unwrap().expect("the server saw the request");
        assert_eq!(path, "/tls");
        assert_eq!(alpn.as_deref(), Some(&b"http/1.1"[..]));
        pool.close();
    }
}

/// Without the test certificate the handshake fails inside the connect phase: nothing handed off, nothing sent.
#[tokio::test]
async fn tls_untrusted_certificate_fails_before_hand_off() {
    let (cert, key) = test_certificate();
    let (base, server) = start_tls_server(cert, key, &[&rustls::version::TLS13]).await;
    let pool = tcp_pool();
    let sent = send_write(&pool, &format!("{base}/tls")).await;
    assert_eq!(sent.phase(), Some(Phase::Connect), "{}", sent.describe());
    assert!(!sent.handed_off);
    assert_eq!(server.await.unwrap(), None);
    pool.close();
}

// ----- a connector that hides a dead idle connection from hyper -----

/// Wraps the real connector; each connection holds a read error or end of stream back until the next write.
pub(super) struct HoldReadErrors(pub(super) TcpTlsConnect);

impl Connect for HoldReadErrors {
    fn connect<'a>(
        &'a self,
        authority: &'a http::uri::Authority,
        tls: bool,
    ) -> BoxFuture<'a, io::Result<BoxedIo>> {
        Box::pin(async move {
            let inner = self.0.connect(authority, tls).await?;
            let io: BoxedIo = Box::new(HoldReadErrorsIo {
                inner,
                held: false,
                read_waker: None,
            });
            Ok(io)
        })
    }
}

struct HoldReadErrorsIo {
    inner: BoxedIo,
    /// A read error or end of stream was seen and not yet passed on.
    held: bool,
    read_waker: Option<Waker>,
}

impl AsyncRead for HoldReadErrorsIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.held {
            self.read_waker = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let before = buf.filled().len();
        match Pin::new(&mut self.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) if buf.filled().len() == before && buf.remaining() > 0 => {
                self.held = true;
                self.read_waker = Some(cx.waker().clone());
                Poll::Pending
            }
            Poll::Ready(Err(_)) => {
                self.held = true;
                self.read_waker = Some(cx.waker().clone());
                Poll::Pending
            }
            other => other,
        }
    }
}

impl HoldReadErrorsIo {
    /// After a write attempt, the held read result is passed on (the next read sees it again from the socket).
    fn release(&mut self) {
        if self.held {
            self.held = false;
            if let Some(w) = self.read_waker.take() {
                w.wake();
            }
        }
    }
}

impl AsyncWrite for HoldReadErrorsIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.release();
        r
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        self.release();
        r
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

fn assert_send<F: Future + Send>(_: &F) {}

/// The clients built on the pool are `Send + Sync`, so the `send` future must be `Send` and the pool `Sync`.
#[tokio::test]
async fn send_future_is_send_and_pool_is_sync() {
    fn assert_sync<T: Sync + Send>(_: &T) {}
    let pool = tcp_pool();
    assert_sync(&pool);
    let fut = pool.send(
        post("http://127.0.0.1:9/never"),
        SendOptions {
            state_changing: true,
            on_handed_off: None,
        },
    );
    assert_send(&fut);
    drop(fut);
    pool.close();
}
