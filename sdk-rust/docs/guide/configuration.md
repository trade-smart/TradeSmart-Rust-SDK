# Configuration

## Creating a client

Three constructors, on both `AsyncTradeSmart` and the blocking `TradeSmart`:

- `from_env(config)`: the client the environment and the saved login describe (the usual way);
- `from_env_with(FromEnvOptions)`: the same with an options value (today it carries the configuration);
- `new(client_id, ClientOptions)`: everything from your code, for several accounts or tests.

```rust
use tradesmart::{AsyncTradeSmart, ClientConfig, ClientOptions, Error, RateLimitMode};

fn clients() -> Result<(), Error> {
    // The saved login or the TRADESMART_* variables, with the default settings.
    let usual = AsyncTradeSmart::from_env(ClientConfig::default())?;

    // From your code: one account, its token, and a changed setting.
    let mut config = ClientConfig::default();
    config.rate_limit_mode = RateLimitMode::Raise;
    let explicit = AsyncTradeSmart::new(
        "YOUR-CLIENT-ID",
        ClientOptions::default().access_token("the-day's-token").config(config),
    )?;
    let _ = (usual, explicit);
    Ok(())
}
```

`ClientConfig` is `#[non_exhaustive]` with public fields: start from `ClientConfig::default()` and assign what you want
to change; a new setting in a later version cannot break your code. A client validates its configuration when it is
built and refuses a bad value with `Error::Configuration`, whose message names the setting and never repeats the value.
`ClientConfig::from_map` builds one from untyped values (a JSON or settings file you parse yourself) and validates them
as the Python SDK does.

**`from_env` reads a file.** It is not `async` and it blocks the calling thread for a short read of the saved login.
Call it before your async code starts, or inside `tokio::task::spawn_blocking` from a task; calling it directly inside
an async task works but holds that task's worker for the length of the read.

## Environment variables

| Variable | Meaning |
| --- | --- |
| `TRADESMART_CLIENT_ID` | Your client id. Without it, the saved login's client id is used. |
| `TRADESMART_ACCESS_TOKEN` | The day's token; used only together with a client id. |
| `TRADESMART_APP_KEY`, `TRADESMART_SECRET_KEY` | The keys, for `login_url()` and `generate_session`. |
| `TRADESMART_TOKEN_FILE` | The saved login's path, when it is not in the default place. |
| `TRADESMART_ENVIRONMENT` | `production` or `sandbox` (spaces and ASCII letter case ignored); chooses the environment when the config does not set one. Read by `from_env`, `from_env_with`, the stream's `from_env` and the login command only. |
| `TRADESMART_SANDBOX_CLIENT_ID`, `_ACCESS_TOKEN`, `_APP_KEY`, `_SECRET_KEY`, `_TOKEN_FILE` | The same five as above, read instead in the sandbox. |

In the sandbox (`ClientConfig::environment` set to `Some(Environment::Sandbox)`, or `TRADESMART_ENVIRONMENT=sandbox`) `from_env` reads the `TRADESMART_SANDBOX_` variants instead (`TRADESMART_SANDBOX_CLIENT_ID`, `TRADESMART_SANDBOX_ACCESS_TOKEN`, `TRADESMART_SANDBOX_APP_KEY`, `TRADESMART_SANDBOX_SECRET_KEY`, `TRADESMART_SANDBOX_TOKEN_FILE`) and the saved sandbox login `sandbox-token.json`; neither environment reads the other's. A value other than `production` or `sandbox` in `TRADESMART_ENVIRONMENT`, or one that contradicts the config, is an `Error::Configuration`. See [The sandbox](sandbox.md).

To take the environment from a text of your own (a setting of your program), parse it:
`let environment: Environment = text.parse()?;` accepts exactly `production` or `sandbox`, the rule of
`ClientConfig::from_map`, and anything else is `Error::Configuration` (`environment must be 'production' or 'sandbox'`).

A sandbox client's `config()` holds the sandbox addresses, and reusing it keeps them even if you change its
`environment` to production (or clear it), so build a production client from `ClientConfig::default()`, never from a
sandbox client's `config()`. A production client or stream with an address on the sandbox host logs one WARNING per
address with the target `tradesmart`: `environment 'production' uses the sandbox host in base_url; for the sandbox set
environment sandbox; for production build the client from a default config, not from a sandbox client's config` (or
`ws_url`, `authorize_url`).

The order of preference is: the variables, then the saved login of that client id while it has not expired. Without a
usable token and without an app key, `from_env` fails with `Error::Authentication` (the saved login has expired) or
`Error::Configuration`, both naming the login commands. With an app key the client is built, and its first call says why
there is no token. A `TRADESMART_*` variable set to text that is not valid Unicode is never taken as unset: `from_env`
fails with `Error::Configuration` naming it. `HTTPS_PROXY` and `NO_PROXY` are honoured for REST and the stream (an `http://` proxy through a
`CONNECT` tunnel); see [Deviations](deviations.md).

`Secret`, `AccessToken`, the options values and the clients never show a token or key in `Debug` or `Display`.

## Every setting

