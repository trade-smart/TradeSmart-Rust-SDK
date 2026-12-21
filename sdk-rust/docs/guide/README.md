# TradeSmart SDK for Rust: user guide

`tradesmart` is TradeSmart's official Rust crate for the [TradeSmart API V2](https://apidocs.tradesmartonline.in/v2/):
log in, read your account, find instruments, place and manage orders, and stream live prices and order updates, from
Rust 1.85 or newer on tokio, or from a program with no async runtime at all.

This guide is for traders and developers who want to automate trading on a TradeSmart account. You do not need to read
the SDK's source: everything you need is here, in the [reference](reference.md) and on
[docs.rs](https://docs.rs/tradesmart). **TradeSmart SDK behaviour 2.0 — full**: everything the shared behaviour
contract defines is implemented, including the option Greeks, the option-chain analytics, an offline broker for tests
(feature `testing`, the [testing](testing.md) page) and the `tradesmart` [login command](login.md).

## The 10-minute path

1. **Get API access** on the TradeSmart web platform: generate an API key with your static IP and the Redirect URL
   `http://127.0.0.1:8080/callback`. The dashboard shows an **App ID**; that is the **App Key** of this SDK.
2. **Add the crate**: `cargo add tradesmart`.
3. **Log in** once a day (the token is valid until 06:00 IST): `cargo install tradesmart-cli`, then `tradesmart login`
   (any TradeSmart SDK's login command works too), or from your own program (the `login` example).
4. **Call the API** with `AsyncTradeSmart::from_env`: no keys in your code.
5. **Place, check, modify and cancel** your first order.

Step by step, with copy-paste code: **[Your first order in 10 minutes](getting-started.md)**.

## About the code on these pages

Every Rust block on these pages is compiled by the repository's tests, so none of it rots. A block is either a whole
program (it has a `fn main`) or a function that takes the client, for example `async fn show(client: &AsyncTradeSmart)`:
put its body where you have a client. Blocks that connect are compiled but not run. Blocks that place, modify or cancel
an order change your real account: run them only on a test account, with prices far from the market as shown.

## Pages

| Page | What is in it |
| --- | --- |
| [Getting started](getting-started.md) | API access, install, login, first call, first order (place, status, modify, cancel) |
| [Login command](login.md) | `tradesmart login`, `token-path` and `logout`: install, every option, the files, the exit codes |
| [The sandbox](sandbox.md) | TradeSmart's test environment: get access, log in with `--sandbox`, switch your code, go live |
| [Configuration](configuration.md) | Creating a client, environment variables, every `ClientConfig` setting, rate limits, retries, connections |
| [Orders](orders.md) | Every order call, prices, validation, the status lifecycle, recovery, sliced orders, GTT and OCO orders |
| [Streaming](streaming.md) | Handlers, `messages()`, backlog, reconnects, snapshots, live option chains |
| [Option Greeks](greeks.md) | Black-76 and Black-Scholes-Merton prices and Greeks, implied volatility, the expiry-day statuses |
| [Option-chain analytics](analytics.md) | Put-call ratio, max pain, open-interest buildup |
| [Instruments and market data](instruments.md) | Search, the script master, quotes, candles, option chains, raw requests |
| [Errors](errors.md) | The `Error` enum, predicates, what "unknown" means, troubleshooting |
| [Logging](logging.md) | `tracing` targets, what is logged and what never is |
| [Async, blocking and cancellation](async-blocking-and-cancellation.md) | Dropping a future, a timeout around an order, the blocking client, handlers, shutdown |
| [Latency](latency.md) | Warm connections, rate-limit mode, runtimes, the tick-to-order pattern, measured numbers and their limits |
| [Testing your code](testing.md) | Testing code that uses the SDK |
| [Reference](reference.md) | Every method, type and error in one page |
| [Versioning and support](versioning.md) | Version numbers, the Rust floor, what the compatibility promise covers |
| [Deviations](deviations.md) | Where the Rust SDK differs from the Python reference, and why |
| [Architecture](architecture.md) | How the SDK is built |

Runnable programs are in the repository's `examples/` folder; each is described where it is used. `greeks`,
`analytics` (without `--live`) and `offline_broker` (built with `--features testing`) need no account.
