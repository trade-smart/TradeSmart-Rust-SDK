//! An order future dropped at every await point, over the real pool and an in-memory
//! HTTP/1.1 server on paused time. Each point wraps one order in `tokio::time::timeout` set to fire there: during the
//! rate-limit wait, the pool wait or the connect nothing is sent and no outcome line is logged; after the hand-off
//! exactly one `unknown` line and one WARNING are logged and the request reached the server once. Each time, the next
//! order on the same client goes through.
//!
//! The orders are real `place_order` calls (valid parameters, so each reaches the engine).

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use http::uri::Authority;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::mpsc;

use super::params::PlaceOrderParams;
use super::{AsyncTradeSmart, ClientOptions, RequestOptions};
use crate::config::ClientConfig;
use crate::error::Error;
use crate::models::{Exchange, OrderType, Product, TransactionType};
use crate::net::connect::{BoxedIo, Connect};
use crate::net::transport::HttpTransport;
use crate::payload::Payload;
use crate::price::Price;
use crate::testsupport::{LogBuf, capture_logs, logged, test_env};

/// A connector of in-memory connections; the next connect can be made to hang forever.
struct HangingConnect {
    servers: mpsc::UnboundedSender<DuplexStream>,
    connects: AtomicUsize,
    hang_next: AtomicBool,
}

impl Connect for HangingConnect {
    fn connect<'a>(&'a self, _: &'a Authority, _: bool) -> BoxFuture<'a, io::Result<BoxedIo>> {
        Box::pin(async move {
            self.connects.fetch_add(1, Ordering::SeqCst);
            if self.hang_next.swap(false, Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            let (client, server) = tokio::io::duplex(64 * 1024);
            self.servers
                .send(server)
                .map_err(|_| io::Error::new(io::ErrorKind::ConnectionRefused, "no server"))?;
            let io: BoxedIo = Box::new(client);
            Ok(io)
        })
    }
}

/// The in-memory server: records each request's path, answers it at once unless told to hold it.
#[derive(Clone, Default)]
struct Server {
    paths: Arc<Mutex<Vec<String>>>,
    hold: Arc<Mutex<VecDeque<bool>>>,
}

impl Server {
    fn paths(&self) -> Vec<String> {
        self.paths.lock().unwrap().clone()
    }

    /// The next request is never answered.
    fn hold_next(&self) {
        self.hold.lock().unwrap().push_back(true);
    }

    async fn serve(self, mut stream: DuplexStream) {
        let mut buf = Vec::new();
        loop {
            let head_end = loop {
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
                let mut chunk = [0u8; 1024];
                let n = stream.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                buf.extend_from_slice(&chunk[..n]);
            };
            let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
            let length: usize = head
                .to_ascii_lowercase()
                .lines()
                .find_map(|l| {
                    l.strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap())
                })
                .unwrap_or(0);
            while buf.len() < head_end + length {
                let mut chunk = [0u8; 1024];
                let n = stream.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            buf.drain(..head_end + length);
            let path = head.split_whitespace().nth(1).unwrap().to_owned();
            self.paths.lock().unwrap().push(path.clone());
            if self.hold.lock().unwrap().pop_front().unwrap_or(false) {
                std::future::pending::<()>().await;
            }
            let body = if path.ends_with("/PlaceOrder") {
                r#"{"stat":"Ok","norenordno":"26111000000001"}"#
            } else {
                r#"{"stat":"Ok"}"#
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            if stream.write_all(reply.as_bytes()).await.is_err() {
                return;
            }
        }
    }
}

struct Rig {
    client: AsyncTradeSmart,
    connector: Arc<HangingConnect>,
    server: Server,
    logs: LogBuf,
}

impl Rig {
    fn new(config: ClientConfig, logs: LogBuf) -> Self {
        let (servers, mut incoming) = mpsc::unbounded_channel();
        let connector = Arc::new(HangingConnect {
            servers,
            connects: AtomicUsize::new(0),
            hang_next: AtomicBool::new(false),
        });
        let server = Server::default();
        tokio::spawn({
            let server = server.clone();
            async move {
                while let Some(stream) = incoming.recv().await {
                    tokio::spawn(server.clone().serve(stream));
                }
            }
        });
        let transport = Arc::new(HttpTransport::new(&config, connector.clone()));
        let options = ClientOptions::default()
            .config(config)
            .access_token("synthetic-token-0001");
        let client =
            AsyncTradeSmart::with_deps("SYNTH01", options, transport, Arc::new(test_env()))
                .unwrap();
        Self {
            client,
            connector,
            server,
            logs,
        }
    }

    fn connects(&self) -> usize {
        self.connector.connects.load(Ordering::SeqCst)
    }

    async fn order(&self) -> Result<String, Error> {
        let params = PlaceOrderParams::new(
            Exchange::Nse,
            "TESTCO-EQ",
            1,
            TransactionType::Buy,
            Product::Cnc,
            OrderType::Limit,
        )
        .price(Price::text("100.05"));
        self.client.place_order(params).await
    }

    /// The order, dropped by a 500 ms timeout.
    async fn dropped_order(&self) {
        let r = tokio::time::timeout(Duration::from_millis(500), self.order()).await;
        assert!(r.is_err(), "the order finished before the timeout: {r:?}");
    }

