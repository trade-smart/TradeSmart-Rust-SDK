# Streaming

`AsyncTradeSmartStream` (tokio) and `TradeSmartStream` (blocking) keep one WebSocket to TradeSmart: touchline and depth
updates for the instruments you subscribe, your order updates and position updates. The stream authenticates, sends
heartbeats, reconnects with back-off and resubscribes by itself, and merges what it receives into a snapshot per
instrument. Reading never blocks: the task that reads the connection only parses and enqueues.

A stream is **single-use**: `start()` connects it once, `stop()` or `close()` ends it, and a new connection needs a new
stream. Methods must run inside a tokio runtime with its time driver on (`#[tokio::main]` does); the blocking stream
brings its own.

## Creating a stream

- `AsyncTradeSmartStream::from_env(StreamOptions)`: the saved login or the `TRADESMART_*` variables, like the client.
- `AsyncTradeSmartStream::new(client_id, StreamOptions)`: with the token in the options (`token(..)` or
  `access_token(..)`).
- `AsyncTradeSmartStream::from_client(&client, StreamOptions)`: the client's token, configuration and proxy-aware
  connector; the stream keeps a handle on the client, so closing the stream does not close the client.

`StreamOptions` takes the handlers and the configuration (`.config(..)`): the stream's settings are the `ClientConfig`
ones (`heartbeat_interval`, `ws_auth_timeout`, `reconnect_max_attempts`, `reconnect_backoff_base`,
`reconnect_backoff_cap`, `stream_backlog_limit`).

## Two ways to receive

Each message goes to its **handlers first**, then to `messages()`. Use either or both.

### Handlers

```rust,no_run
use tradesmart::{AsyncTradeSmartStream, Exchange, ScripKey, StreamMessage, StreamOptions};

#[tokio::main]
async fn main() -> Result<(), tradesmart::Error> {
    let options = StreamOptions::default()
        .on_touchline(|msg: StreamMessage| async move {
            if let StreamMessage::TouchlineFeed(tick) = msg {
                println!("{:?} {:?}", tick.tradingsymbol, tick.last_price);
            }
        })
        .on_order_update(|msg: StreamMessage| async move {
            if let StreamMessage::OrderUpdate(update) = msg {
                println!("order {:?} is {:?}", update.order_id, update.status);
            }
        })
        .on_error(|e| async move { eprintln!("stream error: {e}") })
        .on_state_change(|state| async move { println!("{}", state.as_str()) });

    let stream = AsyncTradeSmartStream::from_env(options)?;
    stream.start().await?; // returns once CONNECTED
    stream.subscribe_orders().await?;
    stream
        .subscribe_touchline(&[ScripKey::new(Exchange::Nse, "3045"), ScripKey::new(Exchange::Nse, "22")])
        .await?;
    tokio::signal::ctrl_c().await.ok();
    stream.close().await;
    Ok(())
}
```

The handlers are `on_touchline`, `on_depth`, `on_order_update`, `on_position`, `on_message` (every message), `on_connect`,
`on_disconnect`, `on_reconnect`, `on_error` and `on_state_change`. On the async stream a handler is an **async closure**
that returns a future; the stream awaits them **one at a time, in arrival order, on its own dispatcher task**. So:

- A handler may `.await` client calls: an order straight from a tick (`client.place_order(..).await`) does not stall the
  reader, which is another task. Only CPU-heavy work inside a handler holds a worker thread; move it to
  `tokio::task::spawn_blocking`.
