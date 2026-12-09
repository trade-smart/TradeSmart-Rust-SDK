# Option Greeks

`tradesmart::greeks` prices European options and computes their Greeks and implied volatility. It is plain maths in your
process: no call reaches TradeSmart, nothing needs a login, and every function returns at once. The client method
`option_greeks` (below) does the same for an option by its trading symbol, reading the script master and the quotes it
needs. The results are model estimates: they may differ from other platforms and must not be the sole basis of a risk
decision.

## The four functions

| Function | What it gives |
| --- | --- |
| `black76(forward, strike, years, rate, volatility, option_type)` | Black-76 price and Greeks of an option on a future (`forward` is the future's price) |
| `black_scholes(spot, strike, years, rate, volatility, option_type, dividend_yield)` | Black-Scholes-Merton price and Greeks on the spot price with a continuous dividend yield |
| `implied_volatility(option_price, underlying, strike, years, rate, option_type, IvOptions)` | The volatility that reproduces a traded price, or `None` |
| `greeks_from_price(option_price, underlying, strike, years, rate, option_type, FromPriceOptions)` | The implied volatility and Greeks of a traded price, with the expiry-day rules |

Every number is an `f64`. The model functions return a `Greeks` record; `implied_volatility` returns `Option<f64>`.
`option_type` is `CE`, `CALL`, `PE` or `PUT` (surrounding white space ignored, any letter case).

```rust
use tradesmart::greeks::{black76, black_scholes};

fn main() -> Result<(), tradesmart::Error> {
    // A NIFTY-style call on the future, 7 days to expiry, 15 % volatility.
    let call = black76(24_050.0, 24_000.0, 7.0 / 365.0, 0.065, 0.15, "CE")?;
    println!("price {:?} delta {:?} theta/day {:?}", call.price, call.delta, call.theta);

    // The same strike priced on spot with a 1.2 % dividend yield.
    let on_spot = black_scholes(24_000.0, 24_000.0, 7.0 / 365.0, 0.065, 0.15, "PE", 0.012)?;
    println!("put {:?} status {}", on_spot.price, on_spot.status);
    Ok(())
}
```

### Options and defaults

`implied_volatility` and `greeks_from_price` take their optional parameters as a value built with setters:

| Type | Field | Default |
| --- | --- | --- |
| `IvOptions`, `FromPriceOptions` | `model`: `Model::Black76` (on the future's price) or `Model::Bsm` (on spot) | `Model::Black76` |
| `IvOptions`, `FromPriceOptions` | `dividend_yield`: annual, continuous; used by `Model::Bsm` only | `DEFAULT_DIVIDEND_YIELD` (0) |
| `FromPriceOptions` | `tick_size`: the option's tick; a price within half a tick of the discounted intrinsic value has no implied volatility (0 when unknown, a negative one counts as 0) | 0 |

`underlying` is the future's price for `Model::Black76` and the spot price for `Model::Bsm`. A `Model` also parses from
text: `"black76"` or `"bsm"`, trimmed, any letter case; other text is an `Error::Value`. `Model` is `#[non_exhaustive]`: a
`match` on it needs a `_` arm.

```rust
use tradesmart::greeks::{FromPriceOptions, IvOptions, Model, greeks_from_price, implied_volatility};

fn main() -> Result<(), tradesmart::Error> {
    let years = 3.0 / 365.0;
    let iv = implied_volatility(85.5, 24_050.0, 24_000.0, years, 0.065, "CE", IvOptions::default())?;
    println!("implied volatility {iv:?}");

    let model: Model = "bsm".parse()?;
    let options = FromPriceOptions::default().model(model).dividend_yield(0.012).tick_size(0.05);
    let g = greeks_from_price(Some(85.5), Some(24_000.0), 24_000.0, years, 0.065, "CE", options)?;
    println!("{}: iv {:?} delta {:?} gamma {:?}", g.status, g.iv, g.delta, g.gamma);
    Ok(())
}
```

The constants: `DEFAULT_RATE` (0.065, 6.5 % a year), `DEFAULT_DIVIDEND_YIELD` (0), `MIN_YEARS` (one minute) and
`NEAR_EXPIRY_YEARS` (thirty minutes), in years of 365 days.

## Conventions

- `years` is calendar time to expiry in years of 365 days; `rate` and `dividend_yield` are annual and continuously
  compounded (`0.065` is 6.5 %).
- `theta` is per calendar day, `vega` per volatility point (0.01) and `rho` per 1 % of rate (0.01).
- Black-76 `delta` and `gamma` are with respect to the future's price, and its `rho` holds the future's price fixed
  (`-years * price`). The dividend yield does not enter Black-76: a futures price already reflects dividends.
- `iv` is the volatility used (the model functions) or solved (`greeks_from_price`); `price` is the model price, the
  traded price (`greeks_from_price`) or the intrinsic value at expiry.

## Expiry day: `None` and the status

The formulas floor the time to expiry at one minute (`years_to_expiry` still reports the real time) and clamp `d1` and
`d2` to ±40, so the last minutes before expiry give usable numbers. **A value that is not finite is `None`:** a
`Greeks` field is never NaN or an infinity, whatever the inputs, and no input makes a function panic. `gamma`, for
example, is `None` when the volatility is so small that `σ·√t` underflows to zero.

Every result carries a `status`:

| Status | When | Values |
| --- | --- | --- |
| `ok` | 30 minutes or more left | The Greeks at the given or solved volatility |
| `near_expiry` | Under 30 minutes left | As `ok`; treat them with care |
| `expired` | `years <= 0` | `price` is the intrinsic value; delta 1 or 0 for a call, 0 or -1 for a put by moneyness (±0.5 at the money); gamma, theta, vega and rho 0; `iv` `None` |
| `price_at_or_below_intrinsic` | `greeks_from_price`: the price is at or below the discounted intrinsic value plus half a tick, or no volatility up to 500 % reproduces it (also a price **above** what 500 % gives, typically a stale last price on expiry day) | `iv` `None` and the at-expiry Greeks for the option's moneyness; `price` is the traded price |
| `no_price` | `greeks_from_price`: no (or a non-positive or non-finite) underlying or option price | Every value `None` |

`greeks_from_price` checks in this order: the underlying price, expiry, the option price, the intrinsic value, then the
solve. `implied_volatility` returns `None` for a non-positive or non-finite price, an expired option, or a price no
volatility between 0.01 % and 500 % reproduces within 1e-8.

## Errors

An invalid input is an `Error::Value` (`is_value()`, `contract_name()` `"ValueError"`): an option type other than the
four words, a price, strike or volatility that is not a positive finite number, a time, rate, dividend yield or tick
size that is not finite, or a rate or yield so large that its discount factor `exp(-rate * years)` overflows. The
message names the parameter (`strike must be a positive finite number`); it never holds a price.

```rust
use tradesmart::greeks::black76;

fn main() {
    let err = black76(24_000.0, 0.0, 0.1, 0.065, 0.15, "CE").unwrap_err();
    assert!(err.is_value());
    println!("{err}"); // strike must be a positive finite number
}
```

## From the client: `option_greeks`

`option_greeks(exchange, tradingsymbol, OptionGreeksOptions)`, on `AsyncTradeSmart` and (blocking) on `TradeSmart`,
does the lookups for you and returns an `OptionGreeks`: it finds the option in the script master, picks the model,
quotes what it was not given and calls `greeks_from_price`.

- **The model.** With `spot_price` it is Black-Scholes-Merton on that spot, with the dividend yield, and no future is
  read. Otherwise it is Black-76 on the future's price: `underlying_price` when given, else the future selected from
  the script master (the one of the option's own expiry, else the nearest later, else the nearest earlier) and quoted.
  Giving both `spot_price` and `underlying_price` is an `Error::Value`.
- **The carry.** A selected future of another expiry is brought to the option's expiry as
  `F * exp(-(rate - dividend_yield) * (Tf - To))` (`forward` in the result), except on MCX, whose options are written on
  the future itself. Pass the index's dividend yield, or for a currency option the foreign interest rate, as
  `dividend_yield`.
- **The requests.** At most two `GetQuotes`, the future's first; none for a price you gave. After the expiry instant
  (the exchange's close in IST, or `expiry_time`) the option is not quoted: the status is `expired`, and when the
  future's quote is then refused for that contract (`Error::Api` itself, `Error::NotFound`, `Error::ResponseParse`) the
  status is `no_price`. A quote without a last price, or a forward too large for a float, is `no_price` as well.
- **The script master** is downloaded or reused as by `instruments()` and parsed once per file version.

| `OptionGreeksOptions` setter | Default |
| --- | --- |
| `rate(f64)`: annual, continuously compounded | `DEFAULT_RATE` (0.065) |
| `dividend_yield(f64)`: annual, continuous | `DEFAULT_DIVIDEND_YIELD` (0) |
| `option_price(impl Into<Price>)` | quoted (not after expiry) |
| `underlying_price(impl Into<Price>)`: the future's price, Black-76 | the selected future, quoted |
| `spot_price(impl Into<Price>)`: the spot, Black-Scholes-Merton | none |
| `expiry_time(impl Into<String>)`: `HH:MM` or `HH:MM:SS` in IST | the exchange's close (NFO and BFO 15:30, CDS and BCD 12:30, MCX 23:30) |

A price is used as the `f64` of its decimal text. Text outside the decimal grammar is an `Error::Value` naming the
parameter (`option_price must be a finite number, ...`), never the text; a NaN or infinite `Price::from_f64`, or text
beyond `f64`'s range (`1e400`), counts as no price.

```rust,no_run
use tradesmart::{AsyncTradeSmart, ClientConfig, Exchange, OptionGreeksOptions, Price};

#[tokio::main]
async fn main() -> Result<(), tradesmart::Error> {
    let client = AsyncTradeSmart::from_env(ClientConfig::default())?;
    // Use the trading symbol of a current contract. Black-76 on the selected future, both prices quoted.
    let g = client
        .option_greeks(Exchange::Nfo, "NIFTY29DEC26C24000", OptionGreeksOptions::default().dividend_yield(0.012))
        .await?;
    println!("{}: iv {:?} delta {:?} on {:?} (forward {:?})", g.status, g.iv, g.delta, g.underlying_tradingsymbol, g.forward);

    // Black-Scholes-Merton on a spot you give, with your own option price: only the script master is read.
    let options = OptionGreeksOptions::default().spot_price(Price::text("24050")).option_price(Price::text("85.50"));
    let g = client.option_greeks(Exchange::Nfo, "NIFTY29DEC26C24000", options).await?;
    println!("{} {}: {:?}", g.model, g.status, g.iv);
    Ok(())
}
```

Errors, in the order they are checked: before anything is read or sent, a rate or dividend yield that is not finite
(`rate must be a finite number, got nan`), a price outside the grammar, a malformed `expiry_time`
(each an `Error::Value`), then an unknown exchange (`Error::RequestValidation` on `exch`), then both a spot and an
underlying price (`Error::Value`); after the script
master is read, an option not in it or a malformed row, no usable future, or an exchange without a known close and no
`expiry_time` (`Error::Value`); after the quotes, a rate or yield so large that a discount or carry factor overflows
(`Error::Value`). The download and the quotes fail as those calls fail; a quote error is returned as it is (except the
expired case above).

## Records

`Greeks` holds `price`, `iv`, `delta`, `gamma`, `theta`, `vega`, `rho` (each an `Option<f64>`), `status` and
`years_to_expiry`. `OptionGreeks` holds the same Greeks plus every input used, so a result can be explained: the option's
trading symbol and traded price, the underlying (its trading symbol and price, the forward and whether the future
expires with the option), the model, rate and dividend yield, the expiry instant and the time of the calculation. Both
are `#[non_exhaustive]`: read their fields, never build them.
