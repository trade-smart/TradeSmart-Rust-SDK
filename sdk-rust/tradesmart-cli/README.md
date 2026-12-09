# tradesmart-cli

The `tradesmart` login command of the [TradeSmart SDK for Rust](https://crates.io/crates/tradesmart): log in to
TradeSmart once a day in the browser and save the day's access token where `TradeSmart::from_env()` finds it.

```sh
cargo install tradesmart-cli
tradesmart login        # the default: log in in the browser and save the token
tradesmart token-path   # print the token file path
tradesmart logout       # delete the saved token (--forget-keys: also the saved keys)
```

Every TradeSmart SDK's login command saves the same login, so one login serves them all. Every option, the exit codes
and the files written are in the
[login guide](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/docs/guide/login.md).

Licensed under the Apache License 2.0; see LICENSE and NOTICE.
