# Latency

The network and TradeSmart's own processing dominate an order's latency (milliseconds, against the microseconds
measured below for the SDK's own share), and TradeSmart accepts 10 orders a second
without an exchange-approved algo ID. This SDK cannot make either faster. What it does is keep its own share of a
tick-to-order path small, and measure it. This page says what is measured, how, and where the numbers stop meaning anything.

## What the SDK does for you

- **Warm connections.** Connections are pooled per client and reused. The first call opens one (TCP and TLS); later
  calls reuse it. Make one cheap read at start-up (`profile()`) so your first order does not pay for the handshake, and
  keep `keepalive_expiry` (default 50 s) shorter than whatever idle time the network path between you and TradeSmart
  tolerates: a connection that went stale is discarded, and an order sent on it is an unknown outcome, not a retry.
  A pooled connection is also **replaced once it is 10 minutes old**, even in steady use: whichever call takes it next,
  possibly an order, opens a new one and pays a new DNS lookup, TCP connect and TLS handshake (several round trips
  over the internet). If that connect fails, the call fails with nothing sent (an order's outcome line says
  `not_sent`; the SDK never sends it again by itself). A strategy that places orders only on signals can take that cost
  off the order path with a cheap read on a timer, such as `profile()` every 30 seconds (shorter than
  `keepalive_expiry`): the reads keep a connection warm and, most of the time, are the calls that pay for its
  replacement. An order that comes right after a connection reached its age can still pay it.
- **Build one client and keep it.** Building a client loads the platform's root certificates, about 10 million
  instructions; it is not an order-path cost, but do it once at start-up, never per order.
- **No work when logging is off.** A filtered-out `tracing` event costs a cached check; the benchmarks pin zero
  allocations.
- **No allocation to decode a price tick.** A touchline or depth message shares the received frame's memory.

## Settings that matter

| Setting | Why |
| --- | --- |
| `rate_limit_mode = RateLimitMode::Raise` | The default `Wait` sleeps (up to `order_rate_limit_max_wait`, 1 s) when a window is full. A strategy that would rather skip a stale order than send it late sets `Raise`: the call returns `Error::RateLimit` at once and sends nothing. |
| `order_rate_limit_per_second` | 10 without an `algo_id`; up to 30 with an exchange-approved one (`algo_id`). |
| `keepalive_expiry`, `max_keepalive_connections` | How long and how many idle connections stay warm. |
| `connect_timeout`, `read_timeout` | Bound a slow call. After an order was sent a read timeout is `OrderStatusUnknown`. |

## The recommended tick-to-order pattern

Use `messages()` and await the order **inline** in your loop. There is no box, task or channel per message beyond the
stream's own queue, and one `await` is the whole path from a decoded tick to the order's hand-off:

```rust,no_run
use futures_util::StreamExt;
use tradesmart::{
    AsyncTradeSmart, AsyncTradeSmartStream, ClientConfig, Exchange, OrderType, PlaceOrderParams, Price, Product,
    RateLimitMode, ScripKey, StreamMessage, StreamOptions, TransactionType,
};

#[tokio::main]
async fn main() -> Result<(), tradesmart::Error> {
    let mut config = ClientConfig::default();
    config.rate_limit_mode = RateLimitMode::Raise; // skip rather than queue
    let client = AsyncTradeSmart::from_env(config)?;
    client.profile().await?; // warm the connection before the first tick

    let stream = AsyncTradeSmartStream::from_client(&client, StreamOptions::default())?;
    let mut messages = stream.messages();
    stream.start().await?;
    stream.subscribe_touchline(&[ScripKey::new(Exchange::Nse, "3045")]).await?;

    let mut sent = false;
    while let Some(item) = messages.next().await {
        let StreamMessage::TouchlineFeed(tick) = item? else { continue };
        // Your own signal goes here; this sketch acts once, on the first tick that carries a price.
        if sent || tick.last_price.is_none() {
            continue;
        }
        sent = true;
        {
            // TEST ACCOUNT ONLY: a limit order at a fixed price far below the market, awaited right here.
            let params = PlaceOrderParams::new(
                Exchange::Nse,
                "SBIN-EQ",
                1,
                TransactionType::Buy,
                Product::Mis,
                OrderType::Limit,
            )
            .price(Price::text("250.05"));
            match client.place_order(params).await {
                Ok(id) => println!("accepted {id}"),
                Err(e) if e.is_rate_limit() => {} // skipped on purpose
                Err(e) if e.is_order_status_unknown() => eprintln!("unknown: check orders()"),
                Err(e) => eprintln!("{e}"),
            }
        }
    }
    Ok(())
}
```

Async handlers (`on_touchline`) are the convenient form: the stream awaits them one at a time on its dispatcher task,
boxing one future per call. The blocking stream suits programs with no runtime. Both are fine for most strategies; the
`messages()` loop is the one with the least in the way.

## Runtimes

`current_thread` and multi-thread both work. A pinned `current_thread` runtime on its own core removes scheduler
hand-offs between the reader and your loop; a multi-thread runtime lets the reader, your loop and other tasks overlap.
That is reasoning, not a measurement: the benchmarks below do not compare the two runtimes. Whatever you choose, keep
work in a handler or in the `messages()` loop short, and move CPU-heavy work to `tokio::task::spawn_blocking`: a long
computation holds a worker, and on `current_thread` it holds everything.

## Head-of-line

Two places where one piece of work can make an order wait behind another:

- **The blocking client has one worker thread.** `TradeSmart` and every `TradeSmartStream` built from it run on one
  private runtime with a single worker: every blocking call, from every thread of your program, and the stream's
  reading and decoding go through it. Decoding a large reply (a few thousand orders from `orders()`, a long
  `historical_data`) occupies that worker for tens of milliseconds, and meanwhile ticks wait and other threads' orders
  are not handed to the connection. A multi-threaded strategy that cares about this uses `AsyncTradeSmart` on its own
  multi-thread runtime, or a second blocking client for the heavy reads.
- **Orders and reads share the connection slots.** A client opens at most `max_connections` (10) connections, for every
  call. While ten slow reads (`historical_data`, `option_chain_snapshot`) hold all ten, an order waits for a slot at most
  `connect_timeout` (5 s) and then fails with nothing sent, at the moment it mattered. Use one client for orders and
  another for heavy reads (two clients of one account share the account's server-side limits, not their connections or
  their client-side rate windows, so keep the reads' rate in mind), or raise `max_connections`.

## What was measured, and how

The repository's `benches/` measure the SDK's own code, never the network. Two kinds, reported separately.

**Instruction counts** (gated: `scripts/bench-check.sh` fails if one moves more than 5 % either way from the committed
baseline). Counted with callgrind through gungraun, each path run once in setup and measured once, so they do not depend
on machine load, but they do depend on the Rust toolchain and the CPU's code paths (an `x86_64` count is not an `arm64`
count). Baseline values:

| Path | Instructions |
| --- | --- |
| decode a touchline message | 16,521 |
| decode a depth message | 37,041 |
| decode an order update | 122,816 |
| hand a decoded message to one `on_touchline` handler | 9,179 |
| hand it to `on_message` and `on_touchline` | 11,744 |
| validate and encode a `PlaceOrder` body into a reused buffer | 13,953 |
| classify the `Ok` reply of a `PlaceOrder` | 8,297 |
| a whole `place_order` call over an in-memory transport answering at once (no network, no connection pool) | 34,642 |
| the stream reader's whole work on one touchline frame, up to the `messages()` loop taking the message | 34,152 |

The last two cover what the others leave out. A `place_order` call adds to the body and the reply the closed and token
checks, the rate limiter, the headers, the hand-off to the transport, the acknowledgement and the drops; only the pool and
the connection are missing (the loopback round trip below includes them). The reader's frame adds to the decode the
stream's snapshot update, the engine's lock, the option-chain checks and the queue.

**Allocations** (pinned by tests): decoding a touchline or depth message allocates **0** times; encoding a `PlaceOrder`
into a reused buffer 31; classifying its reply 22; the hand-off to one handler 1 (the boxed future) and to two 2; an
order update 207 (it still goes through a JSON tree). The engine's request body costs 4 allocations (it was 9 before the
buffer was sized in advance).

