# Option-chain analytics

`tradesmart::analytics` turns a chain snapshot into a put-call ratio, a max-pain strike and an open-interest buildup
reading. It is plain arithmetic in your process: no call reaches TradeSmart, nothing needs a login. The client methods
`option_chain_snapshot` and `buildup` (below) fetch the inputs. Every number is an exact `rust_decimal::Decimal`. The
results are indicators, not advice.

## The input

A snapshot is an `OptionChainSnapshot` (also at the crate root): the rows of a live chain's `snapshot()` or of
`option_chain_snapshot`. Each `ChainRow` has a `strike`, an `option_type` (`CE` or `PE`; any other value is ignored by
the sums), and optional `open_interest` and `volume`. A missing value counts 0.

## Put-call ratio

`pcr(&snapshot, by)` (or `snapshot.pcr(by)`) is the sum of the `PE` values over the sum of the `CE` values. `by` is a
`PcrBy`: `PcrBy::OpenInterest` (the default) or `PcrBy::Volume`; text parses with `"oi".parse::<PcrBy>()` (trimmed,
any letter case; other text is an `Error::Value`). The result is `None` when the call total is zero. The quotient is
exact and rounded once, half-even, to 28 significant digits, as Python does; a ratio below 0.1 keeps at most 28 decimal
places, and a ratio that does not fit a `Decimal` is `None`.

## Max pain

`max_pain(&snapshot)` (or `snapshot.max_pain()`) returns the strike where the total payout to option buyers is lowest,
and the payout at every candidate. Candidates are the distinct strikes of all rows. A `CE` row pays
`open interest * max(0, s - strike)` at the candidate `s`, a `PE` row `open interest * max(0, strike - s)`. A tie goes
to the lowest strike. The result is `None` when no row has an open interest. `MaxPain::payouts` is a
`BTreeMap<Decimal, Decimal>` in ascending strike order; a strike `24000` and `24000.00` is one key.

## Buildup

`classify_buildup(price_change, oi_change)` takes two `Option<Decimal>`:

| Price | Open interest | State |
| --- | --- | --- |
| up | up | `Buildup::LongBuildup` |
| down | up | `Buildup::ShortBuildup` |
| down | down | `Buildup::LongUnwinding` |
| up | down | `Buildup::ShortCovering` |

A zero or absent change is `Buildup::Neutral`.

`buildup_from_snapshot(&fields)` reads the `(key, value)` pairs of `TradeSmartStream::snapshot` (wire keys `lp`, `c`,
`oi`, `poi`): the price change is `lp - c`, the open-interest change `oi - poi`; a missing, blank or non-numeric value
makes that change `None`. The `BuildupReading` carries the state, both changes and the basis
`previous_close_and_previous_oi`.

```rust
use tradesmart::Buildup;
use tradesmart::analytics::{PcrBy, buildup_from_snapshot, max_pain, pcr};
use tradesmart::OptionChainSnapshot;

fn report(snapshot: &OptionChainSnapshot, quote: &[(String, String)]) {
    println!("PCR by OI: {:?}", pcr(snapshot, PcrBy::OpenInterest));
    if let Some(mp) = max_pain(snapshot) {
        println!("max pain {} over {} strikes", mp.strike, mp.payouts.len());
    }
    let reading = buildup_from_snapshot(quote);
    if reading.state != Buildup::Neutral {
        println!("{} (price {:?}, OI {:?})", reading.state, reading.price_change, reading.oi_change);
    }
}
```

## From the client: `option_chain_snapshot` and `buildup`

Two client methods (on `AsyncTradeSmart` and, blocking, on `TradeSmart`) read what these functions need:

- `option_chain_snapshot(exchange, tradingsymbol, strike_price, count)` is `option_chain` plus one `quote` per contract,
  **one after another**: one `GetOptionChain` and one `GetQuotes` per contract (`4 * count` contracts, 101 requests at
  `count` 25), with no throttle beyond the client's rate limits. `count` is 1 to 50, as for `option_chain` (else
  `Error::RequestValidation` on `cnt`, nothing sent). A contract whose quote is refused for that contract alone
  (`Error::Api` itself, not a subtype; `Error::NotFound`; `Error::ResponseParse`), or that has no token, no strike or a
  type other than CE or PE, is listed in `missing` by its trading symbol, else its token, else `"<strike> <type>"` (`?`
  for an unknown part); every other error (authentication, rate limit, server, transport) is returned and no quote is
  sent after it. Rows are sorted by strike, CE before PE, with `last_price`, `open_interest`, `volume` and `close` from
  the quotes (`bid`, `ask`, `previous_open_interest` and `updated_at` are live-chain fields and stay `None`).
  Dropping the future stops it: nothing is sent after the quote in flight. To watch a chain, use the stream's live
  option chain, which sends no REST request.
- `buildup(exchange, token)` is one `quote` and one `historical_data` call at interval 1 from 00:00 IST today to now:
  the price change is `lp - c`, the open-interest change the sum of the candles' `intoi`, the basis `since_open`. REST
  has no previous-day open interest; `buildup_from_snapshot` gives the full-day view from the stream. A missing side
  (no last price or close, no candle with `intoi`) makes that change `None` and the state `Neutral`.

```rust,no_run
use tradesmart::analytics::PcrBy;
use tradesmart::{AsyncTradeSmart, ClientConfig, Exchange, Price};

#[tokio::main]
async fn main() -> Result<(), tradesmart::Error> {
    let client = AsyncTradeSmart::from_env(ClientConfig::default())?;
    // Use the trading symbol of a current contract.
    let snapshot = client
        .option_chain_snapshot(Exchange::Nfo, "NIFTY29DEC26C24000", Price::text("24000"), 10)
        .await?;
    println!("{} rows, missing {:?}", snapshot.rows.len(), snapshot.missing);
    println!("PCR {:?}, max pain {:?}", snapshot.pcr(PcrBy::OpenInterest), snapshot.max_pain().map(|m| m.strike));

    let reading = client.buildup(Exchange::Nfo, "35001").await?;
    println!("{} since the open (price {:?}, OI {:?})", reading.state, reading.price_change, reading.oi_change);
    Ok(())
}
```

## Overflow

A sum, product or quotient too large for a `Decimal` makes the result `None` (Python's decimal has a far larger exponent
range). A snapshot value that does not fit a `Decimal` exactly (more than 28 decimal places, above about 7.9e28, `1_000`,
non-ASCII digits) counts as missing for `buildup_from_snapshot`. See
[Deviations](deviations.md).