- A handler may call `subscribe_*`, `stop()` and `option_chain` on its own stream. Subscribe calls never wait for the
  network (the request is queued for the connection's writer). `close()` and `run_forever()` from inside a handler are
  refused or only begin the shutdown: the handler would be waiting for itself.
- A handler that **panics** does not stop the stream: the panic is caught, logged at ERROR with the handler's name, and
  passed to `on_error` as an `Error::TradeSmart` whose text includes the panic's own message (redacted). Keep secrets
  out of panic messages. A panic inside `on_error` or `on_state_change` is only logged. A program built with
  `panic = "abort"` cannot catch anything: its first panic ends the process.
- `on_state_change` runs on the dispatcher, in order, like the others.
- A handler still running 2 s after `stop()` or `close()` was called from **outside** is cut off at its next `.await`
  (its future is dropped, with one WARNING). A handler that is waiting for an order's answer at that moment leaves that
  order's outcome to the `unknown` log line if the request had reached the connection (check `orders()`); otherwise
  nothing was sent. Stop from inside the handler (it only begins the stop and lets it finish) when that matters.
- A handler that **blocks its thread** (a blocking client call, a `std::sync` lock or channel, CPU work) has no `.await`
  to be cut off at. `stop()` and `close()` wait 2 s more, then log the WARNING `a stream handler does not yield 4.0s
  after the stream stopped; it was left running` and return without it: the handler runs on until it returns. That
  holds on a multi-thread runtime only: on `current_thread` the blocked handler holds the only thread, so nothing runs,
  `close()` included, until it returns. Keep blocking work out of async handlers (`tokio::task::spawn_blocking`, or the blocking `TradeSmartStream`).

### `messages()`

```rust,no_run
use futures_util::StreamExt;
use tradesmart::{AsyncTradeSmartStream, Exchange, ScripKey, StreamMessage, StreamOptions};

#[tokio::main]
async fn main() -> Result<(), tradesmart::Error> {
    let stream = AsyncTradeSmartStream::from_env(StreamOptions::default())?;
    let mut messages = stream.messages(); // messages are kept for it from this call on: take it before start()
    stream.start().await?;
    stream.subscribe_touchline(&[ScripKey::new(Exchange::Nse, "3045")]).await?;

    while let Some(item) = messages.next().await {
        match item? {
            StreamMessage::TouchlineFeed(tick) => println!("{:?}", tick.last_price),
            StreamMessage::OrderUpdate(update) => println!("{:?}", update.status),
            _ => {}
        }
    }
    Ok(()) // the stream ended
}
```

`messages()` returns a `futures_core::Stream` of `Result<StreamMessage, Error>` (`StreamExt` comes from `futures-util`).
There is **one consumer at a time**: while one is alive a second `messages()` yields a single `Error::Configuration` and
ends. Dropping the value `messages()` returned (not the `AsyncTradeSmartStream`) releases the slot and leaves the
messages waiting for the next taker; messages that arrive while nobody polls wait in a backlog. Called from inside a
handler it yields a single `Error::TradeSmart` and ends. When the stream ends (after `stop()` or `close()`, or a
terminal error) `messages()` yields what it had already received, then ends; a terminal error arrives as the last `Err`
item. This is the loop the [Latency](latency.md) page recommends for tick-to-order code,
because an order is awaited inline in your loop with no box or task per message.

### The backlog

Messages not yet taken by `messages()` wait in a queue governed by `stream_backlog_limit` (default 1000). Once that many
are waiting, a new touchline or depth feed is merged into a waiting entry of the same instrument (the latest value of
each field wins; the entry keeps its place) instead of being appended, so a slow consumer holds about the limit plus two
entries per instrument, and the reader is never blocked. Acknowledgements, order and position updates are never merged,
and the SDK logs one WARNING when merging starts and one when the backlog drains.

### The blocking stream

`TradeSmartStream` has the same methods without `async`, and handlers that are plain closures (`Fn(StreamMessage)`),
run on the stream's own dispatcher thread, so a blocking `subscribe_*` or a blocking client call works inside a handler
and a slow handler never stalls the runtime thread. `messages()` returns an `Iterator`.

```rust,no_run
use tradesmart::blocking::StreamOptions;
use tradesmart::{Exchange, ScripKey, StreamMessage, TradeSmartStream};

fn main() -> Result<(), tradesmart::Error> {
    let options = StreamOptions::default().on_touchline(|msg: StreamMessage| {
        if let StreamMessage::TouchlineFeed(tick) = msg {
            println!("{:?}", tick.last_price);
        }
    });
    let stream = TradeSmartStream::from_env(options)?;
    stream.start()?;
    stream.subscribe_touchline(&[ScripKey::new(Exchange::Nse, "3045")])?; // waits up to 10 s
    stream.run_forever()?; // blocks until stop() or a terminal error
    stream.close();
    Ok(())
}
```

A blocking subscribe waits up to 10 s for the stream to take the request (`Error::RequestTimeout`, which may still take
effect and is restored on reconnect). A handler that never returns keeps its dispatcher thread alive after `close()`:
Rust cannot stop a thread, so `close()` stays bounded and logs a WARNING instead (see
[Async, blocking and cancellation](async-blocking-and-cancellation.md)).

## Subscriptions

`subscribe_touchline` and `subscribe_depth` take `&[ScripKey]`; `subscribe_orders()` and `subscribe_positions()` take
nothing. `ScripKey::new(Exchange::Nse, "3045")` or `"NSE|3045".parse::<ScripKey>()`. The limit is 1000 subscriptions
(`Error::SubscriptionLimit`, nothing sent). While the stream is not `CONNECTED` a subscription is only registered and
sent when it connects; after a reconnect every subscription is sent again. The unsubscribe calls mirror them.

**Use one stream per login.** TradeSmart keeps only the newest stream connection of a login: when a
second one opens, in the same program or in another, the server closes the first. Both streams then
reconnect and close each other again and again, and each misses updates meanwhile. Run one stream and
share its data. The 1,000 subscriptions are therefore in practice the limit of the whole login. The
sign is this WARN of the target `tradesmart.stream`, repeated:

```text
WebSocket connection closed by the server (code 1000); reconnecting. If this repeats, another stream is probably using this login: TradeSmart keeps only the newest stream connection of a login
```

No log line appears until you set up logging ([Logging](logging.md)); without it, the sign is a reconnect
count (`reconnect_count()`) that keeps rising.

## State, reconnects and snapshots

`state()` is a `StreamState`: `Disconnected`, `Connecting`, `Authenticating`, `Connected`, `Reconnecting` or `Closed`.
`reconnect_count()` and `heartbeat_acks()` are counters. A lost connection, a **failed heartbeat or a failed write**
reconnects (with `reconnect_backoff_base` and `reconnect_backoff_cap`), up to `reconnect_max_attempts`; after that the
stream ends with the terminal error.

`snapshot(&key)` returns the latest merged fields of one instrument as `(wire key, wire text)` pairs in the order first
seen, built from its acknowledgement and every feed since; `None` for an instrument not seen yet:

```rust
use tradesmart::{AsyncTradeSmartStream, Error, Exchange, ScripKey};

fn last_seen(stream: &AsyncTradeSmartStream) -> Result<(), Error> {
    if let Some(fields) = stream.snapshot(&ScripKey::new(Exchange::Nse, "3045"))? {
        for (key, text) in fields {
            if key == "lp" {
                println!("last price {text}");
            }
        }
    }
    Ok(())
}
```

## Live option chains

`stream.option_chain(exchange, symbol, OptionChainOptions)` builds an option chain from the script master and keeps it
current from touchline ticks, with **no REST requests** (the script-master download is its only HTTP traffic). `symbol`
is the script master's `Symbol` (`NIFTY`, `BANKNIFTY`); on BFO the common name works too: `SENSEX`, `BANKEX` or a BSE
stock's name, as well as the code in the file (`BSXOPT`). Give it
an underlying (`"NSE|26000"`) or a strike; `count` is the number of listed strikes on each side (default 25, at most
50), `expiry` defaults to the nearest, and `auto_recenter(true)` moves the window when the price moves. `on_update` is an
async handler called with the chain and the changed row; it runs on the stream's dispatcher, after the stream's own
handlers.

```rust,no_run
use std::time::Duration;
use tradesmart::{
    AsyncTradeSmartStream, ChainRow, Error, Exchange, LiveOptionChain, OptionChainOptions, StreamOptions,
};

#[tokio::main]
async fn main() -> Result<(), Error> {
    let stream = AsyncTradeSmartStream::from_env(StreamOptions::default())?;
    stream.start().await?;

    let options = OptionChainOptions::default()
        .underlying("NSE|26000")
        .count(5)
        .auto_recenter(true)
        .on_update(|_chain: LiveOptionChain, row: ChainRow| async move {
            println!("{} {:?}", row.tradingsymbol, row.last_price);
        });
    let chain = stream.option_chain(Exchange::Nfo, "NIFTY", options).await?;

    tokio::time::sleep(Duration::from_secs(30)).await;
    for row in chain.rows() {
        println!("{} {} bid {:?} ask {:?}", row.strike, row.option_type, row.bid, row.ask);
    }
    chain.close().await;
    stream.close().await;
    Ok(())
}
```

`rows()` and `snapshot()` read the chain's latest values (an `OptionChainSnapshot` lists the contracts that have no
values yet in `missing`); `recenter(price)` moves the window by hand. Closing the stream closes its chains.

## Stopping

`stop().await` ends the stream: no further message reaches a message handler (their number is logged once), the socket
closes with a handshake of at most 2 s, `messages()` yields what it had and ends, and the call returns once every task
the stream started has ended. `close().await` is the same and also counts, in one WARNING, the messages no handler
received. Both are idempotent. The `graceful_shutdown` example shows the whole pattern with `tokio::signal::ctrl_c`.