    fn orders_log(&self) -> (Vec<String>, Vec<String>) {
        let text = self.logs.text();
        (
            logged(&text, "INFO", "tradesmart.orders"),
            logged(&text, "WARN", "tradesmart.orders"),
        )
    }

    fn placed(&self) -> usize {
        self.server
            .paths()
            .iter()
            .filter(|p| p.ends_with("/PlaceOrder"))
            .count()
    }
}

fn config() -> ClientConfig {
    ClientConfig {
        base_url: "http://127.0.0.1:1/api".to_owned(),
        ..ClientConfig::default()
    }
}

fn paused<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(f)
}

/// Asserts that the order log holds only `accepted` lines, `n` of them.
fn only_accepted(rig: &Rig, n: usize) {
    let (info, warn) = rig.orders_log();
    assert_eq!(info.len(), n, "{info:?}");
    assert!(
        info.iter()
            .all(|l| l.starts_with("PlaceOrder accepted order_id=26111000000001 in ")),
        "{info:?}"
    );
    assert!(warn.is_empty(), "{warn:?}");
}

#[test]
fn dropped_during_the_rate_limit_wait_sends_nothing_and_logs_nothing() {
    let (logs, _guard) = capture_logs();
    paused(async {
        let rig = Rig::new(
            ClientConfig {
                order_rate_limit_per_second: 1,
                ..config()
            },
            logs,
        );
        rig.order().await.unwrap();
        // The second order waits about a second for the per-second window: dropped there.
        rig.dropped_order().await;
        assert_eq!(rig.placed(), 1);
        only_accepted(&rig, 1);
        // The next order waits out the window and goes through.
        rig.order().await.unwrap();
        assert_eq!(rig.placed(), 2);
        only_accepted(&rig, 2);
    });
}

#[test]
fn dropped_during_the_pool_wait_sends_nothing_and_logs_nothing() {
    let (logs, _guard) = capture_logs();
    paused(async {
        let rig = Rig::new(
            ClientConfig {
                max_connections: 1,
                max_keepalive_connections: 1,
                ..config()
            },
            logs,
        );
        // A read holds the only connection.
        rig.server.hold_next();
        let busy = tokio::spawn({
            let c = rig.client.clone();
            async move {
                c.request("Limits", Payload::new(), RequestOptions::read())
                    .await
            }
        });
        while rig.server.paths().is_empty() {
            tokio::task::yield_now().await;
        }
        rig.dropped_order().await;
        assert_eq!(rig.placed(), 0);
        assert_eq!(rig.connects(), 1);
        only_accepted(&rig, 0);
        // The read gives up its connection; the next order opens a new one.
        busy.abort();
        let _ = busy.await;
        rig.order().await.unwrap();
        assert_eq!(rig.placed(), 1);
        assert_eq!(rig.connects(), 2);
        only_accepted(&rig, 1);
    });
}

#[test]
fn dropped_during_the_connect_sends_nothing_and_logs_nothing() {
    let (logs, _guard) = capture_logs();
    paused(async {
        let rig = Rig::new(config(), logs);
        rig.connector.hang_next.store(true, Ordering::SeqCst);
        rig.dropped_order().await;
        assert_eq!(rig.connects(), 1);
        assert!(rig.server.paths().is_empty());
        only_accepted(&rig, 0);
        rig.order().await.unwrap();
        assert_eq!(rig.placed(), 1);
        only_accepted(&rig, 1);
    });
}

#[test]
fn dropped_after_the_hand_off_logs_one_unknown_line_and_never_resends() {
    let (logs, _guard) = capture_logs();
    paused(async {
        let rig = Rig::new(config(), logs);
        rig.server.hold_next();
        rig.dropped_order().await;
        assert_eq!(rig.placed(), 1);
        let (info, warn) = rig.orders_log();
        assert_eq!(info.len(), 1, "{info:?}");
        assert!(
            info[0].starts_with("PlaceOrder unknown order_id=- in "),
            "{info:?}"
        );
        assert_eq!(warn, ["PlaceOrder: outcome unknown - check orders()"]);
        // Never resent; the held connection is discarded and the next order opens a new one.
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(rig.placed(), 1);
        rig.order().await.unwrap();
        assert_eq!(rig.placed(), 2);
        assert_eq!(rig.connects(), 2);
        let (info, warn) = rig.orders_log();
        assert_eq!(info.len(), 2, "{info:?}");
        assert!(
            info[1].starts_with("PlaceOrder accepted order_id=26111000000001 in "),
            "{info:?}"
        );
        assert_eq!(warn.len(), 1);
    });
}

#[test]
fn the_sdks_read_timeout_after_the_hand_off_is_unknown_with_its_source() {
    let (logs, _guard) = capture_logs();
    paused(async {
        let rig = Rig::new(
            ClientConfig {
                read_timeout: Duration::from_secs(1),
                ..config()
            },
            logs,
        );
        rig.server.hold_next();
        let err = rig.order().await.unwrap_err();
        assert!(err.is_order_status_unknown(), "{err}");
        assert!(std::error::Error::source(&err).is_some());
        assert_eq!(rig.placed(), 1);
        let (info, warn) = rig.orders_log();
        assert!(
            info[0].starts_with("PlaceOrder unknown order_id=- in "),
            "{info:?}"
        );
        assert_eq!(
            warn,
            ["PlaceOrder: order status unknown; check orders() before acting"]
        );
        rig.order().await.unwrap();
        assert_eq!(rig.placed(), 2);
    });
}
