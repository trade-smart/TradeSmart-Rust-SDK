# Instruments and market data

Everything on this page only reads. The calls exist on `AsyncTradeSmart` (`async fn`) and on the blocking `TradeSmart`
(the same without `async`).

## Account reads

`profile()`, `margins()`, `positions()`, `holdings(HoldingsOptions)`, `orders()`, `order_history(order_id)` and
`trades()` return models whose fields are `Option`s: a value TradeSmart left out is `None`, never a made-up zero.
Prices and money are `rust_decimal::Decimal` with the scale TradeSmart sent (`"101.10"` is `101.10`); quantities are
`i64`; ids are text (`Text`, a string type that shares the received frame's memory and behaves as `&str`). Each model
also has `raw()` (the response object, secrets masked) and `extra()` (the wire keys the model does not name), so a field
TradeSmart adds later is still reachable.

```rust
use tradesmart::{AsyncTradeSmart, Error, HoldingsOptions, Product};

async fn account(client: &AsyncTradeSmart) -> Result<(), Error> {
    let limits = client.margins().await?;
    println!("cash {:?}", limits.cash);
    for position in client.positions().await? {
        println!("{:?} {:?}", position.tradingsymbol, position.net_quantity);
    }
    let holdings = client.holdings(HoldingsOptions::default().product(Product::Cnc)).await?;
    println!("{} holdings", holdings.len());
    Ok(())
}
```

A model you need in a test can be built from wire JSON with `Model::from_wire(text)` (for example
`TouchlineFeed::from_wire`), with the same parser the client uses.

## Search, quotes and security information

```rust
use tradesmart::{AsyncTradeSmart, Error, Exchange};

async fn lookup(client: &AsyncTradeSmart) -> Result<(), Error> {
    let found = client.search_instruments("SBIN").await?; // empty when nothing matches
    if let Some(first) = found.first() {
        println!("{:?} {:?} lot {:?}", first.tradingsymbol, first.token, first.lot_size);
    }
    let quote = client.quote(Exchange::Nse, "3045").await?; // a snapshot with depth
    println!("{:?} volume {:?}", quote.last_price, quote.volume);
    let info = client.security_info(Exchange::Nse, "3045").await?;
    println!("{:?}", info.tradingsymbol);
    Ok(())
}
```

The exchange is an `Exchange` (`Nse`, `Bse`, `Nfo`, `Bfo`, `Cds`, `Bcd`, `Mcx`, or `Unknown(text)`, which the call refuses
before sending). Quote calls count against TradeSmart's quote limit (100 a second, 1000 a minute per client).

## Candles

Intraday candles come newest first, daily ones between two days:

```rust
use chrono::NaiveDate;
use tradesmart::{AsyncTradeSmart, Error, Exchange, HistoricalDataOptions};

async fn candles(client: &AsyncTradeSmart) -> Result<(), Error> {
    let day = NaiveDate::from_ymd_opt(2026, 12, 7).unwrap_or_default();
    let intraday = client
        .historical_data(
            Exchange::Nse,
            "3045",
            HistoricalDataOptions::default().from(day).interval(5), // five-minute candles
        )
        .await?;
    println!("{} intraday candles", intraday.len());
    let daily = client
        .daily_history(Exchange::Nse, "SBIN-EQ", day, NaiveDate::from_ymd_opt(2026, 12, 8).unwrap_or_default())
        .await?;
    println!("{} daily candles", daily.len());
    Ok(())
}
```

A time input is a `TimeInput`: `From<DateTime<Tz>>` (an instant), `TimeInput::epoch(seconds)`, `From<NaiveDate>` (00:00 IST
that day) or `TimeInput::text("2026-12-07")` (RFC 3339 with an offset is an instant, `YYYY-MM-DD` a date; Python takes
no text, see [Deviations](deviations.md)). A naive date-time, and text in any other form (epoch digits included), is
refused at the call with `Error::RequestValidation` on `time`, because it names no zone or no time. The interval is one
of 1, 3, 5, 10, 15, 30, 60, 120 or 240 minutes. Results carry times in IST (`tradesmart::IST`).

## Option chains

`option_chain(exchange, symbol, strike, count)` (`GetOptionChain`) returns `count` (1 to 50) strikes on each side of
`strike`, calls and puts. The `option_chain` rate group allows 5 calls a second and 60 a minute per client. For a chain
that stays current without REST requests, use the stream's live chain ([Streaming](streaming.md)).

```rust
use tradesmart::{AsyncTradeSmart, Error, Exchange};

async fn chain(client: &AsyncTradeSmart) -> Result<(), Error> {
    // The trading symbol of any current option or future of the underlying; the middle strike; strikes on each side.
    let contracts = client.option_chain(Exchange::Nfo, "NIFTY29DEC26C24000", 24000, 5).await?;
    println!("{} contracts", contracts.len());
    Ok(())
}
```

## The script master

TradeSmart publishes each exchange's instrument list as a daily file. `instruments(exchange, InstrumentsOptions)` returns
its rows: each `InstrumentRow` maps the file's header cells to trimmed text, in file order. `download_instruments`
returns the path of the saved file. The SDK downloads at most once per daily refresh (`script_master_refresh_time`,
07:00 IST), re-checks a cached file every `script_master_recheck_minutes`, shares one download between tasks that find
the file stale together, never follows a redirect and never retries a download. The file is saved in
`instruments_dir`, else the user cache folder (`%LOCALAPPDATA%\tradesmart\Cache` on Windows, `$XDG_CACHE_HOME/tradesmart`
or `~/.cache/tradesmart` elsewhere). Parsing runs off the async workers, once per file version: the client keeps the
parsed rows of each exchange it read (the sliced orders and the live option chain use them too) until the file changes
or the client saves a new one, and each `instruments` call returns a copy of its own, so calling it often or from many
tasks at once costs a copy, not a parse. Drop the client to free them.

```rust
use tradesmart::{AsyncTradeSmart, DownloadInstrumentsOptions, Error, Exchange, InstrumentsOptions};

async fn script_master(client: &AsyncTradeSmart) -> Result<(), Error> {
    let rows = client.instruments(Exchange::Nse, InstrumentsOptions::default()).await?;
    if let Some(row) = rows.iter().find(|r| r.get("TradingSymbol") == Some("SBIN-EQ")) {
        println!("token {:?}", row.get("Token"));
    }
    let path = client.download_instruments(Exchange::Nse, DownloadInstrumentsOptions::default().force(true)).await?;
    println!("saved to {}", path.display());
    Ok(())
}
```

## A call the SDK has no method for

`request(endpoint, Payload, RequestOptions)` sends any documented endpoint with the SDK's authentication, rate limits,
retry rules and logging, and returns the parsed reply as a `RawValue`. Every call says what it is: `RequestOptions::read()`
or `RequestOptions::write()` (or `RequestOptions::new(state_changing)`); there is no default. A write is sent at most
once and never retried, and an unclear answer is `Error::OrderStatusUnknown`; a read is retried on a timeout, a reset
connection or a 5xx answer. Use `write()` for every endpoint that changes something, above all one the SDK has no
method for: the SDK knows only its own writes by name (the order, GTT, OCO, iceberg and login endpoints are always
treated as writes, whatever you say). `Payload` is an ordered list of keys and values; a float has no conversion into
it, so a price cannot slip in as a float.

```rust
use tradesmart::{AsyncTradeSmart, Error, Payload, RequestOptions};

async fn raw(client: &AsyncTradeSmart) -> Result<(), Error> {
    let reply = client.request("GetOrderBook", Payload::new(), RequestOptions::read().expect_list(true)).await?;
    println!("{reply:?}");
    Ok(())
}
```
