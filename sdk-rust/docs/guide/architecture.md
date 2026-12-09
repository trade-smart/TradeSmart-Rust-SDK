# Architecture

## One contract, several SDKs

TradeSmart publishes SDKs for several languages. All of them follow one written behaviour contract and pass the same
conformance vectors, so a method means the same thing in each. The Rust SDK adds only what Rust needs: tokio, types, and
benchmarks that keep its own overhead small.

## Dependencies

The library's runtime dependencies are `tokio`, `hyper` (HTTP/1.1 only) with `hyper-util`, `http`, `http-body-util` and
`bytes`, `rustls` with `tokio-rustls` and `rustls-platform-verifier`, `ring`, `tokio-tungstenite`, `futures-core` and
`futures-util`, `rust_decimal`, `chrono`, `tracing`, `zip`, `zeroize`, and `libc` (Unix) or `windows-sys` (Windows).
There is no `serde` and no `reqwest`: the JSON reader and writer are the SDK's own, so numbers keep their exact text
until a field converts them. Every dependency has `default-features = false`. The SDK installs no global rustls
provider, `tracing` subscriber, panic hook or signal handler. The login command (feature `cli`) adds hyper's server
side (its local redirect server); its binary, the `tradesmart-cli` crate, adds only tokio's Ctrl+C support in its own
`main`.

## Areas

A map of `tradesmart/src/`:

| Area | What is there |
| --- | --- |
| `client/` | `AsyncTradeSmart`, the one call path (`engine.rs`), the endpoint methods, params and options types, validation, outcome logging |
| `blocking/` | `TradeSmart`, `TradeSmartStream` and the blocking live chain over a private runtime thread |
| `stream/` | The stream engine (connect, heartbeat, reconnect, snapshots), delivery (handlers, backlog, `messages()`), live option chains, generated message types |
| `models/` | Generated response models and open enums (`*_gen.rs`), the OCO readers |
| `greeks/` | The public `tradesmart::greeks`: the option models, the implied-volatility solver, the normal law, the contract selection (`contracts.rs`), the future's carry (`carry.rs`) and the generated `Greeks` records; the only float maths in the library (exempt from the float-free scan) |
| `analytics/` | The public `tradesmart::analytics`: `pcr` and `PcrBy`, `max_pain`, `classify_buildup`, `buildup_from_snapshot`, the snapshot methods, and the generated `MaxPain` and `BuildupReading` records |
| `core/` | Sans-IO pieces: the JSON reader, `jData` encoding, request names, classification, success words, redaction, rate limiter, retry policy |
| `net/` | The connection pool, TLS, the proxy tunnel, the transport seam, failures |
| `instruments/` | Script-master download, freshness, parse and row cache |
| `testing/` | Feature `testing`: the offline broker (its state, REST routes and reply shapes, the script master, the loopback hyper server and the in-memory transport; the stream server on the same port through tokio-tungstenite's accept, its protocol and the lifecycle); it reuses the SDK's own `jData` decoder and redaction |
| `token/`, `os/` | The saved login's store, the saved keys, and the small operating-system layer (the only `unsafe`, held there by a test and by clippy's `undocumented_unsafe_blocks` and `multiple_unsafe_ops_per_block`: file owners and access lists, the no-echo key prompt, the login command's exclusive redirect port on Windows) |
| `cli/` | The `tradesmart` login command (feature `cli`): arguments, the login, the local redirect server, prompts, the browser opener; the `tradesmart-cli` crate's binary only calls `cli::run` |
| `auth.rs`, `env.rs` | `AccessToken`, the login URL and checksum; the environment and the credential search of `from_env` |
| `config.rs` | `ClientConfig`, its validation and `from_map` |
| `error.rs`, `log.rs` | The `Error` enum and its predicates; the `tracing` targets and the redacting log text |
| `payload.rs`, `price.rs`, `round.rs` | The request payload, `Price` (exact wire text) and `round_to_tick` |
| `raw.rs`, `text.rs`, `time_input.rs` | The wire object (`raw()`), the shared-memory text type, `TimeInput` |
| `secret.rs`, `version.rs` | `Secret` (wiped on drop, never shown) and the version constant |
| `bench_api.rs` | Hidden seams for the benchmarks, compiled only with `--cfg tradesmart_bench` |
| `conformance/` | Test-only: one module per shared vector file, driving the real client |
| `testsupport/` | Test-only: the in-memory transport, WebSocket servers, the isolated environment, log capture |
| `alloc_budget_tests.rs` | Test-only: the allocation budgets of the tick and order paths |
| `signup.rs` | The sign-up link constant of the documentation and the login command's first-login line (`cfg(any(test, feature = "cli"))`) |

## Layers

1. **Sans-IO core.** Building a request, encoding `jData`, classifying a reply and deciding a retry are plain functions
   with no I/O, shared by both clients.
2. **Transport.** An own connection pool over `hyper::client::conn::http1`. A request counts as sent when it was handed to
   hyper; a failure or drop after that is possibly sent.
3. **Engine.** One path for every method: closed and token checks, rate limit, build, send, classify, outcome log.
4. **Clients and streams.** `AsyncTradeSmart` (an `Arc` inside, so a clone shares everything), the blocking wrapper, and
   the stream.

## Order safety

A state-changing call reaches the server at most once. The pool never resends, the engine never retries, and every
failure after the hand-off is `OrderStatusUnknown`. Success needs the call's observed status word, a non-blank id and no
error text. Parameters are validated before the engine runs, so an invalid order sends nothing and logs no outcome.

## Models

Response models are generated from the shared `models.json`: `#[non_exhaustive]` structs with public snake_case fields,
`Option` for every value that may be missing, `Decimal` for prices, `Text` for ids, and `raw()` and `extra()` for the wire
object. Do not edit generated files.

## No global state

Nothing mutable is shared between clients except one process-wide flag: the WebSocket-trace WARNING is logged once
per process. Each client has its own pool, limiter, token, shapes registry and logging fields, so several accounts run
side by side in one process.

## Testing

Tests needing private seams live inside the crate (`#[cfg(test)]`): the conformance vectors, unit tests and loopback
tests over an in-memory transport, which is where almost every behaviour test is. `tradesmart/tests/` holds the
offline broker's public-API test (`offline_broker.rs`, under `--features testing`), the login command's end-to-end tests (`cli_login.rs`, under `--features cli`) and the repository checks: the
layout and dependency rules, the public-text rules, the float-free scan and the scans of the live suite and the
live-order driver; the checks read
the workspace, so they are left out of the published package. The documentation is compiled: the `examples` crate
includes every guide page but one as a doctest; the testing page needs the `testing` feature, so `tradesmart` compiles it
itself (`cargo test -p tradesmart --features testing --doc`). The crate page is the crate's root rustdoc.
The read-only live suite (`livetests/`) runs only on request, against the real service. The live-order driver
(`livedriver/`, never published) is the program a shared test harness starts to place its test orders with this SDK;
its one seam into the library (a response tap that only observes, and the selected environment's token file for its
client) is compiled only with the compiler flag
`--cfg tradesmart_livedriver`, so no user's build, the documentation and the public API file never have it
(`CONTRIBUTING.md` has the commands).
