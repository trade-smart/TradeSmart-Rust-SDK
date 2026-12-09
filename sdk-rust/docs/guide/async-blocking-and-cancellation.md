# Async, blocking and cancellation

## Cancelling is dropping the future

Rust cancels an async call by dropping its future, or by wrapping it in `tokio::time::timeout`. What that means for the
SDK depends on how far the call got:

| Dropped during | What happened |
| --- | --- |
| validation, the rate-limit wait, the pool wait, connecting | Nothing was sent. An order call logs **no** outcome line. |
| after the request was handed to the connection, on a state-changing call | It may have been sent. The SDK logs one `unknown` outcome line and the WARNING `<Endpoint>: outcome unknown - check orders()` (`pending_gtts()` for GTT and OCO writes) and discards that connection. The order is **never resent**. |
| after the hand-off, on a read | The connection is discarded; nothing else. |

A dropped call returns nothing, so you cannot see what happened from the call itself. After a `timeout` around an order
call, **check `orders()`**:

```rust
use std::time::Duration;
use tradesmart::{AsyncTradeSmart, PlaceOrderParams};

async fn bounded(client: &AsyncTradeSmart, params: PlaceOrderParams) {
    match tokio::time::timeout(Duration::from_millis(500), client.place_order(params)).await {
        Ok(Ok(id)) => println!("accepted {id}"),
        Ok(Err(e)) => println!("{e}"),
        Err(_elapsed) => {
            // The future is gone. If it had been handed to the connection, the order may exist.
            if let Ok(book) = client.orders().await {
                println!("{} orders in the book: look for your tag", book.len());
            }
        }
    }
}
```

The SDK's own timeouts are not drops: `read_timeout` after an order was sent returns `Error::OrderStatusUnknown` (whose
`source()` is the timeout), so prefer the SDK's timeouts to your own around an order. A dropped `place_sliced_order`
stops further slices, and its result is not returned: the per-slice log lines and one WARNING say what was sent. A
dropped `option_chain_snapshot` (reads only) sends no quote after the one in flight.

## Tasks the SDK starts

A REST call spawns no task (hyper's connection task per pooled connection is the only one). The client's `close()`
aborts those connection tasks without waiting for them to finish unwinding, and it does not wait for calls still in
flight: they finish on their own (a call not yet handed off fails as a closed client and sends nothing; one already
handed off ends as its connection is aborted, an order as `Error::OrderStatusUnknown`). So await your own calls before
`close()` when the runtime is about to shut down.

A stream owns a reader, a dispatcher and a supervisor, all ended and awaited by `close()`, with one exception: an async
handler still running 2 s after the stop is cancelled at its next `.await`, but a handler that **blocks its thread**
(a blocking client call, a `std::sync` lock or channel, a long computation) cannot be cancelled. `close()` then waits
2 s more, logs the WARNING `a stream handler does not yield 4.0s after the stream stopped; it was left running`, and
returns without it; that handler's task ends at its next `.await` once it returns. So on a multi-thread runtime
`close()` returns within about 4 s plus the closing handshake even then. On a `current_thread` runtime it does not: the
blocked handler holds the runtime's only thread, so nothing else runs, `close()` included, until the handler returns.
Apart from that, when `close().await` returns no task the stream started is
still running. Dropping the last clone of a client or stream without `close()` stops everything without waiting;
nothing is flushed that could send.

## The runtime

The async client and stream need a tokio runtime with its **time and I/O drivers** on (`#[tokio::main]` and
`Builder::enable_all()` do this). A REST call on a runtime without the time driver is refused with `Error::Configuration` before anything is sent (the
SDK probes the driver; tokio's own panic message still reaches your panic hook); a stream or a script-master download
on such a runtime panics inside tokio. Under `panic = "abort"` the probe cannot catch it: the process aborts, still
before anything is sent. Called outside any runtime, a call returns `Error::Configuration` instead of panicking.
Both `current_thread` and multi-thread runtimes work: a handler that awaits does not stall the reader on either.

A program built with `panic = "abort"` cannot recover from a handler panic: the SDK catches handler panics with
`catch_unwind`, which does nothing there.

## The blocking client

`TradeSmart` (feature `blocking`, default) and `TradeSmartStream` keep a private tokio runtime with one worker thread
named `tradesmart-rt`. Each call sends its work to that thread and waits for the answer: a hop of microseconds against a
network round trip of milliseconds, and it works from any thread. A blocking call cannot be cancelled; the client's
timeouts bound it. Do not call it from inside an async task: it completes but blocks that task's worker until it does;
use `AsyncTradeSmart` there.

- `close()` releases the connections, stops the runtime and joins its thread. Calls still running on other threads get up
  to 2 s, then are cancelled, and the runtime's threads get up to 5 s more. So `TradeSmart::close()` takes at most about
  7 s, and returns at once when nothing is running. A stream built with `from_client` keeps the runtime until it is
  closed too.
- A call that `close()` cuts off **before its request was handed off** returns `Error::Configuration` (the closed
  client): nothing was sent, and an order call logs `not_sent`. A state-changing call cut off **after the hand-off**
  returns `Error::OrderStatusUnknown`, since it may already have been sent; so does one whose answer is lost to an
  internal error. (`generate_session` cut off after the hand-off reports `Error::Authentication`, as the contract
  says: the code is single-use.)
- `TradeSmartStream::stop()` and `close()` from outside a handler wait for the stream's tasks and its dispatcher
  thread; a handler still running 2 s after the stop gets 2 s more, then is left to finish on its own. Called from
  inside a handler they only begin the stop and return. A handler that never returns keeps its dispatcher thread alive
  after `close()`; Rust cannot stop a thread, so `close()` stays bounded and logs a WARNING.
- The bound, step by step: the closing handshake waits up to 2 s for the server's answer (it is usually immediate), a
  stuck handler up to 2 s more, and the dispatcher thread's join up to 2 s. A stream that is not the last owner of its
  runtime therefore closes in about 4 s (about 6 s if the server does not answer the closing handshake). When the stream
  is the last owner of its runtime (one it built itself, or a client's runtime whose client was already closed),
  `close()` also releases the runtime: up to 2 s for calls still running and up to 5 s for the runtime's threads. That
  is at most about 13 s (2 + 2 + 2 + 2 + 5).
- Dropping the last clone without `close()` signals the runtime to stop without waiting.

## Handlers and shutdown

Async handlers run one at a time on the stream's dispatcher task; blocking handlers run on the `tradesmart-dispatch`
thread. A handler that panics is caught, logged and given to `on_error`; the stream goes on. For a service, wait for
`tokio::signal::ctrl_c()` beside your work, then `stream.close().await` and `client.close().await`: see the
`graceful_shutdown` example. The SDK installs no signal handler of its own.

## Several accounts

Make one client per account (`AsyncTradeSmart::new` with its own client id and token). Clients share nothing: separate
rate-limit windows, pools, tokens and logs. Clones of one client share everything and may be used from many tasks.
