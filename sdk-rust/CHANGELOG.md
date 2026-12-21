# Changelog

All notable changes to the TradeSmart SDK for Rust (the crates `tradesmart` and `tradesmart-cli`, released together
with the same version) are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [2.4.0] — 2026-12-21

Default `User-Agent`: `tradesmart-rust/2.4.0`. A minor release: the sandbox switch, which lets the same program run
against TradeSmart's sandbox (its test environment) and against your live account. The crates `tradesmart` and
`tradesmart-cli` stay at one version.

### Added

- **`ClientConfig::environment`** (an `Option<Environment>`: `Environment::Production` or `Environment::Sandbox`;
  `None`, not set, means production), the four constants `SANDBOX_BASE_URL`, `SANDBOX_WS_URL`,
  `SANDBOX_AUTHORIZE_URL` and `SANDBOX_SCRIPT_MASTER_BASE_URL`, and the method `environment()` on `AsyncTradeSmart`,
  `TradeSmart`, `AsyncTradeSmartStream` and `TradeSmartStream`. In the sandbox every address left at its production
  default is replaced when the client or stream is built, and the production host, a non-ASCII host and a `%` or `\`
  in the host part (an encoded host) are refused in `base_url`, `ws_url` and `authorize_url`. `Debug` of a client or stream shows the environment, and a sandbox client or stream logs one INFO
  line (`sandbox environment: REST host <host>`). Any other value of the `ClientConfig::from_map` key `environment` is an
  `Error::Configuration`.
- **`TRADESMART_ENVIRONMENT`**, read by `from_env`, `from_env_with`, the streams' `from_env` and the login command only
  (`production` or `sandbox`; a bad value, or one that contradicts the config, is an `Error::Configuration`). The
  sandbox reads its own variables (`TRADESMART_SANDBOX_CLIENT_ID`, `TRADESMART_SANDBOX_ACCESS_TOKEN`,
  `TRADESMART_SANDBOX_APP_KEY`, `TRADESMART_SANDBOX_SECRET_KEY`, `TRADESMART_SANDBOX_TOKEN_FILE`) and its own saved
  login; neither environment reads the other's.
- **`tradesmart login --sandbox`**, also `token-path --sandbox` and `logout --sandbox` (or
  `TRADESMART_ENVIRONMENT=sandbox`): the sandbox login page, `sandbox-token.json` (it holds `"environment": "sandbox"`)
  and `sandbox-credentials.json`. The command never saves over or removes a login of the other environment, and a
  client refuses a saved login of the other environment.
- The guide page "The sandbox", the example `sandbox` and the conformance vectors `environment.json`.
- **`impl FromStr for Environment`**: `"sandbox".parse::<Environment>()` takes exactly `production` or `sandbox`, the
  rule of `ClientConfig::from_map`; anything else is `Error::Configuration`
  (`environment must be 'production' or 'sandbox'`).
- **Telling the environments apart.** When `TRADESMART_ENVIRONMENT` (not `--sandbox` or the config) chose the sandbox,
  the login command prints
  `(selected by TRADESMART_ENVIRONMENT=sandbox; unset it, or set it to production, for your live account)` after its
  first line (`logout` and `token-path` on stderr), and `from_env` adds it to its errors (also the error of the first
  call when an app key let `from_env` build a client without a token). A production `from_env` that finds no saved
  login but a sandbox one in the default folder says so. The sandbox login asks `Sandbox client id: `,
  `Sandbox app key: ` and `Sandbox secret key: `, and names a production variable it ignores right before asking for
  that value (`TRADESMART_CLIENT_ID is ignored in the sandbox; set TRADESMART_SANDBOX_CLIENT_ID`); its saved line says
  when `from_env` uses the file.
- A production client or stream with an address on the sandbox host (for example built from a sandbox client's
  `config()`, or with the sandbox URLs typed by hand) logs one WARN event per address with the target `tradesmart`:
  `environment 'production' uses the sandbox host in base_url; for the sandbox set environment sandbox; for production
  build the client from a default config, not from a sandbox client's config`. Setting the sandbox environment (and
  removing the URLs) ends it.
