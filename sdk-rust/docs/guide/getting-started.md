# Your first order in 10 minutes

A step-by-step path with the TradeSmart SDK for Rust: get API access, add the crate, log in, make a first call, find an
instrument, and place, check, modify and cancel one order.

Trading involves real money. Every code block that places, modifies or cancels an order changes your real account: run
those only on the sandbox (or a test account), with prices far from the market as shown here. Blocks that only read are marked
"read-only". A block with a `fn main` is a whole program; a block that defines `async fn something(client: &...)` is a
function you call with a client you already have (see
[About the code on these pages](README.md#about-the-code-on-these-pages)).

> **Try it in the sandbox first?** TradeSmart runs a sandbox, a test environment that is not your live account. Get
> sandbox access (it replaces step 1), log in with `tradesmart login --sandbox` (instead of step 3), and build each
> client from a config with `config.environment = Some(Environment::Sandbox)`; the other steps then work unchanged.
> Check that `client.environment()` prints `sandbox` before step 6. See [The sandbox](sandbox.md).

## 1. Get API access

No TradeSmart account yet? [Open one online](https://signup.tradesmartonline.in/?utm_source=RustSDK&utm_medium=Organic&utm_campaign=SDK_Open_Demat&utm_content=getting_started&channel=Organic&platform=web) first.

You need a TradeSmart trading account and an **API application** that you create yourself on the TradeSmart web
platform. For personal use this is self-service, free and immediate. It is a one-time step in your browser, not in
code.

1. Log in at <https://web.tradesmartonline.in> with your user ID, password and two-factor code, then open the **API
   Dashboard** (profile menu, **Tools**, **API**, or <https://web.tradesmartonline.in/api>).
2. Fill in **Generate New API Key**: a **Name** for your app, the **Primary IP Address** (the public static IP of the
   machine that will run your code), an optional secondary IP, and the **Redirect URL**. For a login on your own
   computer use `http://127.0.0.1:8080/callback`. Tick the API terms and press **Generate API Key**.
3. TradeSmart requires a registered static IP. A server with a fixed IP is best; home connections often change theirs.
   Requests from other IPs may be refused.
4. The dashboard then lists **App ID** and **Secret Key** under **Active Credentials**.

| Credential | What it is | Keep it |
| --- | --- | --- |
| **Client ID** | Your TradeSmart trading account id | Not secret |
| **App Key** | Identifies your app on the login page. The dashboard calls it "App ID"; the API and this SDK call it the App Key | Private: do not publish it |
| **Secret Key** | Proves that the token request comes from you | Secret: never share it, never put it in code |

If a key leaks, remove the app on the API Dashboard and create a new one.

## 2. Add the SDK

You need **Rust 1.85 or newer**, on Linux, macOS or Windows:

```sh
cargo new mytrader && cd mytrader
cargo add tradesmart
cargo add tokio --features macros,rt-multi-thread,signal
```

Check the install (read-only):

```rust
fn main() {
    println!("{}", tradesmart::VERSION); // 2.4.0
}
```

The crate's default feature `blocking` adds the blocking client `TradeSmart`; with `default-features = false` you get
only `AsyncTradeSmart` and the async stream. Everything runs on tokio: a program that already uses another runtime can
use the blocking client, which keeps its own.

## 3. Log in once a day

TradeSmart access tokens are valid until the **next 06:00 IST**, so you log in once per trading day, on the machine that
will trade. There are three ways.

**The login command.** Install it once and log in each day:

```sh
cargo install tradesmart-cli
tradesmart login
```

It asks for your client id, App Key and Secret key (or reads `TRADESMART_CLIENT_ID`, `TRADESMART_APP_KEY` and
`TRADESMART_SECRET_KEY`), opens the login page in your browser, receives the redirect on `http://127.0.0.1:8080/callback`
and saves the token where `from_env` reads it. It saves the keys you typed for the next day's login (`--no-save-keys`
does not). Every option, the files and the exit codes are on the [Login command](login.md) page. Every TradeSmart SDK's
login command saves the login in the same place, so `python -m tradesmart login` or `npx tradesmart login` serve this
SDK as well.

**Environment variables.** Set `TRADESMART_CLIENT_ID` and `TRADESMART_ACCESS_TOKEN` (and, to let the SDK build the
login page address, `TRADESMART_APP_KEY` and `TRADESMART_SECRET_KEY`). `from_env` uses the token only together with the
client id.

**From your own program.** The browser flow in code: build the client with your keys, print `login_url()`, and trade the
`code` that the redirect address carries for a token with `generate_session`. This is also the `login` example
(`cargo run -p examples --bin login`):

```rust,no_run
use tradesmart::{AsyncTradeSmart, ClientOptions, Secret};

#[tokio::main]
async fn main() -> Result<(), tradesmart::Error> {
    let options = ClientOptions::default()
        .app_key("your-app-key") // read these from your environment, never from source code
        .secret_key(Secret::new("your-secret-key"));
    let client = AsyncTradeSmart::new("YOUR-CLIENT-ID", options)?;

    println!("open {} and log in", client.login_url()?);
    // The redirect goes to http://127.0.0.1:8080/callback?code=...; copy the code from the address bar.
    let code = "the-code-from-the-redirect";
    let token = client.generate_session(code).await?; // sent once, never retried
    println!("the token expires at {}", token.expires_at());
    client.close().await;
    Ok(())
}
```

The `code` works once. `generate_session` stores the token on the client; this version does not write it to disk, so a
program that must survive a restart takes its login from the saved login or the environment.

## 4. Your first call (read-only)

`from_env` reads the saved login or the variables, so no key appears in your code:

```rust,no_run
use tradesmart::{AsyncTradeSmart, ClientConfig};

#[tokio::main]
async fn main() -> Result<(), tradesmart::Error> {
    let client = AsyncTradeSmart::from_env(ClientConfig::default())?;
    let profile = client.profile().await?;
    let limits = client.margins().await?;
    println!("user {:?}, cash {:?}", profile.user_id, limits.cash);
    client.close().await;
    Ok(())
}
```

Every number comes back as a `rust_decimal::Decimal` and every value TradeSmart left out as `None`: `limits.cash` is an
`Option<Decimal>`, and you can add or compare it without a float rounding error.

## 5. Find an instrument (read-only)

```rust
use tradesmart::{AsyncTradeSmart, Error, Exchange};

async fn find(client: &AsyncTradeSmart) -> Result<(), Error> {
    for scrip in client.search_instruments("SBIN").await? {
        println!("{:?} {:?} {:?}", scrip.exchange, scrip.tradingsymbol, scrip.token);
    }
    let quote = client.quote(Exchange::Nse, "3045").await?; // exchange and instrument token
    println!("last price {:?}", quote.last_price);
    Ok(())
}
```

## 6. Place, check, modify and cancel one order

On the **sandbox** (or a **test account**): one share at a limit price far below the market. TradeSmart refuses a limit price outside the
day's price band, so with this price expect `Error::PriceBand` (a rejection: nothing rests). With a price inside the
band but below the market, the order rests without filling, and the rest of the program checks, modifies and cancels
it.

```rust
use tradesmart::{
    AsyncTradeSmart, Error, Exchange, ModifyOrderParams, OrderType, PlaceOrderParams, Price, Product,
    TransactionType,
};

async fn first_order(client: &AsyncTradeSmart) -> Result<(), Error> {
    let params = PlaceOrderParams::new(
        Exchange::Nse,
        "SBIN-EQ",
        1,
        TransactionType::Buy,
        Product::Cnc,
        OrderType::Limit,
    )
    .price(Price::text("250.05")) // far below the market: expect the price-band refusal
    .tag("first-0001"); // your own mark; it is how you find the order again after an unclear outcome

    let order_id = match client.place_order(params).await {
        Ok(id) => id,
        Err(e @ Error::PriceBand(_)) => {
            // Outside the day's price band: refused, nothing rests. Pick a price inside the band to go on.
            println!("refused by the price band: {e}");
            return Ok(());
        }
        Err(e) if e.is_order_status_unknown() => {
            // It may exist. Look for the tag in client.orders() before doing anything else.
            return Err(e);
        }
        Err(e) => return Err(e), // rejected, or refused before anything was sent
    };
    println!("accepted: {order_id}"); // accepted is not filled

    for entry in client.order_history(&order_id).await? {
        println!("{:?}", entry.status);
    }

    let modify = ModifyOrderParams::new(Exchange::Nse, "SBIN-EQ", 1, OrderType::Limit, Product::Cnc)
        .price(Price::text("250.10"));
    client.modify_order(&order_id, modify).await?;

    client.cancel_order(&order_id).await?;
    Ok(())
}
```

Three things to know before you send a real one: an order that the exchange has accepted is not a filled order; the SDK
never sends an order twice, so an unclear outcome (`is_order_status_unknown()`) is yours to resolve by looking at
`orders()`; and a price goes on the wire with exactly the digits you gave it (`Price::text("250.05")` sends `250.05`).
The [Orders](orders.md) page has the rest.

## 7. Live updates

```rust,no_run
use tradesmart::{AsyncTradeSmartStream, Exchange, ScripKey, StreamMessage, StreamOptions};

#[tokio::main]
async fn main() -> Result<(), tradesmart::Error> {
    let options = StreamOptions::default()
        .on_order_update(|msg: StreamMessage| async move {
            if let StreamMessage::OrderUpdate(update) = msg {
                println!("order update: {:?}", update.status);
            }
        })
        .on_touchline(|msg: StreamMessage| async move {
            if let StreamMessage::TouchlineFeed(tick) = msg {
                println!("{:?} {:?}", tick.tradingsymbol, tick.last_price);
            }
        });
    let stream = AsyncTradeSmartStream::from_env(options)?;
    stream.start().await?;
    stream.subscribe_orders().await?;
    stream.subscribe_touchline(&[ScripKey::new(Exchange::Nse, "3045")]).await?;
    tokio::signal::ctrl_c().await.ok();
    stream.close().await;
    Ok(())
}
```

If your program logs (`tracing-subscriber`, or `env_logger` through the `log` crate), know that the WebSocket library
under the stream (`tungstenite`) logs every frame at TRACE, the connect frame with your access token included: keep its
targets off (`RUST_LOG=info,tungstenite=off,tokio_tungstenite=off`, or a filter that lists only the `tradesmart*`
targets). The stream warns once when they are on; see [Logging](logging.md).

In the sandbox, build the stream with `AsyncTradeSmartStream::from_client(&client, options)` from your sandbox client,
or give `options` the same config: a stream from `from_env` with no config is a production stream unless
`TRADESMART_ENVIRONMENT=sandbox` is set where it runs. `stream.environment()` tells you which.

## 8. Common first errors

| You see | Usually | Fix |
| --- | --- | --- |
| `Error::Configuration` naming the login | No saved login, or it has expired | Log in again (step 3) |
| `Error::Authentication` | A token TradeSmart rejects, or a wrong App Key or Secret Key | Log in again; check the keys |
| Calls refused from your machine | Its IP is not the registered static IP | Register the machine's IP on the API Dashboard |
| `Error::RequestValidation` | A parameter failed the SDK's own check; nothing was sent | Read `errors` on the error: each names the wire key |
| `Error::OrderRejected` | TradeSmart did not accept the order (`emsg` says why) | Fix the order; it was not placed |
| `Error::PriceBand` | The price is outside the exchange's band | Re-price the order |
| `Error::OrderStatusUnknown` | The order may or may not exist | Check `orders()`; never resend blindly |

[Errors](errors.md) explains each one.
