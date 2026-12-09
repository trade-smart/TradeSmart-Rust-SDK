//! Several clients for several accounts in one process, orders from many tasks at once, on a
//! multi-thread runtime over one loopback server. Each client keeps its own rate windows, pool and token: one
//! account's 11th order within a second waits while the other's go through, and every request carries its own
//! client's token.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};

use super::params::PlaceOrderParams;
use super::{AsyncTradeSmart, ClientOptions, RequestOptions};
use crate::config::ClientConfig;
use crate::models::{Exchange, OrderType, Product, TransactionType};
use crate::payload::Payload;
use crate::price::Price;
use crate::testsupport::{assert_no_task_leak, loopback_url};

/// One request as the server saw it.
#[derive(Debug, Clone)]
struct Seen {
    at: Instant,
    path: String,
    authorization: String,
    body: String,
}

struct Server {
    base: String,
    seen: Arc<Mutex<Vec<Seen>>>,
    task: JoinHandle<()>,
}

impl Server {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = loopback_url(&format!("http://{}", listener.local_addr().unwrap()));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let task = tokio::spawn({
            let seen = seen.clone();
            async move {
                let mut conns = JoinSet::new();
                while let Ok((stream, _)) = listener.accept().await {
                    conns.spawn(serve(stream, seen.clone()));
                }
            }
        });
        Self { base, seen, task }
    }

    async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

async fn serve(stream: TcpStream, seen: Arc<Mutex<Vec<Seen>>>) {
    let mut reader = BufReader::new(stream);
    loop {
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).await.unwrap_or(0) == 0 {
            return;
        }
        let path = request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or("")
            .to_owned();
        let (mut length, mut authorization) = (0usize, String::new());
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                return;
            }
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.trim_end().split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap();
                } else if name.eq_ignore_ascii_case("authorization") {
                    authorization = value.trim().to_owned();
                }
            }
        }
        let mut body = vec![0u8; length];
        if reader.read_exact(&mut body).await.is_err() {
            return;
        }
        seen.lock().unwrap().push(Seen {
            at: Instant::now(),
            path,
            authorization,
            body: String::from_utf8(body).unwrap(),
        });
        let answer = r#"{"stat":"Ok","norenordno":"26111000000001"}"#;
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{answer}",
            answer.len()
        );
        if reader.get_mut().write_all(reply.as_bytes()).await.is_err() {
            return;
        }
    }
}

/// The `uid` of a `jData` body.
fn uid(body: &str) -> &str {
    let start = body.find(r#""uid":""#).unwrap() + 7;
    let len = body[start..].find('"').unwrap();
    &body[start..start + len]
}

const ORDERS: usize = 11;
const TASKS: usize = 8;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_clients_keep_their_own_rate_windows_pools_and_tokens() {
    let handle = tokio::runtime::Handle::current();
    let baseline = handle.metrics().num_alive_tasks();
    let server = Server::start().await;
    let config = ClientConfig {
        base_url: format!("{}/api", server.base),
        ..ClientConfig::default()
    };
    let a = AsyncTradeSmart::new(
        "CLIENTA",
        ClientOptions::default()
            .config(config.clone())
            .access_token("token-a"),
    )
    .unwrap();
    let b = AsyncTradeSmart::new(
        "CLIENTB",
        ClientOptions::default()
            .config(config)
            .access_token("token-b"),
    )
    .unwrap();

    let mut tasks = JoinSet::new();
    for client in [&a, &b] {
        for t in 0..TASKS {
            // Each task owns a clone; the orders of a client are spread over its 8 tasks.
            let c = client.clone();
            tasks.spawn(async move {
                for k in (t..ORDERS).step_by(TASKS) {
                    // Half through the typed call, half through `request()`: one rate window per client.
                    if k % 2 == 0 {
                        let params = PlaceOrderParams::new(
                            Exchange::Nse,
                            "TESTCO-EQ",
                            1,
                            TransactionType::Buy,
                            Product::Cnc,
                            OrderType::Limit,
                        )
                        .price(Price::from(100))
                        .tag(format!("order-{k}"));
                        c.place_order(params).await.unwrap();
                    } else {
                        let payload = Payload::new()
                            .with("exch", "NSE")
                            .with("remarks", format!("order-{k}"));
                        c.request("placeorder", payload, RequestOptions::write())
                            .await
                            .unwrap();
                    }
                }
            });
        }
    }
    while let Some(done) = tasks.join_next().await {
        done.unwrap();
    }

    let seen = server.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2 * ORDERS);
    for (id, token) in [("CLIENTA", "token-a"), ("CLIENTB", "token-b")] {
        let mut mine: Vec<&Seen> = seen.iter().filter(|s| uid(&s.body) == id).collect();
        assert_eq!(mine.len(), ORDERS, "{id}");
        for s in &mine {
            assert!(s.path.ends_with("/api/PlaceOrder"), "{s:?}");
            assert_eq!(
                s.authorization,
                format!("Bearer {token}"),
                "{id}: a request with another client's token"
            );
        }
        mine.sort_by_key(|s| s.at);
        let first = mine[0].at;
        // Ten orders in the client's first second, the eleventh after it: the per-second window of this client.
        assert!(
            mine[9].at - first < Duration::from_millis(900),
            "{id}: 10th at {:?}",
            mine[9].at - first
        );
        assert!(
            mine[10].at - first >= Duration::from_millis(800),
            "{id}: 11th at {:?}",
            mine[10].at - first
        );
    }
    // Both clients' first ten went through before either client's eleventh: the windows are not shared.
    let tenth = |id: &str| {
        let mut at: Vec<Instant> = seen
            .iter()
            .filter(|s| uid(&s.body) == id)
            .map(|s| s.at)
            .collect();
        at.sort();
        (at[9], at[10])
    };
    let (a10, a11) = tenth("CLIENTA");
    let (b10, b11) = tenth("CLIENTB");
    assert!(a10.max(b10) < a11.min(b11));

    a.close().await;
    b.close().await;
    server.stop().await;
    drop((a, b));
    assert_no_task_leak(&handle, baseline).await;
}
