# Testing your code

The SDK ships an **offline broker**: a local TradeSmart server that the SDK's real clients talk to, so you can test your
strategy code with no account, keys, network or market hours. It sits behind the Cargo feature `testing`; turn it on
for your tests only:

```toml
[dev-dependencies]
tradesmart = { version = "2.4", features = ["testing"] }
```

## A first test

`OfflineBroker::start` binds a server on `127.0.0.1` (a free port) and `client()` builds a real `AsyncTradeSmart` wired
to it, already logged in. Your code calls the client as it would in production; the test sets the market and decides
what happens to each order.

```rust
use tradesmart::testing::{Instrument, OfflineBroker};
use tradesmart::{Exchange, OrderStatus, OrderType, PlaceOrderParams, Product, TransactionType};

#[tokio::main]
async fn main() -> Result<(), tradesmart::Error> {
    let broker = OfflineBroker::start(None).await?;
    broker.add_instrument(Instrument::new("NSE", "3045", "SBIN-EQ"))?;
    broker.set_quote("NSE", "3045", &[("last_price", "101.10")])?;

    // The code under test.
    let client = broker.client()?;
    let quote = client.quote(Exchange::Nse, "3045").await?;
    let order = PlaceOrderParams::new(
        Exchange::Nse,
        "SBIN-EQ",
        10,
        TransactionType::Buy,
        Product::Mis,
        OrderType::Limit,
    )
    .price(quote.last_price.unwrap_or_default());
    let id = client.place_order(order).await?;

    // The test plays the exchange: a partial fill, then the rest.
    broker.fill(&id, "101.10".parse().unwrap_or_default(), Some(4))?;
    broker.fill(&id, "101.20".parse().unwrap_or_default(), None)?;
    let book = client.orders().await?;
    assert_eq!(book[0].status, Some(OrderStatus::Complete));
    assert_eq!(client.positions().await?[0].net_quantity, Some(10));
    assert_eq!(broker.orders()[0].filled_quantity, 10);

    broker.close().await;
    Ok(())
}
```

