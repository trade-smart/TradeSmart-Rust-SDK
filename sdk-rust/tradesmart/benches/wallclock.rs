//! Wall-clock benchmarks (reported, not gated): the paths of `instructions.rs`, plus a loopback order
//! round trip (`place_order` to a local hyper server answering the `PlaceOrder` fixture, and back) and the bare hyper
//! round trip of the same request to the same server on a kept-alive connection. The SDK's own share of an order is
//! the difference of the two medians.
//!
//! The server runs on its own thread and runtime; the client on a current-thread runtime on the benchmark's thread.
//! A client sends at most 10 orders a second (contract §3.4), so the round trip uses a new client for every 10 orders:
//! its first order opens the connection and is not timed, the next nine are (each on the warm connection).
//!
//! With `TRADESMART_BENCH_TICKS=1` it reports instead, as p50 and p99: a tick from a loopback WebSocket server's send
//! to an `on_touchline` handler and to a `messages()` loop, one tick at a time, on a `current_thread` and a two-worker
//! multi-thread runtime (the reader-to-dispatcher task switch included), and the blocking client's `place_order`
//! round trip against the async client's (the difference is the hop to its runtime thread and back).
//!
//! Built only with `--cfg tradesmart_bench`:
//! `RUSTFLAGS="--cfg tradesmart_bench" cargo bench -p tradesmart --bench wallclock --locked`.

#[cfg(not(tradesmart_bench))]
fn main() {}

#[cfg(tradesmart_bench)]
fn main() {
    benches::run();
}

#[cfg(tradesmart_bench)]
#[allow(
    missing_docs,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::print_stdout,
    clippy::float_arithmetic
)]
mod benches {
    use std::convert::Infallible;
    use std::hint::black_box;
    use std::net::SocketAddr;
    use std::time::{Duration, Instant};

    use bytes::Bytes;
    use criterion::{BatchSize, Criterion, SamplingMode, criterion_group, criterion_main};
    use http_body_util::{BodyExt, Full};
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use rust_decimal::Decimal;
    use tokio::net::{TcpListener, TcpStream};
    use tradesmart::__bench::{
        FrameDecoder, HandOff, ReplyReader, classify_ok, decode_frame, encode_place_order,
    };
    use tradesmart::{
        AsyncTradeSmart, AsyncTradeSmartStream, ClientConfig, ClientOptions, Exchange, OrderType,
        PlaceOrderParams, Price, Product, StreamMessage, StreamOptions, TransactionType,
    };

    /// The token the benchmark clients send (synthetic).
    const TOKEN: &str = "bench-token";
    /// Orders a client may send in one second (contract §3.4); the first opens the connection.
    const ORDERS_PER_CLIENT: usize = 10;

