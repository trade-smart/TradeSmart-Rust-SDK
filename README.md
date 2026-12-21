# TradeSmart SDK for Rust

The official Rust SDK for the [TradeSmart API V2](https://apidocs.tradesmartonline.in/v2/), from
TradeSmart Fintech Securities Limited. Log in, read your account, find instruments, place and manage
orders (GTT, OCO and sliced orders included), stream live prices, order updates and live option
chains, compute option Greeks and analytics, log in with the `tradesmart` command, and test against
an offline broker, from Rust 1.85 or newer, async on tokio or blocking. Version **2.4.0**.
**TradeSmart SDK behaviour 2.0 — full.**

## Install

```sh
cargo add tradesmart
cargo install tradesmart-cli   # the `tradesmart` login command
```

You need a TradeSmart account and an API app (App Key and Secret Key), which you create yourself,
free, on the [TradeSmart web platform](https://web.tradesmartonline.in/api). Register your static IP,
and `http://127.0.0.1:8080/callback` as the Redirect URL.

No TradeSmart account yet? [Open one online](https://signup.tradesmartonline.in/?utm_source=RustSDK&utm_medium=Organic&utm_campaign=SDK_Open_Demat&utm_content=readme&channel=Organic&platform=web).

## Quick start

Log in once a day (the token is valid until 06:00 IST) with `tradesmart login` (the Python,
JavaScript, Java, .NET and Go SDKs' login commands save the same login), or set
`TRADESMART_CLIENT_ID` and `TRADESMART_ACCESS_TOKEN`
([details](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/getting-started.md#3-log-in-once-a-day)).
The crate page has the first program:
[`sdk-rust/tradesmart/README.md`](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/tradesmart/README.md#quick-start).

## Next steps

- **[Your first order in 10 minutes](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/getting-started.md)**:
  API access, login, and a first order placed, checked, modified and cancelled.
- **[User guide](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/README.md)**:
  orders, streaming, instruments, option Greeks and analytics, the login command, async and
  blocking use, errors, configuration, logging, latency, testing with the offline broker and the
  reference.
- **[The sandbox](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/sandbox.md)**:
  TradeSmart's test environment: one switch (`ClientConfig::environment` or `TRADESMART_ENVIRONMENT=sandbox`), its own
  login (`tradesmart login --sandbox`), files and variables.
- **[API reference on docs.rs](https://docs.rs/tradesmart)**.
- **[Examples](https://github.com/trade-smart/TradeSmart-Rust-SDK/tree/main/sdk-rust/examples)**:
  runnable programs.
- **[`specifications/`](https://github.com/trade-smart/TradeSmart-Rust-SDK/tree/main/specifications)**:
  the behaviour contract, conformance vectors and fixtures every TradeSmart SDK follows.

## Repository layout

| Folder | What is in it |
| --- | --- |
| [`sdk-rust/`](https://github.com/trade-smart/TradeSmart-Rust-SDK/tree/main/sdk-rust) | The Cargo workspace: the `tradesmart` library, the `tradesmart-cli` login command, tests, user guide, examples |
| [`specifications/`](https://github.com/trade-smart/TradeSmart-Rust-SDK/tree/main/specifications) | The language-neutral behaviour contract, vectors and fixtures |

## Support

- Bugs and questions: [GitHub issues](https://github.com/trade-smart/TradeSmart-Rust-SDK/issues).
- Security issues: [SECURITY.md](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/SECURITY.md).
- Account and API access: `support@tradesmartonline.in`.
- Contributing: [CONTRIBUTING.md](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/CONTRIBUTING.md).

## Licence

Apache License 2.0, see [LICENSE](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/LICENSE)
and [NOTICE](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/NOTICE).
Copyright (c) 2026 TradeSmart Fintech Securities Limited.
