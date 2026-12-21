# TradeSmart SDK for Rust

[![docs.rs](https://img.shields.io/docsrs/tradesmart)](https://docs.rs/tradesmart)

TradeSmart's official SDK for the [TradeSmart API V2](https://apidocs.tradesmartonline.in/v2/), for Rust 1.85 or
newer, built on tokio (tested on Linux; Windows is cross-compiled, and native Windows and macOS runs come with the
public repository's CI). Log in once a day, read your account, find instruments, place and manage orders, and stream
live prices and order updates, from an async program or from a plain blocking one.

> **Version 2.4.0. TradeSmart SDK behaviour 2.0 — full.** Everything the shared behaviour contract
> defines is implemented and passes the shared conformance vectors: REST calls, orders with GTT and OCO, sliced
> orders, the script master, the live stream and live option chains, option Greeks, option-chain analytics, an offline
> broker for tests (feature `testing`) and the `tradesmart` login command (`cargo install tradesmart-cli`). Trading
> involves real money: read the
> [Orders guide](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/orders.md) before
> sending anything that changes state, and try your program in the
> [sandbox](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/sandbox.md) first.

## What you get

- **Two clients, one behaviour:** `AsyncTradeSmart` (async, tokio) and `TradeSmart` (blocking, feature `blocking`, on by
  default) have the same flat methods and both are `Send + Sync + Clone`; a clone shares the connection pool, rate
  limiter and token, so one client serves many tasks.
- **Orders:** place, modify, cancel and exit; large orders sent in slices; GTT and OCO orders. An order is never
  retried automatically, and an unclear outcome is reported (`Error::OrderStatusUnknown`), not guessed.
- **Market data:** instrument search, the script master, quotes, candles and option chains.
- **Live streaming:** prices and order updates over a WebSocket that reconnects and resubscribes by itself, with async
  handlers or as a `futures` stream (`messages()`), and live option chains kept current by touchline ticks.
- **Option Greeks:** Black-76 and Black-Scholes-Merton prices and Greeks, implied volatility and the expiry-day rules
  (`tradesmart::greeks`), computed in your process; a result never holds NaN or an infinity. `option_greeks` on the
  client does it for an option by its trading symbol: the script master, the underlying future and the quotes it
  needs.
- **Option-chain analytics:** put-call ratio, max pain and open-interest buildup (`tradesmart::analytics`), in exact
  decimals, computed in your process; `option_chain_snapshot` and `buildup` on the client fetch their inputs.
- **Exact numbers:** prices and money are `rust_decimal::Decimal`, never a float (the Greeks are float maths on
  purpose); a price read from a reply goes back on
  the wire with the same digits. Absent values are `Option`.
- **Offline testing** (feature `testing`): `tradesmart::testing::OfflineBroker`, a local server that your tests drive
  (orders, fills, GTT and OCO, market data, ticks, failure and stream drills), talked to by the SDK's real clients and
  streams.
- **Several accounts in one process:** each client keeps its own token, rate limits, connections and log fields.
- **The sandbox:** one switch (`config.environment = Some(Environment::Sandbox)` or `TRADESMART_ENVIRONMENT=sandbox`) runs
  the same program against TradeSmart's test environment, with its own login (`tradesmart login --sandbox`), files and
  variables ([The sandbox](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/sandbox.md)).
- **No hidden global state:** the SDK never installs a `tracing` subscriber, a rustls provider, a panic hook or a signal
  handler, and its logging costs a cached check when nobody listens.

> **Logging note:** the WebSocket library under the stream (`tungstenite`) logs every frame at TRACE through the `log`
> crate, including the stream's connect frame, which carries your access token. If your program collects `log` records,
> keep the targets `tungstenite` and `tokio_tungstenite` off (for example
> `RUST_LOG=info,tungstenite=off,tokio_tungstenite=off`, or a filter that lists only the `tradesmart*` targets). A
> stream that starts while they are on at TRACE logs one WARNING on `tradesmart.stream` saying so; see
> [Logging](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/logging.md).

## Install

```sh
cargo add tradesmart
cargo add tokio --features macros,rt-multi-thread,signal
cargo add futures-util   # only for the stream examples below
```

Your own dependency audit (`cargo audit`, `cargo deny`) will list advisories in `zip`, whose fixes need Rust 1.88 or
newer; they do not apply here (the SDK reads the script-master archive by index and never extracts it), as
[Versioning](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/versioning.md#rust-versions)
explains.

You also need a TradeSmart API app (free, self-service on the TradeSmart web platform's API Dashboard): its **App
Key** (shown as "App ID"), **Secret Key**, your **Client ID**, the Redirect URL `http://127.0.0.1:8080/callback` and
your static IP. Step by step:
[Get API access](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/getting-started.md#1-get-api-access).

No TradeSmart account yet? [Open one online](https://signup.tradesmartonline.in/?utm_source=RustSDK&utm_medium=Organic&utm_campaign=SDK_Open_Demat&utm_content=registry&channel=Organic&platform=web).

## Quick start

Log in once a day (the token is valid until 06:00 IST) with the login command, which saves the login where `from_env`
finds it (any TradeSmart SDK's login command saves the same login), or set `TRADESMART_CLIENT_ID` and
`TRADESMART_ACCESS_TOKEN`:

```sh
cargo install tradesmart-cli
tradesmart login
```

The
[Login command](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/login.md) page has
every option. The
[Getting started](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/getting-started.md#3-log-in-once-a-day)
page and the `login` example show the browser flow from your own program. Then:

```rust,no_run
use tradesmart::{AsyncTradeSmart, ClientConfig};

#[tokio::main]
async fn main() -> Result<(), tradesmart::Error> {
    // The saved login or the TRADESMART_* variables; no keys in your code.
    let client = AsyncTradeSmart::from_env(ClientConfig::default())?;

    let profile = client.profile().await?;
    let limits = client.margins().await?;
    if let Some(id) = &profile.user_id {
        println!("user {id}");
    }
    if let Some(cash) = limits.cash {
        println!("cash {cash}"); // a Decimal; None when TradeSmart sent none
    }
    client.close().await;
    Ok(())
}
```

An order, on a **test account** with a limit price far from the market. TradeSmart refuses a limit price outside the
day's price band, so this one is expected to come back as `Error::PriceBand` (a rejection: nothing rests); a price
inside the band rests until you cancel it:

```rust,no_run
use tradesmart::{
    AsyncTradeSmart, ClientConfig, Exchange, OrderType, PlaceOrderParams, Price, Product, TransactionType,
};

#[tokio::main]
async fn main() -> Result<(), tradesmart::Error> {
    let client = AsyncTradeSmart::from_env(ClientConfig::default())?;

    let params = PlaceOrderParams::new(
        Exchange::Nse,
        "SBIN-EQ",
        1,
        TransactionType::Buy,
        Product::Cnc,
        OrderType::Limit,
    )
    .price(Price::text("250.05")) // far below the market: expect the price-band refusal
    .tag("quickstart-0001");

    match client.place_order(params).await {
        Ok(order_id) => println!("accepted: {order_id}"), // accepted is not filled
        Err(e @ tradesmart::Error::PriceBand(_)) => eprintln!("refused by the price band, as expected: {e}"),
        Err(e) if e.is_order_status_unknown() => {
            // It may exist: look up the tag in client.orders() and never send it again blindly.
            eprintln!("outcome unknown: check the order book");
        }
        Err(e) => return Err(e),
    }
    client.close().await;
    Ok(())
}
```

The same program without an async runtime uses the blocking client, whose methods have the same names and arguments:

```rust,no_run
use tradesmart::{ClientConfig, Exchange, TradeSmart};

fn main() -> Result<(), tradesmart::Error> {
    let client = TradeSmart::from_env(ClientConfig::default())?;
    let quote = client.quote(Exchange::Nse, "22")?;
    println!("{:?}", quote.last_price);
    client.close(); // joins the client's own runtime thread
    Ok(())
}
```

Live prices, with a handler (the stream awaits async handlers one at a time on its own task, so a handler may `.await`
client calls):

```rust,no_run
use tradesmart::{AsyncTradeSmartStream, Exchange, ScripKey, StreamMessage, StreamOptions};

#[tokio::main]
async fn main() -> Result<(), tradesmart::Error> {
    let options = StreamOptions::default().on_touchline(|msg: StreamMessage| async move {
        if let StreamMessage::TouchlineFeed(tick) = msg {
            println!("{:?} {:?}", tick.tradingsymbol, tick.last_price);
        }
    });
    let stream = AsyncTradeSmartStream::from_env(options)?;
    stream.start().await?; // returns once CONNECTED
    stream.subscribe_touchline(&[ScripKey::new(Exchange::Nse, "22")]).await?;
    tokio::signal::ctrl_c().await.ok();
    stream.close().await;
    Ok(())
}
```

and as a `futures` stream, the loop the latency guide recommends for tick-to-order code:

```rust,no_run
use futures_util::StreamExt;
use tradesmart::{AsyncTradeSmartStream, Exchange, ScripKey, StreamMessage, StreamOptions};

#[tokio::main]
async fn main() -> Result<(), tradesmart::Error> {
    let stream = AsyncTradeSmartStream::from_env(StreamOptions::default())?;
    let mut messages = stream.messages(); // one consumer at a time
    stream.start().await?;
    stream.subscribe_touchline(&[ScripKey::new(Exchange::Nse, "22")]).await?;
    while let Some(item) = messages.next().await {
        if let StreamMessage::TouchlineFeed(tick) = item? {
            println!("{:?}", tick.last_price); // decide here; an order call may be awaited right here
        }
    }
    Ok(())
}
```

Option Greeks, in your process (no login, no network; `option_greeks` on a client does the same for an option by its
trading symbol):

```rust
use tradesmart::greeks::{IvOptions, black76, implied_volatility};

fn main() -> Result<(), tradesmart::Error> {
    // A call on the future, 7 days to expiry, 15 % volatility; every field is a number or `None`, never NaN.
    let call = black76(24_050.0, 24_000.0, 7.0 / 365.0, 0.065, 0.15, "CE")?;
    println!("price {:?} delta {:?} status {}", call.price, call.delta, call.status);

    // The volatility that reproduces a traded price.
    let iv = implied_volatility(85.5, 24_050.0, 24_000.0, 3.0 / 365.0, 0.065, "CE", IvOptions::default())?;
    println!("implied volatility {iv:?}");
    Ok(())
}
```

Test your own code with no account, with the offline broker (feature `testing`,
`tradesmart = { version = "2.4", features = ["testing"] }` under `[dev-dependencies]`): a local server the real client
talks to, which your test drives (the [Testing page](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/testing.md)
has the full, compiled example):

```rust,test_harness
# #[cfg(feature = "testing")]
#[cfg(test)]
mod tests {
    use tradesmart::testing::{Instrument, OfflineBroker};
    use tradesmart::{Exchange, OrderType, PlaceOrderParams, Product, TransactionType};

    #[tokio::test]
    async fn a_filled_order_is_complete() -> Result<(), tradesmart::Error> {
        let broker = OfflineBroker::start(None).await?;
        broker.add_instrument(Instrument::new("NSE", "3045", "SBIN-EQ"))?;
        let client = broker.client()?; // the real client, already logged in

        let order = PlaceOrderParams::new(
            Exchange::Nse, "SBIN-EQ", 10, TransactionType::Buy, Product::Mis, OrderType::Limit,
        )
        .price(tradesmart::Price::text("101.10"));
        let id = client.place_order(order).await?;
        broker.fill(&id, "101.10".parse().unwrap_or_default(), None)?; // the test plays the exchange

        assert_eq!(client.orders().await?.len(), 1);
        broker.close().await;
        Ok(())
    }
}
```

**Several accounts in one process:** create one client per account with `AsyncTradeSmart::new` (each with its own
client id and token); they share nothing, so call them from as many tasks as you like.

```rust,no_run
use tradesmart::{AsyncTradeSmart, ClientOptions};

#[tokio::main]
async fn main() -> Result<(), tradesmart::Error> {
    let first = AsyncTradeSmart::new("CLIENT-A", ClientOptions::default().access_token("token-a"))?;
    let second = AsyncTradeSmart::new("CLIENT-B", ClientOptions::default().access_token("token-b"))?;
    // Each has its own rate-limit windows: one account's eleventh order in a second waits; the other's first does not.
    let (a, b) = tokio::join!(first.margins(), second.margins());
    println!("{:?} {:?}", a.map(|l| l.cash), b.map(|l| l.cash));
    Ok(())
}
```

## Latency, honestly

The SDK is built so that its own share of a tick-to-order path is small: warm pooled connections, little copying, no
work when logging is off, and no heap allocation to decode a price tick. That share is measured, with benchmarks that
run in the repository, and reported on the
[Latency page](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/latency.md), with the
method and its limits. What it cannot do is make the broker faster: the network round trip to TradeSmart is
milliseconds, and TradeSmart limits orders to 10 a second without an exchange-approved algo ID. The SDK removes its own
part of the wait; the network and the server's own limits remain.

## User guide

| Page | What is in it |
| --- | --- |
| [Getting started](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/getting-started.md) | API access, install, login, first call, first order |
| [Login command](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/login.md) | `tradesmart login`, `token-path` and `logout`: install, every option, the files, the exit codes |
| [Configuration](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/configuration.md) | Creating a client, environment variables, every `ClientConfig` setting, rate limits |
| [Orders](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/orders.md) | Every order call, prices, validation, recovery after an unclear outcome, sliced orders, GTT, OCO |
| [Streaming](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/streaming.md) | Handlers, `messages()`, reconnects, snapshots, live option chains |
| [Option Greeks](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/greeks.md) | Black-76 and Black-Scholes-Merton prices and Greeks, implied volatility, the expiry-day statuses, `option_greeks` |
| [Option-chain analytics](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/analytics.md) | Put-call ratio, max pain, open-interest buildup |
| [Instruments and market data](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/instruments.md) | Search, script master, quotes, candles, option chains |
| [Errors](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/errors.md) | The `Error` enum, predicates, what "unknown" means |
| [Logging](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/logging.md) | `tracing` targets, what is logged and what never is |
| [Async, blocking and cancellation](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/async-blocking-and-cancellation.md) | Dropping a future, timeouts around orders, the blocking client, shutdown |
| [Latency](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/latency.md) | Warm connections, rate-limit mode, runtimes, measured numbers and their limits |
| [Testing your code](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/testing.md) | How to test code that uses the SDK |
| [The sandbox](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/sandbox.md) | TradeSmart's test environment: get access, log in with `--sandbox`, switch your code, go live |
| [Reference](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/reference.md) | Every method, type and error in one page |
| [Versioning and support](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/versioning.md) | Version numbers, the Rust floor, the compatibility promise |
| [Deviations](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/deviations.md) | Where the Rust SDK differs from the Python reference, and why |
| [Architecture](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/architecture.md) | How the SDK is built |

Runnable programs are in
[`examples/`](https://github.com/trade-smart/TradeSmart-Rust-SDK/tree/main/sdk-rust/examples). The ones that place
orders are marked for a test account, use a limit price far from the market and are a dry run unless you pass
`--place`. Run one from a clone with `cargo run -p examples --bin account`.

## Links

- TradeSmart API V2 documentation: <https://apidocs.tradesmartonline.in/v2/>.
- Bugs and questions: [GitHub issues](https://github.com/trade-smart/TradeSmart-Rust-SDK/issues).
- Account and API access: <mailto:support@tradesmartonline.in>.
- Changes: [changelog](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/CHANGELOG.md).
- Contributing: [CONTRIBUTING.md](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/CONTRIBUTING.md).

## Licence

Apache License 2.0, see [LICENSE](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/LICENSE) and
[NOTICE](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/NOTICE). Copyright (c) 2026 TradeSmart
Fintech Securities Limited.