`close` stops the streams the broker built, then its server, and removes its private folder; dropping the broker does the
same in the background (see [Lifecycle](#lifecycle)). Each broker is independent: two tests running at once never share
an order, a port or a folder.

## What the broker models

| Area | What happens |
|---|---|
| Login | `client()` is logged in with a synthetic token valid for 24 hours, so a test never meets the 06:00 IST expiry. `generate_session` against the broker returns a synthetic token with the normal 06:00 IST expiry. The broker accepts any token. |
| New orders | `Ok` with a new order id. By default the order is `OPEN` (`TRIGGER_PENDING` for a stop order); `set_default_place(PlaceMode::Pending)` keeps it `PENDING` until `accept`, `PlaceMode::Reject` rejects it with `set_default_reject_message`'s reason. |
| Your test's moves | `accept`, `fill` (full or partial; partial fills accumulate, `COMPLETE` when filled), `trigger` (`TRIGGER_PENDING` to `OPEN`), `cancel` and `reject`. |
| Your code's moves | `modify_order`, `cancel_order` and `exit_order` change the book. A closed order answers `Not_Ok` "order is not open to modify" (or "to cancel", "to exit"); an unknown one "Order not found to Modify" (or "to Cancel", "to Exit"). `exit_order` applies to cover and bracket orders only ("order is not a cover or bracket order") and cancels the whole order. |
| Books | Every change adds an order history row (newest first) and updates the order book; a fill also adds a trade-book row and updates the position's net quantity and averages (funds do not change). |
| GTT | `place_gtt`, `modify_gtt` and `cancel_gtt` answer `Oi created`, `Oi replaced` and `OI deleted`; a modify that changes the alert type is refused ("ai_t cannot be modified"). A GTT never fires by itself: `trigger_gtt(alert_id)` places its order (with `add_ord_id` set to the alert id) and moves it to `triggered_gtts()`. |
| OCO | `place_oco`, `modify_oco` and `cancel_oco` answer `OI created`, `OI replaced` and `OI deleted`; an unknown or cancelled alert answers `Invalid Oi` (`Error::OrderRejected`). A cancelled OCO is listed by `triggered_gtts()` with `stat` `CANCELLED`. An OCO is never triggered: no fired OCO has been observed, so `trigger_gtt` on one is an error. |
| Market data | `add_instrument` feeds search, security info, quotes, option chains and the script master (`instruments`, `download_instruments`, live option chains; adding an instrument removes the saved file of its exchange, so the next read downloads the new list); `set_quote` the quotes (fields never set are 0); `tick` changes a quote and sends it to the subscribed streams; `set_candles` the candles of `historical_data` and `daily_history`, newest first and filtered to the requested range. |
| Streams | `stream(options)` builds a real `AsyncTradeSmartStream` of the broker (see [Streams](#streams)). |
| Account | `set_funds`, `set_holdings`, `set_positions` and `set_user` feed `margins`, `holdings`, `positions` and `profile`. |
| Anything else | `PlaceMultiOrder`, `GetOrderMargin`, the iceberg orders and every other endpoint without a route answer `Not_Ok` "... does not model <endpoint>; set a reply ..." until `set_reply(endpoint, json)` gives a fixed answer. |

The setters refuse an unknown field name or a value that must be a number and is not, at once (the contract's
`ValueError`), so a typo fails the test instead of sending a silent zero. A candle's `time` is an RFC 3339 date-time with
an offset (`2026-12-01T09:15:00+05:30`) or a day (`2026-12-01`).

## Failure drills

`fail_next(endpoint, drill)` arms one failure for the next call of that endpoint; drills queue up and each fires once.

```rust
use std::time::Duration;

use tradesmart::testing::{Drill, OfflineBroker};
use tradesmart::{AsyncTradeSmart, Exchange, OrderType, PlaceOrderParams, Product, TransactionType};

#[tokio::main]
async fn main() -> Result<(), tradesmart::Error> {
    let broker = OfflineBroker::start(None).await?;
    let mut config = broker.config();
    config.read_timeout = Duration::from_millis(200);
    let client = AsyncTradeSmart::new(broker.client_id(), broker.client_options().config(config))?;

    broker.fail_next("PlaceOrder", Drill::TimeoutAfterSend)?;
    let order = PlaceOrderParams::new(
        Exchange::Nse,
        "SBIN-EQ",
        1,
        TransactionType::Buy,
        Product::Mis,
        OrderType::Market,
    );
    let err = client.place_order(order).await.unwrap_err();
    assert!(err.is_order_status_unknown());
    // The order reached the broker: your code must look it up before acting again.
    assert_eq!(broker.orders().len(), 1);
    broker.close().await;
    Ok(())
}
```

| Drill | What the client gets |
|---|---|
| `Reject(message)` | `Not_Ok` with that message: `Error::OrderRejected` on an order, `Error::Api` on a read |
| `TimeoutAfterSend` | the call takes effect, then no answer: `Error::OrderStatusUnknown` on an order once the read timeout passes (set a short `read_timeout`), `Error::RequestTimeout` on a read |
| `ConnectError` | the connection is reset as soon as the request head arrives: nothing takes effect or is recorded. The client has already written the request, so a read gets `Error::Network` and an order `Error::OrderStatusUnknown` |
| `RateLimit(retry_after)` | HTTP 429: `Error::RateLimit`, with `retry_after` when given |
| `ServerError { status, json }` | an HTML gateway page: `Error::OrderStatusUnknown` on an order, `Error::Server` on a read; with `json: true` a JSON `Not_Ok`: `Error::OrderRejected` on an order |
| `BadBody` | a body that is not JSON: `Error::ResponseParse` on a read |
| `SessionExpired` | HTTP 401 "Session Expired": `Error::Authentication` |

**Each drill fires once, on one request.** The SDK retries a read after a timeout, a reset, a 429 or a 5xx, as in
production (the broker's configuration keeps the retry count, 2, and waits only 1 ms between attempts), so with one
drill armed such a read succeeds on its next attempt and your code never sees the error. To see it, arm one drill per
attempt (`max_retries + 1` of them) or set `max_retries = 0`. The errors in the table are what a read gets once every
attempt has failed. Orders are never retried, so one drill is enough for an order. The client's own order rate
limit still applies (10 a second and 600 a minute by default), so a test that sends more waits, or gets
`Error::RateLimit` with `RateLimitMode::Raise`.

## Streams

The broker's port also serves the stream. `stream(options)` builds a real `AsyncTradeSmartStream` (through
`AsyncTradeSmartStream::from_client` with a client of the broker, so its live option chains read the broker's script
master) with the handlers of `options`; `start` connects it with the synthetic login. A configuration in `options` must
keep the broker's URLs: start from `broker.config()` and change other settings.

```rust
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tradesmart::testing::{Instrument, OfflineBroker};
use tradesmart::{
    Exchange, OrderType, PlaceOrderParams, Product, StreamMessage, StreamOptions, TransactionType,
};

/// Waits until `seen` holds `count` messages of type `t`.
async fn wait_for(seen: &Mutex<Vec<String>>, t: &str, count: usize) {
    for _ in 0..1000 {
        if seen.lock().map_or(0, |s| s.iter().filter(|m| *m == t).count()) >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("no {t}");
}

#[tokio::main]
async fn main() -> Result<(), tradesmart::Error> {
    let broker = OfflineBroker::start(None).await?;
    broker.add_instrument(Instrument::new("NSE", "3045", "SBIN-EQ"))?;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    let options = StreamOptions::default().on_message(move |m: StreamMessage| {
        if let Ok(mut seen) = record.lock() {
            seen.push(m.message_type().to_owned());
        }
        async {}
    });
    let stream = broker.stream(options)?;
    stream.start().await?;
    stream.subscribe_orders().await?; // no acknowledgement (documented)
    stream.subscribe_touchline(&["NSE|3045".parse()?]).await?;
    wait_for(&seen, "tk", 1).await; // the broker has both subscriptions now

    broker.tick("NSE", "3045", &[("last_price", "101.10")])?; // a `tf` (and a `df`)
    let client = broker.client()?;
    let order = PlaceOrderParams::new(
        Exchange::Nse,
        "SBIN-EQ",
        10,
        TransactionType::Buy,
        Product::Mis,
        OrderType::Market,
    );
    let id = client.place_order(order).await?; // an `om` for `NewAck`, then one for `New`
    broker.fill(&id, "101.10".parse().unwrap_or_default(), None)?; // an `om` for the fill
    wait_for(&seen, "tf", 1).await;
    wait_for(&seen, "om", 3).await;

    broker.close().await; // stops the stream too
    Ok(())
}
```

What the stream server sends, as the documented protocol says:

| Message | When |
|---|---|
| `ak` | the connect: `s` `OK` (as the live server sends it), or `Not_Ok` after `refuse_stream_login()` |
| `tk` / `dk` | a touchline / depth subscription, one per key, with the instrument's current quote (0 where nothing was set) |
| `tf` / `df` | `tick(exchange, token, fields)`, to the streams subscribed to that instrument: only the fields the tick set |
| `om` | every order change: a new order (`NewAck`, then `New` or `Rejected`), `accept`, `fill`, `trigger`, `cancel`, `reject`, and your code's modify, cancel and exit; to the streams subscribed to orders. The order subscription itself has no acknowledgement. |
| `pm` | a fill, with the position after it; to the streams subscribed to positions (`pk` acknowledges the subscription) |
| `uk`, `udk`, `uok`, `upk` | the unsubscriptions |
| `hk` | every heartbeat, unless `silence_stream()` is on |

`tick` takes the fields `set_quote` takes and refuses the same mistakes (the contract's `ValueError`, nothing changes).
Since an order subscription is never acknowledged, wait for a later acknowledged message (a touchline `tk` or a
position `pk`) before an order change that the stream must see.

### Stream drills

| Call | What the stream does |
|---|---|
| `drop_stream()` | every stream connection is cut at once, with no closing handshake: the streams reconnect (1 ms back-off with the broker's configuration) and resubscribe |
| `refuse_stream_login()` | the next connect is answered `s` = `Not_Ok`: that stream's `start()` fails with `Error::Authentication` (the contract's `AuthenticationError`, its message names `s=Not_Ok`) and the stream is `CLOSED`; later connects succeed |
| `silence_stream()` | heartbeats are no longer answered: the streams find the silence after twice the heartbeat interval (0.5 s with the broker's configuration, so about 1 s) and reconnect |
| `resume_stream()` | heartbeats are answered again |

The blocking `TradeSmartStream` works over the broker too: build it with `TradeSmartStream::from_client` from a blocking
`TradeSmart` made from `client_options()`, outside the async runtime.

## Lifecycle

The broker has a private folder, `tradesmart-offline-<random>` in the system's temporary folder (`instruments_dir()`,
the `instruments_dir` of `config()`), where its clients save the script master.

`close().await` stops the streams `stream()` built (each with its closing handshake), then the server (any other stream
connection is cut and a request a drill holds ends at once), then removes the folder; it returns within 5 s. From then
on the broker builds no client or stream and its clients' calls fail; `tick` only updates the quote, and the stream drills
do nothing. The clean-up runs as one task on the runtime the broker was started on, so a `close` cancelled half-way
(a timeout, a `select!` branch that lost) interrupts none of it; every `close`, the first and any later or concurrent
one, returns once that task has finished. A stream you built some other way (for example with `from_client`
yourself) is not the broker's: close it before the broker, or it keeps trying to reconnect until its reconnect budget
runs out.

Dropping the broker without `close` never waits, and works from any thread. Before the drop returns, the broker is
closed to new clients and streams (its memory clients fail at once) and the folder is removed. The rest runs on a task
of the runtime the broker was started on: it closes the streams the broker built, stops the server, then removes the
folder again (a script master saved meanwhile would have recreated it). While that runtime keeps running, this is done
within 5 s. If that runtime has already shut down, its tasks are gone with it and nothing is left to stop. The broker
never keeps a stream alive: a stream you drop stops by itself.

A new connection must send the start of its request within 1 s, or the broker drops it. A plain `GET` of the stream
path (no `Upgrade: websocket` header) is answered 404, like any other unknown path.

## What your code sent

`broker.orders()` returns the orders as the broker holds them (fields, status, fills, the request payload and the
history), oldest first; `broker.requests()` every REST call with its endpoint and decoded payload, secrets shown as
`***`.

## Other client forms

`client_options()` holds the broker's configuration, synthetic app keys and the 24-hour login, so any client form is built
through the public API: `AsyncTradeSmart::new(broker.client_id(), broker.client_options())`, or the blocking
`TradeSmart` from the same options outside the async runtime. `memory_client()` answers from the same state in memory,
with no socket; there a `ConnectError` drill sends nothing (`Error::Network` even for an order) and `TimeoutAfterSend`
times out at once.

## What it does not model

No market: the broker never fills, prices or rejects by itself, and has no margin, RMS or funds checks. It does not
repeat the SDK's own parameter checks. OCO alerts are never triggered: no fired OCO has been observed, so the broker
cannot know what one looks like (`trigger_gtt` on an OCO is an error). The stream sends nothing by itself: no tick
without `tick`, and a position changes only on a fill. The shapes of the 429 and the JSON 5xx bodies, the empty GTT lists
("no data") and the whole-order effect of an exit are assumed, not observed.

**One stream per login is not enforced.** The broker keeps every stream open, where TradeSmart closes
the older stream of a login ([Streaming](streaming.md)). Use one stream in your code, even if two work in a test.

## Put the SDK behind your own trait

Strategy logic need not hold a client at all. Define the few calls your strategy makes and implement them once over the
SDK and once over a fake:

```rust
use tradesmart::{AsyncTradeSmart, Error};

trait Orders {
    async fn place(&self, tag: &str) -> Result<String, Error>;
}

struct Live(AsyncTradeSmart);

impl Orders for Live {
    async fn place(&self, _tag: &str) -> Result<String, Error> {
        Ok(self.0.client_id().to_owned()) // your real call goes here
    }
}

struct Fake;

impl Orders for Fake {
    async fn place(&self, tag: &str) -> Result<String, Error> {
        Ok(format!("order-for-{tag}"))
    }
}
```

## Build models from wire JSON

A model can be built from wire text with `Model::from_wire`, using the parser the client uses, so your tick handling
sees realistic values (a price keeps its scale):

```rust
use tradesmart::TouchlineFeed;

fn main() -> Result<(), tradesmart::Error> {
    let tick = TouchlineFeed::from_wire(r#"{"t":"tf","e":"NSE","tk":"3045","lp":"101.10"}"#)?;
    assert_eq!(tick.last_price.map(|p| p.to_string()), Some("101.10".to_owned()));
    Ok(())
}
```

## The sandbox

The offline broker needs no account and answers on cue; TradeSmart's own sandbox answers like the real systems and needs
sandbox access, keys and a network. Use the sandbox for a final end-to-end run of a program that already passes its
offline tests: build the client with `ClientConfig::environment` set to `Some(Environment::Sandbox)`, or run with
`TRADESMART_ENVIRONMENT=sandbox`; in a test, set the `TRADESMART_SANDBOX_*` variables and point
`TRADESMART_SANDBOX_TOKEN_FILE` at a file in a temporary folder so a real sandbox login is never read. See
[The sandbox](sandbox.md).

## The SDK's own tests

The repository's tests run in Docker with no network, over loopback and an in-memory transport, and never place real
orders. Live tests are opt-in and read-only; see `CONTRIBUTING.md`.