Giving a stream both `on_message` and `on_touchline` costs 2,565 more instructions (+28 %) and one more allocation than
`on_touchline` alone: the per-handler copy allocates nothing (texts share the frame); the extra allocation is the second
handler's boxed future.

**Wall clock** (criterion, a noisy machine, medians): decode of a touchline message 2.30 µs, a depth message 4.17 µs, an
order update 16.2 µs; hand-off 1.44 µs (1.35 µs with both handlers, within the noise); encode of a `PlaceOrder` body
1.61 µs; classifying the reply 0.71 µs.

**Loopback order round trip.** The SDK's `place_order` on a warm connection against a loopback server on the same
machine (plain HTTP: no TLS, no network, no broker), compared with the same request made through the bare `hyper`
connection layer the SDK's pool sits on, on a kept-alive connection. A new client is built for every 10 orders because of
the 10-a-second limit, and its first order is not timed. The SDK's own share of the round trip, as the per-call median in
three rounds run back to back, was **7.0, 10.3 and 8.1 µs**. These are numbers for this machine and this method only:
they say how much the SDK's own code adds to a request on a warm connection, not how fast an order is.

**Tick to handler, and the blocking client's hop.** With `TRADESMART_BENCH_TICKS=1` the wall-clock benchmark sends
touchline feeds one at a time from a loopback WebSocket server and times each from just before the server's send to an
`on_touchline` handler, or to a `messages()` loop, in your code: the server's send, the loopback socket, the reader, the
decode and the hand-off, including tokio's switch from the reader task to the dispatcher. 2,000 ticks per case, three
rounds; the medians:

| Runtime | Tick to `on_touchline` | Tick to `messages()` |
| --- | --- | --- |
| `current_thread` | 10.2, 10.1, 9.9 µs | 10.2, 9.9, 9.9 µs |
| multi-thread, 2 workers | 10.8, 10.5, 10.2 µs | 11.9, 11.5, 11.2 µs |

The 99th percentiles ranged from 17.8 to 418.7 µs between rounds on this busy machine: tails are not a property of the
SDK here, and are not quoted further. The same mode times 900 loopback orders from the blocking `TradeSmart` and from
`AsyncTradeSmart`; the difference of the medians, the blocking client's hop to its runtime thread and back, was 20.2,
41.6 and 5.4 µs in the three rounds. That spread is the noise of the machine, not a measurement of the hop to better
than "tens of microseconds at most".

### Caveats, plainly

- One machine: an Intel Core i7-13700K under Windows 11 with Docker Desktop 29.9.3 (WSL2, 4 vCPUs, 8 GB). It was **not
  quiet**: other builds and tests ran throughout. Medians were stable across the three rounds; tails are not, and are not
  quoted. Instruction counts are unaffected by load.
- Loopback only. A real order adds TLS, the network and TradeSmart's own processing; none of that is in these numbers.
- "The bare request" is the raw `hyper` connection layer the SDK's pool sits on, on a kept-alive connection to the same
  server. The SDK's own pooled connection is not reachable from outside, so the SDK's share includes its pool checkout
  and everything else it does around the request.
- Only the tick benchmarks use a multi-thread runtime (two workers); the others run on `current_thread`.
- The instruction counts and the wall-clock numbers were taken on different days with different loads; compare like with
  like only.
- Building a client costs about 10 million instructions (it loads the platform's native root certificates): not an
  order-path cost, but build one client and keep it.
- The benchmark build adds a dev-dependency (a hyper server) and the cfg `tradesmart_bench`, so cargo's feature
  unification means the measured binary is not byte-for-byte a user's build.
- The hand-off instruction count covers the SDK's code from the stream's sink to your handler on one thread; tokio's
  task switch between the reader and the dispatcher is not in it (the tick benchmarks above include it).
- The SDK's CPU per order is about 47,500 instructions, against about 4,000 for the bare `hyper` future: `jData`
  encoding about 7,600, validation and payload 5,800, classification 5,100, headers and token 3,500 (the bearer header is
  rebuilt on every call), the acknowledgement's model 3,500, drops 7,000, transport and pool 8,000. These are the places
  a later version can still save time.

Run the gates yourself with `sh scripts/bench-check.sh` from `sdk-rust/` in the repository's Docker setup.
