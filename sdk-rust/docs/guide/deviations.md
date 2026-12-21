# Deviations from the Python reference

The Rust SDK follows the shared behaviour contract and passes the same conformance vectors as the Python reference. Where
it differs, on purpose or because Rust's types or tokio's rules differ, it is listed here with the reason.

## Shape of the API

- **Cancellation is dropping the future.** After the hand-off the outcome is logged as unknown but the caller receives no
  value ([Async, blocking and cancellation](async-blocking-and-cancellation.md)).
- **Optional parameters are setters** on params and options types. A required value left unset is refused at the call
  (`RequestValidation`, naming the wire key); a missing always-required field cannot be written through `new(..)`.
- **`new(..)` takes the identity and at most one quantity**; every price and trigger is a setter, so two numbers cannot
  be swapped silently. **OCO legs** are the exception that stays risky: `PlaceOcoParams::new(.., stop_loss, target)` and
  `ModifyOcoParams::new` take two `OcoLeg` values, and a swapped pair compiles. The BUY and SELL trigger comparison
  refuses a swapped pair; it compares only the triggers.
- **Enums are open** (`Unknown(text)`); `StreamState` is closed.
- **`from_env` blocks the calling thread** for a short file read (Python's does too); call it before async code or in
  `spawn_blocking`.
- **`interval` is a `u32`**: a negative or fractional interval cannot be written, so the shared test cases that pass
  one do not apply to Rust; the type refuses them at compile time.
- Non-instrument subscribe arguments and invalid UTF-8 strings cannot be expressed in Rust's types, so those shared test
  cases do not apply either.
- **`AccessToken` has no `raw`.** Python's token keeps the whole `GenAcsTok` reply; the Rust `AccessToken` keeps only
  the fields it reads (the token, `susertoken` and the refresh token as `Secret`s, the issue and expiry times,
  `expires_in`, `user_id`, `account_id`, `uname`). The reply holds the tokens themselves, so keeping it would leave a
  second, unwiped copy of them in memory.
- **Unknown-shape warnings are per client** (a registry on each client), not process-wide.

## The login command

The `tradesmart` command (crate `tradesmart-cli`, the library's feature `cli`) follows the Python command's rules,
messages and files. The differences:

- **Installed as its own program**, `tradesmart` (`cargo install tradesmart-cli`), not run through the language
  (`python -m tradesmart`). The messages name `tradesmart login` and `TradeSmart::from_env()`.
- **Ctrl+C reaches the library as a value.** The library installs no signal handler: `tradesmart::cli::run` takes an
  `Interrupt` that the program triggers. The `tradesmart` binary triggers it on Ctrl+C; a key prompt gets the terminal's
  echo back at once, and a prompt still blocked in a read of the terminal one second later is ended by the binary
  itself with "Cancelled." and exit code 1 (the line is written once, by whichever ends the command). Once the code has
  been exchanged the interrupt no longer stops it: the command finishes (saving the token and keys unless the account
  check or the save itself fails) and exits with its own code (`Interrupt::is_committing`). The binary ends the
  command only after `Interrupt::claim_exit` returned `true`, a claim atomic with the start of the save: the binary
  never ends a save, and a command whose exit was claimed first never begins one.
- **`run` refuses to run inside a tokio runtime** (exit code 2), since it runs a runtime of its own.
- **The command-line errors** read `tradesmart: error: <problem>` followed by a pointer to `--help`, and `--help` (or
  `-h`) anywhere on the line prints the help, as the Go command does; Python's `argparse` words them its own way.
  `--port` takes digits with an optional `+` (Python's `int` also takes `_` separators).
- **The login page's address is always printed**, also when the browser opened (a machine without a browser often
  reports success anyway).
- **A key prompt reads standard input.** Without a terminal it warns once and reads the line (Python's `getpass` may
  read the terminal device itself).
- **Saved keys are reachable only through the command.** `tradesmart login` and `logout --forget-keys` read, write and
  remove `credentials.json`; the library has no public function for it (Python's `tradesmart.cli` module functions are
  importable). A program that wants the keys reads its own settings.
- **`"version": true` in `credentials.json` is refused**, as Go and .NET do (the file must carry the number `1`);
  Python accepts it, since its `True == 1`.
- **A link from `credentials.json` to another environment's saved keys** is reported as `<path>: the file is a link to
  another environment's saved keys (<name>); ...`, the saved-keys file's own message.

## The sandbox

- **`ClientConfig::environment` is an `Option<Environment>`**: `None` is "not set" (Python's `None`), `Some(Environment::Production)` and
  `Some(Environment::Sandbox)` are the two values; `Environment` is `#[non_exhaustive]`. `ClientConfig::from_map` takes the key `environment`
  as the text `production` or `sandbox` (`ConfigValue::Null` is "not set"; any other value, a blank text included, is refused).
- **The login command named in a message is `tradesmart login`** (and `tradesmart login --sandbox`), not Python's `python -m tradesmart
  login`; the conformance runner maps the one to the other. The sandbox login hint of a `from_env` error names the same
  commands as production's, each with `--sandbox`.
- **A stream built from a client** that is given a `StreamOptions::config` of the other environment is refused with
  `Error::Configuration` (the text is not pinned by the contract; it ends with the fix: "...; leave environment unset in the
  stream's config (or pass no config) and the stream takes the client's").
- **The sandbox's INFO line** (`sandbox environment: REST host <host>`) is logged on the target `tradesmart` (Python's logger `tradesmart`).
- **Saving over or removing a login of the other environment** judges the file with a bounded read of a file of any mode
  (no owner or mode check), so a world-readable other-environment file is still refused; a file whose environment cannot be
  read (not JSON, an unknown `environment`) is not judged and a login saves over it.

## Offline broker

- **REST over loopback, or in memory.** `OfflineBroker::client()` talks to a real HTTP server on `127.0.0.1`, so the
  client's own connection pool and transport run as in production; `memory_client()` is the in-memory form of Python's
  reference. Over loopback a `Drill::ConnectError` resets the connection once the request head arrives: the client has
  written the request by then, so a read gets `Error::Network` and an order `Error::OrderStatusUnknown` (Python's
  in-memory drill fails before anything is sent: a `NetworkError` for both). `memory_client()` behaves as Python does
  for its REST calls only: **only those calls are in memory**. A stream built from it with
  `AsyncTradeSmartStream::from_client` still connects to the broker's loopback port; `broker.stream()` uses a loopback
  client of its own.
- **The broker is closed by `close()` or by dropping it.** A Rust client or stream holds no reference to the broker that
  built it; keep the broker alive for as long as its clients and streams are used. The broker holds its streams weakly,
  so a stream you drop stops by itself. If the runtime the broker was started on has shut down, there is nothing left
  to stop when it is dropped.
- **One port, and one stream form.** The stream connections, the REST calls and the script master share the broker's
  loopback port (Python runs its stream server on a port of its own, on a thread). `stream()` builds an
  `AsyncTradeSmartStream` with the handlers of a `StreamOptions` (Python's `stream()` builds the sync stream and
  `async_stream()` the async one, with keyword callbacks); the blocking `TradeSmartStream` is built from a blocking client
  of `client_options()`. `close()` stops every stream `stream()` built, async ones included (Python's `close()` stops
  only its sync streams), then the server; dropping the broker does the same in the background.
- **Typed inputs.** The setters take wire text pairs (`set_quote`, `set_candles`, `set_funds`, `set_user`) or `Payload`s
  (`set_holdings`, `set_positions`), `set_reply` takes JSON text, the place mode is the enum `PlaceMode` and a drill the
  enum `Drill`. A candle's `time` is RFC 3339 text with an offset or a day (`YYYY-MM-DD`), where Python takes a
  `datetime` or a `date`. `fill` takes a `Decimal` price.
- **`Retry-After` is in whole seconds, rounded up.** `Drill::RateLimit(Some(d))` sends `Retry-After` as whole
  delta-seconds rounded up (500 ms is `1`); Python writes the number it was given as it is (`0.5`).
- **`orders()` returns snapshots.** Each `OfflineOrder` is a copy: a later change in the broker does not show in it,
  and changing it changes nothing in the broker. Python returns the broker's live order objects.
- **`add_instrument` can return `Error::Configuration`** when the script master file it saved before cannot be
  replaced (Go returns the error too; Python raises). Each `stream()` builds a client of its own, with its own
  connection pool for script-master downloads. A request held by `Drill::TimeoutAfterSend` keeps its server task until
  the broker closes or 120 s pass.
- **Stricter checks on the broker's own settings** (each the contract's `ValueError`, nothing changed):
  `set_default_reject_message` refuses a blank message; `start` refuses an empty client id or one holding white space;
  `fail_next` refuses a blank endpoint, and a `Drill::ServerError` whose status is outside 500 to 599. Python accepts
  all of these.

## Values and validation

- **`round_to_tick` returns `InvalidInput`**, a small error of its own, not `Error::Value`: it predates `Error::Value`
  and keeps its `Result<Decimal, InvalidInput>` signature. Every other helper's `ValueError` is `Error::Value`.
- **A sliced order the planner refuses** (lot size, freeze quantity, `max_slice_quantity`, `max_slices`) is
  `Error::RequestValidation` (kind `value_error`, no wire key), where the contract names `ValueError`; nothing is sent
  either way.
- **A float price** (`Price::from_f64`) is sent as its shortest round-trip text: `100.0` is sent as `100` (Python sends
  `100.0`) and `-0.0` as `0`. The text grammar of `Price::text` is JavaScript's and Java's.
- **`Price::text` beyond `Decimal`'s range is refused** (Go sends it). `Decimal` spans about +/-7.9 x 10^28 with 28
  fractional digits; a wire number outside it is an invalid value for its field and stays in `raw`.
- A number text with an exponent outside `Decimal`'s range (`0e-29` and the like) is refused, and an epoch time
  written so is an error here where Python gives `None`. The shape warning's digit check is ASCII-only text.
- **`TimeInput::text` takes text times** (Python refuses any text): RFC 3339 with an offset
  (`2026-11-30T09:15:00+05:30`, `...Z`) is that instant and `YYYY-MM-DD` is 00:00 IST that day. Epoch digits as text, a
  date-time without an offset and anything else are refused at the call (`Error::RequestValidation` on `time`, nothing
  sent), as Python refuses them. Both forms are unambiguous; check a hand-typed date, since a valid one is sent as given.
- **The local refusals of `instruments`, `download_instruments` and `place_sliced_order` (outside the slice planner)
  are `Error::RequestValidation`**, where Python raises `ValueError`: an unknown exchange for the two script-master
  calls (on `exch`); for `place_sliced_order`, `max_slices` or `max_slice_quantity` below 1, a trading symbol missing
  from the script master or without a usable token or lot size, and a lot size of `security_info()` that differs from
  the script master's (on `""`). No order is sent in any of them. The exchange, `max_slices` and `max_slice_quantity`
  checks come before anything is read or sent; the script-master checks come after the script master is downloaded
  (when stale) and read, and the lot-size check after the `security_info()` request.
- **Only ASCII whitespace** is accepted between an IST date and time (Python's `strptime` also takes a non-breaking space
  and others); real timestamps use ASCII, and an exotic separator reads as an unknown shape (`None` plus a warning).
- A **negative `Retry-After`** is 0 and one with `_` or non-ASCII digits is ignored.
- **Config settings are typed**: an integer setting cannot receive `2.0`. `ClientConfig::from_map` validates untyped
  values as Python does, but reports type failures first (in contract order), then value failures (Go mixes them).
- **Top-level `raw()` and `extra()` are masked**, where contract section 7.2 says "original payload". A failing protected
  key lists only that key (Python lists them all).

## Errors and logging

- **A stored body is cleaned as well as redacted** (`OrderStatusUnknown` and `ResponseParse`): control characters become
  spaces, so an HTML error body shows newlines as spaces. Python, JavaScript and Go only redact. Nothing on the wire
  changes.
- An HTTP error whose body is an array or not JSON keeps `raw = None` (Python keeps the list or text; Go does the same as
  Rust). **A whole-reply error keeps its HTTP status** where Python gives none.
- Script-master file failures are `Error::TradeSmart`; `raw` is kept only for a JSON object.
- **Handler panics** are caught on the dispatcher, logged at ERROR with the handler's name, and passed to `on_error` with
  the panic's text (redacted); a program built with `panic = "abort"` cannot catch them.
- A dropped `place_sliced_order` returns no `sliced_result`: a WARNING and the per-slice log lines say what was sent.
  `close()` does not wait for a sliced order that is running (Go's does).
- **The WebSocket library logs every frame at TRACE through `log`**, the stream's connect frame (with the access token)
  included; the library has no switch to turn it off. Keep the targets `tungstenite` and `tokio_tungstenite` off in a
  program that collects `log` records ([Logging](logging.md)); a stream that starts while they are on at TRACE logs
  one WARNING saying so, once per process. The SDK's own events stay redacted.
- **A plain `http://` or `ws://` URL to a host that is not loopback** is accepted, as in Python, with one WARNING per
  such setting when a client or stream is built ([Configuration](configuration.md)).
- In `Raise` mode orders sent earlier in the same second can stop a sliced order part-way: the up-front check looks at the
  minute window only (an open point of the shared contract for every SDK).

## Transport and stream

- **Proxies:** `HTTPS_PROXY` and `NO_PROXY` are honoured through an HTTP `CONNECT` tunnel; **`http://` proxy addresses
  only**, and `HTTP_PROXY` and `ALL_PROXY` are not read. An unsupported proxy scheme is a `Configuration` error naming
  the setting. There is no injected HTTP client.
- **The blocking client hops to its own runtime thread** for each call; `TradeSmart::close()` is bounded (about 7 s at
  worst). The stream's `close()` takes about 4 s (about 6 s if the server does not answer the closing handshake), and
  at most about 13 s when the stream is the runtime's last owner (2 + 2 + 2 + 2 + 5: handshake, stuck handler,
  dispatcher join, drain of running calls, join of the runtime's threads). A handler that never returns outlives
  `close()` with a WARNING. A blocking call that `TradeSmart::close()` cuts off before its request was handed off
  returns the closed client's `Error::Configuration` and logs `not_sent` (nothing was sent); one cut off after the
  hand-off returns `Error::OrderStatusUnknown`.
- **A failed heartbeat or stream write reconnects** (Go and .NET do too).
- **Async subscribe calls never wait**: they queue the request; the blocking stream waits up to 10 s.
- **`on_state_change` and live-chain `on_update` run on the dispatcher**, in order, after the stream's own handlers; a
  token that is not a key is skipped; `from_client` keeps a clone of the client.
- A handler still awaiting an order more than 2 s after an **outside** `stop()` or `close()` is cut off; if the request
  had reached the connection, the order's outcome is the logged `unknown` line, else nothing was sent.
- **A REST call on a runtime without the time driver is refused** with `Error::Configuration` before anything is sent
  (the SDK probes the driver; tokio's own panic message still reaches your panic hook). Build the runtime with
  `enable_all()`; a stream or a script-master download on such a runtime panics inside tokio. In a program built with
  `panic = "abort"` the probe cannot catch that panic: the process aborts there, before anything is sent.

## Option Greeks

- **The contract's `ValueError` is `Error::Value`**, a variant of the one `Error` enum (`is_value()`,
  `contract_name()` `"ValueError"`), outside the SDK's class tree as in the contract.
- **Error messages never include a price or the refused word.** They name the parameter
  (`strike must be a positive finite number`, `option_type must be 'CE'/'CALL' or 'PE'/'PUT'`,
  `model must be 'black76' or 'bsm'`); Python's add `got <value>`. A time, rate, dividend yield or tick size that is not
  finite, and the overflowing rate or yield, are still shown, in Python's text (`nan`, `inf`, `-1000000.0`, `1e+300`).
- **Contract-selection refusals follow Go's wording.** The `Error::Value` of `option_greeks` for an option not found or
  a future not selectable names only the underlying `Symbol`s that were tried, not the trading symbol; Python names the
  trading symbol in some of these refusals.
- **A ratio of the underlying to the strike that underflows to 0** returns a finite result (or `None` fields) here, as
  Go and Java do, where Python raises "math domain error". No function panics on it, and `option_greeks` is safe on it.
- **The model is a `Model` value**, parsed from text before the call (`"bsm".parse::<Model>()`), so an unknown model is
  refused there, before the option type is checked; Python checks the option type first. The optional parameters are
  `IvOptions` and `FromPriceOptions` built with setters, where Python takes keyword arguments.
- **Numbers are `f64` only**: Python also accepts a `Decimal` or an integer (and refuses a boolean), which Rust's types
  settle at compile time. `greeks_from_price` takes the option price and the underlying as `Option<f64>` for Python's
  `None`.
- **`option_greeks` takes typed inputs.** The prices are `Price` values: decimal text outside the grammar is refused
  naming the parameter (Python takes a float, an integer or a `Decimal` and refuses a boolean), and text beyond `f64`'s
  range (`1e400`) is no price, as Python's infinite float is. `expiry_time` is `HH:MM` or `HH:MM:SS` text in IST, checked
  with the other inputs before anything is read (Python takes a `datetime.time`). Both a spot and an underlying price
  are refused before the script master is read; Python reads it first.

## Option-chain analytics

- **Absent on overflow.** Values are `Decimal`, which holds 96 bits; a sum, product or quotient beyond that (a ratio
  that does not fit a `Decimal` included) makes `pcr` or `max_pain` return `None`, where Python's decimal has a far
  larger exponent range.
- **A ratio below 0.1 keeps at most 28 decimal places.** Python keeps 28 significant digits (`1/12` is
  `0.08333333333333333333333333333`, 29 places); a `Decimal` holds 28 places, so Rust returns the half-even value at
  scale 28 (`0.0833333333333333333333333333`). From 0.1 up the digits equal Python's.
- **Snapshot numbers must fit a `Decimal` exactly.** In `buildup_from_snapshot` a value with more than 28 decimal places,
  above about 7.9e28, with `_` (`1_000`) or non-ASCII digits is missing (the change is `None`, the state `Neutral`);
  Python's `Decimal` reads some of these.
- **`by` is a `PcrBy`**, parsed from text before the call (`"oi".parse::<PcrBy>()`, trimmed, any letter case; Python
  matches exactly `oi` / `volume`), so a wrong `by` is refused there as an `Error::Value`.
- **`option_chain_snapshot` quotes one contract at a time** on both clients; Python's async client keeps up to 10 quotes
  in flight (its blocking client is sequential, as here). Dropping the future stops it after the quote in flight.
  `count` has no default (`25` in Python) and is checked as `option_chain`'s.
- **`buildup` sums open interest in `Decimal`**: a change too large for one is `None` (state `Neutral`), where Python's
  decimal has room.
- **Changes are `Option<Decimal>`.** `classify_buildup` takes `Option<Decimal>`: a non-finite value cannot be built, so
  Python's non-finite input is `None` here; `buildup_from_snapshot` takes the stream's `(key, value)` pairs, the last
  pair of a repeated key wins.