| Setting | Default | Meaning |
| --- | --- | --- |
| `base_url` | TradeSmart's production REST address | REST base (`http://` or `https://`; a trailing `/` is stripped); in the sandbox `SANDBOX_BASE_URL` (use `environment`, never hand-set the sandbox addresses: [The sandbox](sandbox.md)) |
| `ws_url` | TradeSmart's production WebSocket address | Stream address (`ws://` or `wss://`); in the sandbox `SANDBOX_WS_URL` (use `environment`, never hand-set the sandbox addresses) |
| `authorize_url` | production | Login page address; in the sandbox `SANDBOX_AUTHORIZE_URL` (use `environment`, never hand-set the sandbox addresses) |
| `script_master_base_url` | production | Script-master address; the sandbox keeps this one (use `environment`, never hand-set the sandbox addresses) |
| `environment` | not set (production) | `Some(Environment::Production)` or `Some(Environment::Sandbox)`; not set means `TRADESMART_ENVIRONMENT` in `from_env`, else production ([The sandbox](sandbox.md)) |
| `connect_timeout` | 5 s | TCP and TLS connect |
| `read_timeout` | 10 s | Headers and body of one attempt |
| `max_retries` | 2 | Retries of a **read** after a transient failure; orders are never retried |
| `backoff_base`, `backoff_cap` | 0.5 s, 8 s | Read-retry back-off |
| `rate_limit_mode` | `Wait` | `Wait` sleeps until the window allows the call; `Raise` returns `Error::RateLimit` at once |
| `order_rate_limit_max_wait` | 1 s | The longest an order call waits for the client-side limit in `Wait` mode |
| `order_rate_limit_per_second` | 10 | 1 to 30; above 10 needs `algo_id` |
| `order_rate_limit_per_minute` | 600 | 1 to 600 |
| `algo_id` | none | The exchange-approved algo id sent with orders |
| `user_agent` | `tradesmart-rust/2.4.0` | Printable ASCII; the SDK token is always sent as well |
| `log_payloads` | false | Whether payloads are logged (redacted) |
| `check_token_expiry` | true | Refuse a token known to be expired before sending |
| `heartbeat_interval`, `ws_auth_timeout` | 30 s, 10 s | Stream heartbeat and authentication time-out |
| `reconnect_max_attempts` | 20 | Stream reconnects before it gives up; `None` is unlimited |
| `reconnect_backoff_base`, `reconnect_backoff_cap` | 1 s, 60 s | Stream reconnect back-off |
| `keepalive_expiry` | 50 s | How long an idle pooled connection is kept (a pooled connection is also replaced once it is 10 minutes old) |
| `max_connections`, `max_keepalive_connections` | 10, 5 | Pool size |
| `stream_backlog_limit` | 1000 | Messages a slow `messages()` consumer may leave waiting |
| `script_master_refresh_time` | `07:00` | Daily refresh time of the script master, IST |
| `script_master_recheck_minutes` | 15 | Minutes between conditional re-checks of a cached script master |
| `instruments_dir` | the user cache folder | Where the script master is cached |

## Rate limits, retries and connections

The SDK enforces these limits for you, per client: orders 10 a second and 600 a minute (counting
`place_order`, `modify_order`, `cancel_order`, `exit_order`, and each slice of a sliced order; GTT, OCO and iceberg
calls are not counted), the option chain 5 a second and 60 a minute, quotes 100 a second
and 1000 a minute, and intraday candles 100 a second and 500 a minute (TradeSmart documents 1000). With
`RateLimitMode::Wait` a call that would exceed a window sleeps (an order call at most `order_rate_limit_max_wait`, then
`Error::RateLimit`); with `Raise` it fails at once and sends nothing, which a strategy that would rather skip than queue
prefers (see [Latency](latency.md)). Two clients (two accounts) have separate windows.

In `Wait` mode the calls waiting for a window are **not served in arrival order**: each sleeps its own computed wait,
and when a window opens the waiting calls race for the freed slot. Thirty orders fired at once can therefore see one
refused at
`order_rate_limit_max_wait` while one fired after it passes; that is not a bug. A strategy that needs a strict order
sends its orders one after another, or uses `Raise` and decides itself what to skip.

Reads retry on a transient failure up to `max_retries` times with back-off and the server's `Retry-After`; an order,
GTT, OCO or login call is sent **at most once**, whatever the setting, and an ambiguous outcome is reported as
`Error::OrderStatusUnknown` ([Orders](orders.md)). Connections are pooled per client and reused until idle for
`keepalive_expiry`, and for at most 10 minutes from when they were opened even in steady use, so a change of
TradeSmart's address (DNS) is followed; the check runs only when a connection is taken from the pool or returned to it,
so a request in flight is never cut. Orders and reads share the `max_connections` slots: a state-changing call waits
for a free slot at most `connect_timeout` and then fails with nothing sent (see [Latency](latency.md), "Head-of-line").
When the host has several addresses (IPv6 and IPv4), a new connection tries them in turn, alternating the families, and
starts the next one 250 ms after the previous one if that has not answered yet, the first to connect winning; the whole
connect stays bounded by `connect_timeout`.

### Plain `http://` and `ws://`

The URL settings accept `http://` and `ws://` for a local test server or mock. Over them the access token, every
request (orders included) and, at login, the checksum and authorisation code travel unencrypted, and `HTTPS_PROXY` is
not used. So when a client is built with a plain `http://` URL, or a stream with a plain `ws://` URL, to a host that is
not loopback (`localhost`, `127.0.0.0/8`, `::1`, read from the URL alone, without DNS), the SDK logs one WARNING per such
setting, naming the setting and never the URL: on `tradesmart.transport` for `base_url`, `authorize_url` and
`script_master_base_url`, on `tradesmart.stream` for `ws_url`. The offline broker and other loopback servers stay
silent.

## The token's expiry

Tokens last until 06:00 IST the next morning. With `check_token_expiry` on (the default), a call made with a token the
SDK knows has expired fails at once with `Error::Authentication` and sends nothing, instead of sending a request that
will be refused. `AsyncTradeSmart::access_token()` returns the current `AccessToken` (its `expires_at()` and
`is_expired(now)`), and `set_access_token` or `set_token` replaces it on a running client, for example after a fresh
login.
