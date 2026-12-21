# Logging

The SDK logs through [`tracing`](https://docs.rs/tracing). It installs **no subscriber** and no global state except
one once-per-process flag (the WebSocket-trace WARNING, below, is logged once per process): you decide whether, where
and how the events go. With no subscriber, or with a target filtered out, an event costs a
cached check and nothing else; the benchmarks measure zero allocations for a filtered-out event.

If you use the `log` crate, enable `tracing`'s own `log` feature in your program; the SDK enables no logging feature.

## Targets and levels

| Target | What it logs |
| --- | --- |
| `tradesmart` | Reply fields that could not be read, and unknown timestamp formats (WARN); a GTT or OCO acknowledgement whose alert id differs from the one sent (DEBUG); an internal error in a blocking call (ERROR); one INFO event when a sandbox client or stream is built, `sandbox environment: REST host <host>` (nothing in production); one WARN event per address when a production client or stream has an address on the sandbox host, `environment 'production' uses the sandbox host in base_url; ...` (see [The sandbox](sandbox.md)) |
| `tradesmart.transport` | Each reply by endpoint name, HTTP status, the reply's `stat` word and time; read retries; rate-limit waits; pooled connections opened and discarded, with the reason (all DEBUG); the request payloads when `log_payloads` is on (DEBUG); a plain `http://` setting to a host that is not loopback (WARN) |
| `tradesmart.orders` | One outcome line for every order call, and the unknown-outcome WARNING |
| `tradesmart.stream` | Connect, authentication, heartbeats, reconnects, backlog merging, handler panics, a handler that does not yield at close, a plain `ws://` setting, the WebSocket library's TRACE frame logging (WARN, below) |
| `tradesmart.instruments` | A failed script-master re-check that falls back to the cached file (WARN); a script master downloaded and saved, a re-check answered "not modified", a saved file still current so nothing is downloaded, a cached file that vanished during a re-check, or whose times could not be recorded (all DEBUG) |

Levels map to `TRACE`, `DEBUG`, `INFO`, `WARN` and `ERROR`; the SDK itself logs nothing at TRACE. At INFO an order call
logs a line such as `PlaceOrder accepted order_id=<id> in 38 ms` (`al_id=<id>` for GTT and OCO writes); the word is
`accepted`, `rejected`, `not_sent` (nothing reached the server) or `unknown` (it may have: the line is followed by the
WARNING `... check orders() before acting`).

At DEBUG every reply logs one line on `tradesmart.transport`, such as `POST /PlaceOrder -> HTTP 200 stat="Ok"` with an
`elapsed_ms` field: the endpoint, the HTTP status and the reply's top-level `stat` word, never anything else of the body.
The word is shown (as received) only when it is one of the contract's words, letter case ignored: `Ok`, `Not_Ok`,
`Oi created`, `Oi replaced`, `OI created`, `OI replaced`, `OI deleted`, `Invalid Oi`, `true`, `false`; any other `stat`
text is logged as `stat=<other>`, and a reply that is not a JSON object with a text `stat` adds nothing. The `stat`
word is looked for only when a subscriber takes the line. The script master logs, at DEBUG on `tradesmart.instruments`,
`script master NFO_symbols.txt downloaded and saved`, `script master NFO_symbols.txt not modified; the saved file is kept`
(a re-check answered "not modified") and `script master NFO_symbols.txt is current; nothing downloaded` (the saved file is
fresh; every call that needs the file, a sliced order or a live chain included, logs it).

```rust
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{filter::{LevelFilter, Targets}, fmt};

fn main() {
    // Orders at INFO and the stream at WARN; everything else off.
    let filter = Targets::new()
        .with_target("tradesmart.orders", LevelFilter::INFO)
        .with_target("tradesmart.stream", LevelFilter::WARN);
    tracing_subscriber::registry().with(fmt::layer()).with(filter).init();
}
```

With `tracing-subscriber`'s `env-filter` feature the same filter is an environment variable:
`RUST_LOG=tradesmart.orders=info,tradesmart.stream=warn`. Install a subscriber once, in your `main`, as you would for any
library. The example above does not show the sandbox event, whose target is `tradesmart`: add
`.with_target("tradesmart", LevelFilter::INFO)` (or `tradesmart=info` in `RUST_LOG`) to see it. A target matches
itself and the targets that start with it, and the longest match wins, so this also takes the other `tradesmart*`
targets at INFO except the ones listed with their own level.

## What is never logged

Never a token, secret key, checksum or authorisation code, and never a payload, price or symbol in the SDK's own
messages. Every message and field passes through the contract's redaction before it is emitted, whatever the case of the
key. `ClientConfig::log_payloads` (off by default) adds the request payloads at DEBUG, still redacted; leave it off in
production. `Secret`, `AccessToken`, `ClientConfig`, the clients, the streams and the options values print only what is
safe in `Debug` and `Display`; a params value shows **your own** values (symbol, prices, tag), so do not hand one to a
logger you do not control. Text that came from TradeSmart (an `emsg`, a response body) is redacted and cleaned of control
characters before it reaches an error or a log line.

### The WebSocket library logs every frame at TRACE

The stream's WebSocket library (`tungstenite`, through `tokio-tungstenite`) logs **every frame it sends and receives at
TRACE through the `log` crate**, outside the SDK's control. That includes the stream's connect frame, which carries your
**access token**, and every tick. The library has no switch to turn this off, and the SDK enables no `log` feature that
would change your program's logging. The frames reach your output only if your program collects `log` records at TRACE
(a `log` logger such as `env_logger`, or `tracing-log`'s bridge into `tracing`) for the targets `tungstenite` or
`tokio_tungstenite`. Keep those targets off:

- with `tracing-subscriber`'s `env-filter`: `RUST_LOG=info,tungstenite=off,tokio_tungstenite=off`, or a filter that
  lists only the `tradesmart*` targets (`RUST_LOG=tradesmart=info,tradesmart.orders=info`);
- with `Targets` (above): list only the `tradesmart*` targets, as the example does; any other target is off;
- with `env_logger`: `RUST_LOG=info,tungstenite=off,tokio_tungstenite=off`.

Never ship a TRACE-everything filter (`RUST_LOG=trace`) in a program that opens a stream. As a reminder, when a stream
starts while your `log` logger takes any of those targets at TRACE (asked through the `log` crate, so a `tracing`
subscriber reached through the `log` bridge counts too), the SDK logs one WARNING on `tradesmart.stream`, once per
process: `the WebSocket library logs every frame at TRACE, including the connect frame with the access token; turn the
targets tungstenite and tokio_tungstenite off`. The WARNING goes through `tracing` when a `tracing` subscriber on the
thread `start()` runs on (for the blocking `TradeSmartStream`, the SDK's runtime thread) takes WARN on
`tradesmart.stream`, and through `log` (same target, at WARN) otherwise, so a program with only a `log` logger such as
`env_logger` sees it too. The SDK sends it one way only; if your program turns on `tracing`'s `log-always` feature,
which copies every `tracing` event to `log` as well, it may appear twice. It changes nothing in your logging; turning
the targets off is yours to do.

## Logging and several accounts

The outcome lines carry the endpoint and the id, not the account: if you run several clients, add the client id to your
own span (`client.client_id()`), as `tracing` spans are yours to create.