    fn fixture_text(name: &str) -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../specifications/test-fixtures")
            .join(name);
        std::fs::read_to_string(&path).expect("fixture")
    }

    fn frame(name: &str) -> Bytes {
        let root: serde_json::Value =
            serde_json::from_str(&fixture_text("ws_messages.json")).unwrap();
        let frame = Bytes::from(serde_json::to_vec(&root[name]).unwrap());
        drop(frame.clone());
        frame
    }

    fn limit_order() -> PlaceOrderParams {
        PlaceOrderParams::new(
            Exchange::Nse,
            "TESTCO-EQ",
            1,
            TransactionType::Buy,
            Product::Mis,
            OrderType::Limit,
        )
        .price(Price::from(Decimal::new(200_005, 2)))
        .tag("t-1")
    }

    fn paths(c: &mut Criterion) {
        let mut group = c.benchmark_group("paths");
        for name in ["tf", "df", "om"] {
            let frame = frame(name);
            let mut decoder = FrameDecoder::default();
            group.bench_function(format!("decode/{name}"), |b| {
                b.iter(|| black_box(decode_frame(&mut decoder, black_box(&frame))));
            });
        }
        for (id, on_message) in [
            ("on_touchline", false),
            ("on_message_and_on_touchline", true),
        ] {
            let hand_off = HandOff::new(on_message);
            let message = decode_frame(&mut FrameDecoder::default(), &frame("tf"));
            group.bench_function(format!("hand_off/{id}"), |b| {
                b.iter_batched(
                    || message.clone(),
                    |m| black_box(hand_off.hand_off_one(m)),
                    BatchSize::SmallInput,
                );
            });
        }
        let params = limit_order();
        let mut out = Vec::new();
        group.bench_function("encode_place_order", |b| {
            b.iter(|| {
                encode_place_order(black_box(&params), &mut out).unwrap();
                black_box(out.len())
            });
        });
        let body = fixture_text("place_order_success.json").into_bytes();
        let reader = ReplyReader::default();
        group.bench_function("classify_ok", |b| {
            b.iter(|| black_box(classify_ok(&reader, black_box(&body)).unwrap()));
        });
        group.finish();
    }

    /// A loopback HTTP/1.1 server on its own thread that answers every request with `body`, keeping connections alive.
    fn server(body: Bytes) -> SocketAddr {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                tx.send(listener.local_addr().unwrap()).unwrap();
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    stream.set_nodelay(true).unwrap();
                    let body = body.clone();
                    tokio::spawn(async move {
                        let service =
                            service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                                let body = body.clone();
                                async move {
                                    // The request body is read in full, as a real server would.
                                    let _ = req.into_body().collect().await;
                                    Ok::<_, Infallible>(hyper::Response::new(Full::new(body)))
                                }
                            });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), service)
                            .await;
                    });
                }
            });
        });
        rx.recv().unwrap()
    }

    fn client(addr: SocketAddr) -> AsyncTradeSmart {
        let mut config = ClientConfig::default();
        config.base_url = format!("http://{addr}");
        AsyncTradeSmart::new(
            "BENCH01",
            ClientOptions::default().access_token(TOKEN).config(config),
        )
        .unwrap()
    }

    /// `iters` timed `place_order` round trips, nine per client after the client's untimed first order, each passed
    /// to `record` (the parameters are built before the clock starts).
    async fn place_orders(addr: SocketAddr, iters: u64, mut record: impl FnMut(Duration)) {
        let mut left = iters;
        while left > 0 {
            let client = client(addr);
            black_box(client.place_order(limit_order()).await.unwrap());
            let batch = left.min((ORDERS_PER_CLIENT - 1) as u64);
            for _ in 0..batch {
                let params = limit_order();
                let started = Instant::now();
                let id = client.place_order(params).await;
                record(started.elapsed());
                black_box(id.unwrap());
            }
            left -= batch;
            client.close().await;
        }
    }

    /// `iters` timed bare round trips, each passed to `record`.
    async fn bare_round_trips(bare: &mut Bare, iters: u64, mut record: impl FnMut(Duration)) {
        for _ in 0..iters {
            let started = Instant::now();
            let body = bare.round_trip().await;
            record(started.elapsed());
            black_box(body);
        }
    }

    /// The bare hyper round trip: the request `place_order` sends (same path, headers and body), on one kept-alive
    /// connection, its body read in full.
    struct Bare {
        sender: hyper::client::conn::http1::SendRequest<Full<Bytes>>,
        uri: hyper::Uri,
        body: Bytes,
        authorization: hyper::header::HeaderValue,
    }

    impl Bare {
        async fn connect(addr: SocketAddr) -> Self {
            let stream = TcpStream::connect(addr).await.unwrap();
            stream.set_nodelay(true).unwrap();
            let (sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
                .await
                .unwrap();
            tokio::spawn(conn);
            let mut body = Vec::new();
            encode_place_order(&limit_order(), &mut body).unwrap();
            Self {
                sender,
                uri: format!("http://{addr}/PlaceOrder").parse().unwrap(),
                body: Bytes::from(body),
                authorization: format!("Bearer {TOKEN}").parse().unwrap(),
            }
        }

        async fn round_trip(&mut self) -> Bytes {
            let request = hyper::Request::post(self.uri.clone())
                .header(hyper::header::HOST, self.uri.authority().unwrap().as_str())
                .header(
                    hyper::header::USER_AGENT,
                    concat!("tradesmart-rust/", env!("CARGO_PKG_VERSION")),
                )
                .header(hyper::header::AUTHORIZATION, self.authorization.clone())
                .body(Full::new(self.body.clone()))
                .unwrap();
            self.sender.ready().await.unwrap();
            let response = self.sender.send_request(request).await.unwrap();
            response.into_body().collect().await.unwrap().to_bytes()
        }
    }

    fn round_trips(c: &mut Criterion) {
        let addr = server(Bytes::from(
            fixture_text("place_order_success.json").trim().to_owned(),
        ));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut group = c.benchmark_group("loopback");
        group.sampling_mode(SamplingMode::Flat);
        group.sample_size(100);
        group.measurement_time(Duration::from_secs(10));
        group.bench_function("place_order", |b| {
            b.iter_custom(|iters| {
                let mut total = Duration::ZERO;
                rt.block_on(place_orders(addr, iters, |d| total += d));
                total
            });
        });
        let mut bare = rt.block_on(Bare::connect(addr));
        // Timed inside the runtime, call by call, as the orders are.
        group.bench_function("bare_hyper", |b| {
            b.iter_custom(|iters| {
                let mut total = Duration::ZERO;
                rt.block_on(bare_round_trips(&mut bare, iters, |d| total += d));
                total
            });
        });
        group.finish();
    }

    criterion_group!(latency, paths, round_trips);
    criterion_main!(latency);

    /// The comparison with the Go and Python SDKs (`TRADESMART_BENCH_COMPARE=1`; their harnesses use the same
    /// scheme): `SAMPLES` samples of `PER_SAMPLE` orders (ten clients, nine timed orders each) alternating with as
    /// many bare round trips, after one untimed sample of each; per-call median, p90, p99, and the median of the
    /// sample means, in microseconds.
    const SAMPLES: usize = 100;
    const PER_SAMPLE: u64 = 90;

    fn compare() {
        let addr = server(Bytes::from(
            fixture_text("place_order_success.json").trim().to_owned(),
        ));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut bare = rt.block_on(Bare::connect(addr));
        let (mut orders, mut bares) = (Vec::new(), Vec::new());
        rt.block_on(async {
            place_orders(addr, PER_SAMPLE, |_| ()).await;
            bare_round_trips(&mut bare, PER_SAMPLE, |_| ()).await;
            for _ in 0..SAMPLES {
                place_orders(addr, PER_SAMPLE, |d| orders.push(d)).await;
                bare_round_trips(&mut bare, PER_SAMPLE, |d| bares.push(d)).await;
            }
        });
        let order = Stats::of(&orders);
        let bare = Stats::of(&bares);
        order.print("place_order");
        bare.print("bare");
        println!(
            "compare rust share median_us={:.1} sample_mean_median_us={:.1}",
            order.median - bare.median,
            order.sample_mean_median - bare.sample_mean_median
        );
    }

    struct Stats {
        median: f64,
        p90: f64,
        p99: f64,
        sample_mean_median: f64,
    }

    impl Stats {
        fn of(calls: &[Duration]) -> Self {
            let us: Vec<f64> = calls.iter().map(|d| d.as_secs_f64() * 1e6).collect();
            let mut means: Vec<f64> = us
                .chunks(PER_SAMPLE as usize)
                .map(|c| c.iter().sum::<f64>() / c.len() as f64)
                .collect();
            let mut sorted = us;
            sorted.sort_by(f64::total_cmp);
            means.sort_by(f64::total_cmp);
            Self {
                median: quantile(&sorted, 0.5),
                p90: quantile(&sorted, 0.9),
                p99: quantile(&sorted, 0.99),
                sample_mean_median: quantile(&means, 0.5),
            }
        }

        fn print(&self, what: &str) {
            println!(
                "compare rust {what} median_us={:.1} p90_us={:.1} p99_us={:.1} sample_mean_median_us={:.1}",
                self.median, self.p90, self.p99, self.sample_mean_median
            );
        }
    }

    /// The `q` quantile of `sorted` (nearest rank).
    fn quantile(sorted: &[f64], q: f64) -> f64 {
        let rank = ((sorted.len() as f64) * q).ceil() as usize;
        sorted[rank.clamp(1, sorted.len()) - 1]
    }

    // ---- tick to handler, tick to messages(), and the blocking client's hop (`TRADESMART_BENCH_TICKS=1`) ----

    /// Ticks measured per runtime flavour and consumer, after `TICK_WARMUP` untimed ones.
    const TICKS: usize = 2000;
    const TICK_WARMUP: usize = 200;

    /// A loopback WebSocket server on its own thread: it accepts one stream, answers its login, then sends one
    /// touchline feed per message on the returned sender, reporting the instant just before each send.
    fn ws_server() -> (
        SocketAddr,
        tokio::sync::mpsc::UnboundedSender<()>,
        tokio::sync::mpsc::UnboundedReceiver<Instant>,
    ) {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let (go, mut go_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (sent_tx, sent) = tokio::sync::mpsc::unbounded_channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                addr_tx.send(listener.local_addr().unwrap()).unwrap();
                let (tcp, _) = listener.accept().await.unwrap();
                tcp.set_nodelay(true).unwrap();
                let ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                let (mut write, mut read) = ws.split();
                // The connect frame, then the acknowledgement.
                let _ = read.next().await;
                write
                    .send(Message::text(r#"{"t":"ak","uid":"BENCH01","s":"OK"}"#))
                    .await
                    .unwrap();
                // Whatever the client sends next (subscriptions, heartbeats) is read and ignored.
                tokio::spawn(async move { while read.next().await.is_some() {} });
                let mut lp = 0_u64;
                while go_rx.recv().await.is_some() {
                    lp += 1;
                    let frame = format!(r#"{{"t":"tf","e":"NSE","tk":"22","lp":"{lp}.05"}}"#);
                    let _ = sent_tx.send(Instant::now());
                    if write.send(Message::text(frame)).await.is_err() {
                        return;
                    }
                }
            });
        });
        (addr_rx.recv().unwrap(), go, sent)
    }

    fn stream_config(addr: SocketAddr) -> ClientConfig {
        let mut config = ClientConfig::default();
        config.ws_url = format!("ws://{addr}/NorenWSAPI/");
        config
    }

    /// p50 and p99 of `samples`, in microseconds.
    fn p50_p99(samples: &[Duration]) -> (f64, f64) {
        let mut us: Vec<f64> = samples.iter().map(|d| d.as_secs_f64() * 1e6).collect();
        us.sort_by(f64::total_cmp);
        (quantile(&us, 0.5), quantile(&us, 0.99))
    }

    /// From the server's send to the first line of an `on_touchline` handler, one tick at a time.
    async fn tick_to_handler() -> Vec<Duration> {
        let (addr, go, mut sent) = ws_server();
        let (seen_tx, mut seen) = tokio::sync::mpsc::unbounded_channel::<Instant>();
        let options = StreamOptions::default()
            .access_token(TOKEN)
            .config(stream_config(addr))
            .on_touchline(move |msg: StreamMessage| {
                let at = Instant::now();
                let seen_tx = seen_tx.clone();
                async move {
                    black_box(msg);
                    let _ = seen_tx.send(at);
                }
            });
        let stream = AsyncTradeSmartStream::new("BENCH01", options).unwrap();
        stream.start().await.unwrap();
        let mut out = Vec::with_capacity(TICKS);
        for i in 0..TICK_WARMUP + TICKS {
            go.send(()).unwrap();
            let at = seen.recv().await.unwrap();
            let from = sent.recv().await.unwrap();
            if i >= TICK_WARMUP {
                out.push(at.saturating_duration_since(from));
            }
        }
        stream.close().await;
        out
    }

    /// From the server's send to the `messages()` loop receiving the tick, one tick at a time.
    async fn tick_to_messages() -> Vec<Duration> {
        use futures_util::StreamExt;

        let (addr, go, mut sent) = ws_server();
        let options = StreamOptions::default()
            .access_token(TOKEN)
            .config(stream_config(addr));
        let stream = AsyncTradeSmartStream::new("BENCH01", options).unwrap();
        let mut messages = stream.messages();
        stream.start().await.unwrap();
        let mut out = Vec::with_capacity(TICKS);
        let mut i = 0;
        while i < TICK_WARMUP + TICKS {
            go.send(()).unwrap();
            let msg = messages.next().await.unwrap().unwrap();
            let at = Instant::now();
            if !matches!(msg, StreamMessage::TouchlineFeed(_)) {
                continue;
            }
            let from = sent.recv().await.unwrap();
            if i >= TICK_WARMUP {
                out.push(at.saturating_duration_since(from));
            }
            i += 1;
        }
        stream.close().await;
        out
    }

    /// `iters` timed `place_order` round trips on the blocking client, nine per client after its untimed first order.
    fn blocking_place_orders(addr: SocketAddr, iters: usize) -> Vec<Duration> {
        let mut out = Vec::with_capacity(iters);
        while out.len() < iters {
            let mut config = ClientConfig::default();
            config.base_url = format!("http://{addr}");
            let client = tradesmart::TradeSmart::new(
                "BENCH01",
                ClientOptions::default().access_token(TOKEN).config(config),
            )
            .unwrap();
            black_box(client.place_order(limit_order()).unwrap());
            for _ in 0..ORDERS_PER_CLIENT - 1 {
                let params = limit_order();
                let started = Instant::now();
                let id = client.place_order(params);
                out.push(started.elapsed());
                black_box(id.unwrap());
            }
            client.close();
        }
        out
    }

    fn ticks() {
        for (flavour, threaded) in [("current_thread", false), ("multi_thread", true)] {
            let rt = if threaded {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .unwrap()
            } else {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
            };
            let (p50, p99) = p50_p99(&rt.block_on(tick_to_handler()));
            println!("ticks rust {flavour} tick_to_handler p50_us={p50:.1} p99_us={p99:.1}");
            let (p50, p99) = p50_p99(&rt.block_on(tick_to_messages()));
            println!("ticks rust {flavour} tick_to_messages p50_us={p50:.1} p99_us={p99:.1}");
        }
        let addr = server(Bytes::from(
            fixture_text("place_order_success.json").trim().to_owned(),
        ));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let n = 900;
        let mut asynchronous = Vec::with_capacity(n);
        rt.block_on(place_orders(addr, 90, |_| ()));
        rt.block_on(place_orders(addr, n as u64, |d| asynchronous.push(d)));
        black_box(blocking_place_orders(addr, 90));
        let blocking = blocking_place_orders(addr, n);
        let (a50, a99) = p50_p99(&asynchronous);
        let (b50, b99) = p50_p99(&blocking);
        println!("ticks rust place_order async p50_us={a50:.1} p99_us={a99:.1}");
        println!("ticks rust place_order blocking p50_us={b50:.1} p99_us={b99:.1}");
        println!("ticks rust blocking_hop p50_us={:.1}", b50 - a50);
    }

    pub(crate) fn run() {
        if std::env::var_os("TRADESMART_BENCH_COMPARE").is_some() {
            compare();
        } else if std::env::var_os("TRADESMART_BENCH_TICKS").is_some() {
            ticks();
        } else {
            main();
        }
    }
}