- The `login` service of `compose.yaml` passes `TRADESMART_ENVIRONMENT` and the sandbox client id, App Key, Secret Key
  and access token variables (not a token-file variable: a host path means nothing in the container).

### Changed

- **One stream per login is now documented, and the log says when it is the likely problem.** TradeSmart
  keeps only the newest stream connection of a login, so two streams of one login close each other in a
  loop. When the server closes a stream normally (code 1000), the warning now reads `WebSocket connection
  closed by the server (code 1000); reconnecting. If this repeats, another stream is probably using this
  login: ...` instead of `WebSocket connection lost; reconnecting`. Reconnecting itself is unchanged.
- **The live option chain takes common names on BFO.** `stream.option_chain(Exchange::Bfo, "SENSEX", options)` now
  opens the options the exchange files under `BSXOPT`; so do `BANKEX`, `SENSEX50` and the BSE stock names. The codes
  work as before. When nothing matches on BFO, the error lists the closest names with their codes (`SENSEX (BSXOPT)`).
- `historical_data` (`TPSeries`) calls are now limited client-side to 500 per minute (was 1000); the per-second limit
  (100) and the quote limits are unchanged.
- `config()` of a client holds the resolved configuration (its `environment` set); `ClientConfig::default()` itself
  leaves it unset. `build_authorize_url` resolves the environment of its configuration first.
- The `Debug` of a client shows the environment in both environments
  (`AsyncTradeSmart { client_id: "X", environment: production }`), and so does a stream's.
- For production users: `config()` of a client built from a configuration that leaves `environment` unset now reports
  `environment: Some(Environment::Production)`;
  `from_env`, `from_env_with` and the streams' `from_env` return an `Error::Configuration` when
  `TRADESMART_ENVIRONMENT` holds anything but `production` or `sandbox` (blank is unset), instead of ignoring it; and
  `tradesmart login` and `logout` first read the existing token file's environment: they refuse to save over, or
  remove, a sandbox login, naming the logout command that removes it. On Windows a printed command whose path is
  quoted for PowerShell only is followed by `(PowerShell)`, in these refusals and in the forget-keys hints too.
- An `Error::Authentication` the server sent (and a refused `generate_session`) ends with the client's environment and
  REST host, for example `(this client: production, v2api.tradesmartonline.in)`; a stream's authentication reject
  with `(this stream: <environment>, <WebSocket host>)`.
- A stream built with `from_client` and a `StreamOptions::config` of the other environment: the error now ends with
  `leave environment unset in the stream's config (or pass no config) and the stream takes the client's`.

## [2.3.0] — 2026-12-09

The first version of the TradeSmart SDK for Rust. **TradeSmart SDK behaviour 2.0 — full**; it matches the Python SDK
2.3.0 (order rate limit 600 a minute, typed price-band refusals).

- `AsyncTradeSmart` (tokio) and `TradeSmart` (blocking, feature `blocking`, default): every REST call of the contract,
  orders with GTT and OCO, sliced orders, the script master, option chains.
- `AsyncTradeSmartStream` and `TradeSmartStream`: handlers and `messages()`, reconnects, snapshots, live option chains.
- Exact numbers (`rust_decimal`), open enums, `#[non_exhaustive]` models, one `Error` enum with the contract's class
  predicates; orders are never retried and an unclear outcome is `Error::OrderStatusUnknown`.
- Benchmarks and allocation budgets for the tick and order paths; the user guide, the "Latency" page and runnable
  examples.
