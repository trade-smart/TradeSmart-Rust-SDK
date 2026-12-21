# Errors

Every fallible call returns `Result<T, tradesmart::Error>`. `Error` is one `#[non_exhaustive]` enum with a variant for each
class of the shared behaviour contract, so one `match` handles every case and a variant added later cannot break your
build (keep a `_` arm). It implements `std::error::Error` and `Display`; the text is redacted (never a token, key,
checksum, auth code or payload) and cleaned of control characters. `Error` is 16 bytes, a `Result<_, Error>` stays small,
and the variant payloads are boxed: read a field through the box (`e.endpoint`).

## The variants

| Variant | When | Nothing sent? |
| --- | --- | --- |
| `Configuration` | A bad setting, missing keys or token, a closed client, an unknown `request()` name | yes |
| `RequestValidation` | A parameter failed the SDK's check; `errors` lists each failure by wire key | yes |
| `SubscriptionLimit` | More than 1000 stream subscriptions | yes |
| `Network`, `RequestTimeout` | The connection failed or timed out. For an order, only when the connection never opened or the pool wait timed out | for an order, yes |
| **`OrderStatusUnknown`** | A state-changing request was handed to the connection and its outcome is not known | **maybe sent** |
| `Api` | TradeSmart answered with an error (`emsg`, `http_status`) | read |
| `Authentication` | Missing, invalid or expired credentials | read |
| `RateLimit` | The client's limiter (`rate_limit_mode = Raise`, or the wait ran out) or a server 429; `retry_after` | client limiter: yes |
| `NotFound`, `Server` | HTTP 404, and HTTP 5xx on a read | read |
| `OrderRejected` | `Not_Ok` on a state-changing call: it was not accepted | not executed |
| `PriceBand` | An order refused for its price (the exchange's band or circuit limit); also `is_order_rejected()` | not executed |
| `ResponseParse` | A read's body is not the expected JSON | read |
| `TradeSmart` | Anything of no more specific class (a stream used after it was closed, a handler panic) | n/a |
| `Value` | An invalid argument to a helper that calls no server, such as an [option Greeks](greeks.md) input or a value an [offline broker](testing.md) setter refuses; the contract's `ValueError`, outside the SDK's class tree | n/a |

The contract's class tree is available as predicates, true for the variant and every class below it: `is_api()`,
`is_transport()`, `is_authentication()`, `is_rate_limit()`, `is_not_found()`, `is_server()`, `is_order_rejected()` (true
for `PriceBand` too), `is_price_band()`, `is_order_status_unknown()`, `is_request_validation()`, `is_configuration()`,
`is_network()`, `is_request_timeout()`, `is_response_parse()`, `is_subscription_limit()`, and `is_value()` for `Value`
alone. `contract_name()` returns the
contract's class name (`"PriceBandError"`), which is what the logs use. `as_api()` gives the `ApiError` fields
(`endpoint`, `http_status`, `emsg`, `request_time`, `raw`) of any API error.

```rust
use tradesmart::{AsyncTradeSmart, Error};

async fn account_value(client: &AsyncTradeSmart) {
    match client.margins().await {
        Ok(limits) => println!("cash {:?}", limits.cash),
        Err(e) if e.is_authentication() => println!("log in again: {e}"),
        Err(Error::RateLimit(limited)) => println!("slow down; retry after {:?}", limited.retry_after),
        Err(e) if e.is_transport() => println!("the network failed: {e}"),
        Err(e) if e.is_api() => {
            if let Some(api) = e.as_api() {
                println!("{} answered {:?}: {:?}", api.endpoint, api.http_status, api.emsg);
            }
        }
        Err(e) => println!("{} : {e}", e.contract_name()),
    }
}
```

## Order calls: what each error promises

For `place_order` and every other state-changing call (`modify`, `cancel`, `exit`, the sliced, GTT and OCO writes;
`generate_session` too, except that its unclear outcome is `Error::Authentication`: restart the login):

- `RequestValidation`, `Configuration`, `RateLimit` from the client, `Network` and `RequestTimeout` (connect or pool wait):
  the request **was not sent**. Fixing and retrying is safe.
- `OrderRejected` and `PriceBand`: it was sent and **not accepted**.
- **`OrderStatusUnknown`**: it was handed to the connection, and the SDK cannot tell whether it executed (the answer was
  lost, cut off, unreadable, or not the success word of that call). It is **never retried by the SDK**. Look at
  `orders()` (or `pending_gtts()` for GTT and OCO) before you do anything. The error carries `endpoint`, `message`,
  `http_status`, the cleaned `body` (cut to 2000 characters) and, for a sliced order, `sliced_result`. Its `source()` is
  the SDK's own timeout when the cause was one (the only error with a source; it holds no secret).
- A call dropped after the hand-off gives you no error at all, because the future is gone: the SDK logs one `unknown`
  outcome line and a WARNING, and you check `orders()` ([Async, blocking and cancellation](async-blocking-and-cancellation.md)).

The success word of each call is fixed by TradeSmart's API (case ignored), and an answer without it, without an id, or
with error text is not a success, even when its HTTP status is 200.

## Validation errors

`Error::RequestValidation` carries the failures as a list. Each `FieldError` has the wire `loc` path (for example
`["prc"]`), a short `kind` and a `msg` that never repeats the value:

```rust
use tradesmart::Error;

fn explain(e: &Error) {
    if let Error::RequestValidation(v) = e {
        for field in &v.errors {
            println!("{}: {}", field.loc.join("."), field.msg);
        }
    }
}
```

## Troubleshooting

| Symptom | Cause | What to do |
| --- | --- | --- |
| `Configuration`, "log in with..." | No saved login or token | Log in; set `TRADESMART_ACCESS_TOKEN` with `TRADESMART_CLIENT_ID` (a sandbox client: `tradesmart login --sandbox`; see [Sandbox](#sandbox) below) |
| `Authentication` right after `from_env` | The saved login expired (06:00 IST) | Log in again |
| `Authentication` from `generate_session` | The code was used, wrong keys, or an unclear outcome | Start the login again: the code works once |
| Every call refused, the `emsg` mentioning access or the IP | The machine's IP may not be the registered static IP | Register it on the API Dashboard (in the sandbox: on the sandbox App Key, created in the sandbox web terminal) |
| `RateLimit` | More than 10 orders a second (or 600 a minute) | Slow down, set an `algo_id` above 10 a second, or use `Wait` |
| `RequestValidation` on `exch` | An `Exchange::Unknown(..)` | Use a known exchange |
| Calls hang then `RequestTimeout` | A proxy or firewall blocks the connection | Check `HTTPS_PROXY` and `NO_PROXY` |
| `ResponseParse` | A read's reply was not the documented shape | Report it with the endpoint; `raw` bodies are redacted |
| A stream ends with `reconnect attempts exhausted` | The connection kept failing | Check the network and the static IP; raise `reconnect_max_attempts`. Also check that no other stream uses the same login |
| WARN `WebSocket connection closed by the server (code 1000) ...`, again and again | Another stream is probably using the same login, in this program or another one: TradeSmart keeps only the newest, so the two close each other | Keep one stream per login and share its data |

### Sandbox

See [The sandbox](sandbox.md) for the switch, the login and the files.

| Symptom | Cause and fix |
| --- | --- |
| `Configuration: TRADESMART_ENVIRONMENT must be 'production' or 'sandbox'` | The variable holds another value (`uat`, `prod`, a typo). Set it to `sandbox` or `production`, or unset it (unset means production) |
| `Configuration: TRADESMART_ENVIRONMENT=... conflicts with the config's environment '...'; remove one` | The config names one environment and the variable the other; nothing was sent. Usually a leftover `TRADESMART_ENVIRONMENT` in a profile, `.env` file or job: unset it, or remove the environment from the config |
| `Configuration: environment must be 'production' or 'sandbox'` | `ClientConfig::from_map` takes the key `environment` as exactly `production` or `sandbox` (lower case, no spaces). In code use `config.environment = Some(Environment::Sandbox)` |
| `Configuration: environment 'sandbox' cannot use the production host in base_url` (or `ws_url`, `authorize_url`; also "a non-ASCII host" or "an encoded host") | A sandbox config holds an address set by hand. Remove `base_url`, `ws_url` and `authorize_url` from the config: the switch fills in the sandbox addresses |
| `... the saved login at PATH is for production; log in with: tradesmart login --sandbox` (or `is for the sandbox`) | The token file holds the other environment's login, for example `token.json` copied to `sandbox-token.json`, or a token-file variable pointing at the other file. Remove it with the logout of its own environment (`tradesmart logout --token-file PATH` for a production login, add `--sandbox` for a sandbox one, with `TRADESMART_ENVIRONMENT` unset), or point the variable at the right file, then log in again |
| `PATH holds a production login; use another --token-file, or remove it with: tradesmart logout --token-file PATH` (exit 2) or `PATH holds a sandbox login; not removed; remove it with: tradesmart logout --sandbox --token-file PATH` (exit 1) | The login or logout command refused to overwrite or remove the other environment's login. Run the command it names (that environment's own logout removes the file), or use another `--token-file`. A command marked `(PowerShell)` works only in PowerShell (its path is quoted for PowerShell). When the message ends with `(unset TRADESMART_ENVIRONMENT first)`, the variable is set in this shell and keeps the named command from running: unset it first |
| A line `(selected by TRADESMART_ENVIRONMENT=sandbox; unset it, or set it to production, for your live account)` from the login, logout or token-path command, or at the end of a `from_env` error | `TRADESMART_ENVIRONMENT=sandbox` is set where the command or program runs, so it uses the sandbox. Unset it (or set it to `production`) for your live account |
| `TRADESMART_CLIENT_ID is ignored in the sandbox; set TRADESMART_SANDBOX_CLIENT_ID` (also the App Key and Secret Key, each right before it is asked for) | A sandbox login reads only the `TRADESMART_SANDBOX_*` variables (and the saved sandbox keys), so it asks for the value. Set the sandbox variable, or pass `--client-id` / `--app-key`; after a login that saves the sandbox keys, the key lines do not come back |
| `... (a sandbox login exists at PATH; for the sandbox set environment sandbox or TRADESMART_ENVIRONMENT=sandbox)` (or `... set environment sandbox in the config)` when the config says production) | The program built a production client and the only saved login is the sandbox one. Build it with `config.environment = Some(Environment::Sandbox)`, or (when the config does not name the environment) set `TRADESMART_ENVIRONMENT=sandbox` where it runs; for production, run `tradesmart login` |
| `Authentication: ... (this client: sandbox, HOST)` or `... (this stream: production, HOST)` | The server refused the login; the note names the environment and host the client or stream used. If they are not the ones you meant, check `environment` and `TRADESMART_ENVIRONMENT`; otherwise log in again for that environment |
| WARNING `environment 'production' uses the sandbox host in base_url; for the sandbox set environment sandbox; for production build the client from a default config, not from a sandbox client's config` (or `ws_url`, `authorize_url`) | A production client has a sandbox address: built from a sandbox client's `config()`, or with sandbox addresses typed by hand. It sends your production login to the sandbox. For the sandbox, remove the addresses and set `config.environment = Some(Environment::Sandbox)`; for production, build it from `ClientConfig::default()` |
| `Configuration: the stream's config environment 'X' differs from the client's 'Y'; leave environment unset in the stream's config (or pass no config) and the stream takes the client's` | `from_client` was given a `StreamOptions::config` that names the other environment than the client's. Leave `environment` unset in the stream's config, or pass no config |
| `--sandbox conflicts with TRADESMART_ENVIRONMENT=production; remove one` (exit 2) | Drop `--sandbox` or unset the variable |
| The login prints `SANDBOX: logging in to the TradeSmart sandbox (UAT)...` without `--sandbox` | `TRADESMART_ENVIRONMENT=sandbox` is set in this shell; the login, logout and token-path commands follow it. Unset it (or set it to `production`) for your live account |
| `Configuration` naming `TRADESMART_SANDBOX_CLIENT_ID` although `TRADESMART_CLIENT_ID` is set | The client is a sandbox client, which reads only the `TRADESMART_SANDBOX_*` variables and `sandbox-token.json`. Run `tradesmart login --sandbox`, or, if you meant production, unset `TRADESMART_ENVIRONMENT` |
| `Configuration` naming `TRADESMART_CLIENT_ID` and `token.json` right after `tradesmart login --sandbox` | The program built a production client (the message then ends with `(a sandbox login exists at ...)`). Build it with `config.environment = Some(Environment::Sandbox)`, or set `TRADESMART_ENVIRONMENT=sandbox` where it runs |
| A program reports production although you set `TRADESMART_ENVIRONMENT=sandbox` | The variable is not set where the program runs (another terminal, an IDE, a scheduled job), its name is misspelled, or the crate is older than 2.4.0. Name the environment in the config instead |
| `Api` on quotes in the sandbox saying a limit of 120 is exceeded | The sandbox allows fewer quote calls a minute than the SDK's own limiter. Slow down; see [How the sandbox differs](sandbox.md#how-the-sandbox-differs) |