- The login command `tradesmart login | token-path | logout` (crate `tradesmart-cli`, `cargo install tradesmart-cli`;
  its implementation is the library's `tradesmart::cli` module, feature `cli`): browser login with a local redirect
  server on `127.0.0.1` (the `Host` and page-load checks, the first code wins), a paste fallback on a busy port, after
  120 s or with `--no-browser`, the account check, and the token and saved keys (`credentials.json`) shared with every
  other TradeSmart SDK's login command. The `from_env` error without a login names the login command first.
- Option Greeks (`tradesmart::greeks`): `black76`, `black_scholes`, `implied_volatility` and `greeks_from_price`, with
  the expiry-day statuses and no NaN or infinity in a result; the records `Greeks` and `OptionGreeks`. A new error
  variant, `Error::Value` (the contract's `ValueError`), for an invalid argument to such a helper. The guide page
  "Option Greeks".
- Option-chain analytics (`tradesmart::analytics`): `pcr` (by open interest or volume, `PcrBy`), `max_pain`,
  `classify_buildup` and `buildup_from_snapshot`, the snapshot methods `pcr` and `max_pain`, the records `MaxPain` and
  `BuildupReading`, with `ChainRow` and `OptionChainSnapshot`. The guide page "Option-chain analytics".
- The derived reads on both clients: `option_greeks` (with `OptionGreeksOptions`: the option from the script master,
  Black-76 on the selected and quoted future, carried to the option's expiry, or Black-Scholes-Merton on a given spot;
  at most two `GetQuotes`), `option_chain_snapshot` (the chain plus one quote per contract, one after another,
  contract-specific failures listed in `missing`) and `buildup` (one quote and today's one-minute candles, basis
  `since_open`).
- The offline broker (feature `testing`): `tradesmart::testing::OfflineBroker`, a loopback server the real clients talk
  to (and `memory_client()`, the same state in memory), with orders driven by the test (accept, fill, trigger,
  cancel, reject), order, trade and position books, GTT and OCO alerts, instruments, quotes and candles, account
  state, fixed replies and failure drills (`Drill`); setters refuse unknown fields and values that are not numbers
  with `Error::Value`. Its port also serves the stream and the script master: `stream()` builds a real
  `AsyncTradeSmartStream` that gets `om` after every order change, `pm` after a fill and `tf`/`df` after `tick()`,
  with the stream drills `drop_stream()`, `refuse_stream_login()`, `silence_stream()` and `resume_stream()`; live option
  chains and `instruments()` read the instruments the test added. `close()` stops the streams it built, then the
  server, then removes the private folder (`instruments_dir()`), within 5 s, as one task that a cancelled `close()`
  cannot interrupt (every `close()` returns once it has finished); dropping the broker, from any thread, does the same in the background on the runtime it was started on.
- On docs.rs every feature-gated item (`TradeSmart` and `TradeSmartStream` under `blocking`, `tradesmart::testing`,
  `tradesmart::cli`) shows the feature it needs.
- The runnable examples `greeks`, `analytics` and `offline_broker` (the last runs offline: `cargo test -p examples
  --features testing`) and the guide pages for Greeks, analytics, the login command and testing.
- `request()` makes every call choose read or write: `RequestOptions` has no `Default`; build it with
  `RequestOptions::read()`, `RequestOptions::write()` or `RequestOptions::new(state_changing)` (its `state_changing`
  field is a `bool`), so a write the SDK does not know by name is never retried by mistake.
- `instruments()` parses a script-master file once per file version and client (tasks asking at the same time share
  the parse) and returns a copy of the cached rows; the client keeps the rows of each exchange read until the file
  changes or the client saves a new one.
- A stream that starts while the program's `log` logger takes the WebSocket library's targets (`tungstenite`,
  `tokio_tungstenite`) at TRACE logs one WARNING on `tradesmart.stream`, once per process: those records include the
  connect frame with the access token. `log` is a direct dependency, used only for this check.
- A client built with a plain `http://` URL, or a stream with a plain `ws://` URL, to a host that is not loopback logs
  one WARNING per such setting (`tradesmart.transport`, `tradesmart.stream`), naming the setting, never the URL.
- An async stream's `stop()` and `close()` return within about 4 s plus the closing handshake even when a handler
  blocks its thread: such a handler is left running after 4 s, with one WARNING.
- Pooled REST connections are replaced once they are 10 minutes old, even in steady use, so a change of the API host's
  address is followed; a request in flight is never cut. Opening and discarding a connection are logged at DEBUG on
  `tradesmart.transport`, with the reason.
- A new connection to a host with several addresses tries them in turn, alternating IPv6 and IPv4, and starts the next
  one 250 ms after the previous one if that has not answered (the first to connect wins), so an address that never
  answers does not take the whole `connect_timeout`.
- In the guide, the "Logging" page lists only the events the SDK logs and shows the order outcome line as written
  (`order_id=<id>`); "Async, blocking and cancellation" says the client's `close()` does not wait for calls in flight and
  that a REST call on a runtime without the time driver is refused before sending; "Configuration" says waiting orders
  are not served in arrival order; "Latency" has a "Head-of-line" section (the blocking client's one worker thread,
  the connection slots shared by orders and reads).
- Gated instruction benchmarks of a whole `place_order` call over an in-memory transport and of the stream reader's
  whole work on one frame up to `messages()`, and a wall-clock report of a tick to a handler and to `messages()` on both
  runtime flavours and of the blocking client's hop; the "Latency" page quotes them.
- The saved files: on Linux and macOS the login command warns when the folder of the token file can be written by group
  or others (it is never changed); on Windows reading a token or saved-keys file that other users can read, or whose
  access list cannot be read, logs a `WARN`, and the login command holds its redirect port exclusively
  (`SO_EXCLUSIVEADDRUSE`), so no other program can listen on it beside the command; a port in use, recently used or
  reserved by Windows is reported as such. On Windows the login command reads back the access list of each file it
  saves before writing to it: on a drive that cannot restrict access (FAT32, exFAT) the save fails, naming the folder,
  and removes the new file (a folder the save created stays, empty; the token: exit code 1; the saved keys: a warning).
- The stream's WebSocket-trace WARNING also reaches a program with only a `log` logger (`env_logger`, no `tracing`
  subscriber): it goes through `tracing` when a subscriber on the thread `start()` runs on (for the blocking
  `TradeSmartStream`, the SDK's runtime thread) takes it, else through `log` on `tradesmart.stream`; one of the two
  (unless the program turns on `tracing`'s `log-always` feature). "Your first order" has a line on keeping those
  targets off.
- The DEBUG response line on `tradesmart.transport` carries the reply's top-level `stat` word when it is one of the
  contract's words (`POST /PlaceOrder -> HTTP 200 stat="Ok"`), else `stat=<other>`; the script master logs at DEBUG
  on `tradesmart.instruments` a download saved, a re-check answered "not modified", and a saved file still current
  (nothing downloaded).
- A parsed script master replaced by a newer file, or dropped after a save, is freed after the client's row-cache lock
  is released and, when replaced inside a task, on tokio's blocking pool; so is an index that a call (a derived read,
  a sliced order, a live chain) still held when its entry went, once that call lets go of it. A large index never
  holds up the runtime's thread or a concurrent caller.
- "Latency" says that a pooled connection is replaced at 10 minutes old, so the next call, an order included, may pay
  a new handshake (a failed connect then sends nothing), and how a periodic cheap read takes that off the order path.
- The login command's Ctrl+C: a program ends a command still running after Ctrl+C only once
  `tradesmart::cli::Interrupt::claim_exit` returned `true`, a claim atomic with the command's start of the save. Once
  the save began the claim fails and the command finishes with its own exit code; a claim that wins first, or a Ctrl+C
  that came before the exchange's reply was taken, stops the command with "Cancelled." and nothing saved.
- The overflow error of the Greeks' carry forward writes its inputs in Python's float text (`-1e+20`, `5e-05`), and
  the analytics strip text as Python's `str.strip()` does (U+001C to U+001F included).
