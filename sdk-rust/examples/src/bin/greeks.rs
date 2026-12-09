//! Option Greeks: the pure functions run offline, and `--live <TRADINGSYMBOL>` prices one option from the script master
//! and the quotes (read-only).
//!
//! ```text
//! cargo run -p examples --bin greeks
//! cargo run -p examples --bin greeks -- --live <an option's trading symbol, for example NIFTY29DEC26C24000>
//! ```

use tradesmart::greeks::{
    FromPriceOptions, IvOptions, Model, black_scholes, black76, greeks_from_price,
    implied_volatility,
};
use tradesmart::{AsyncTradeSmart, ClientConfig, Exchange, OptionGreeksOptions};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    offline()?;

    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [flag, symbol] = args.as_slice() {
        if flag == "--live" {
            let client = AsyncTradeSmart::from_env(ClientConfig::default())?;
            let g = client
                .option_greeks(Exchange::Nfo, symbol, OptionGreeksOptions::default())
                .await?;
            println!(
                "{symbol}: {} iv {:?} delta {:?} on {:?}",
                g.status, g.iv, g.delta, g.underlying_tradingsymbol
            );
            client.close().await;
        }
    }
    Ok(())
}

/// Nothing here reaches TradeSmart: it is arithmetic in this process.
fn offline() -> Result<(), tradesmart::Error> {
    let years = 7.0 / 365.0;
    let call = black76(24_050.0, 24_000.0, years, 0.065, 0.15, "CE")?;
    println!(
        "black76 call: price {:?} delta {:?} theta/day {:?}",
        call.price, call.delta, call.theta
    );

    let put = black_scholes(24_000.0, 24_000.0, years, 0.065, 0.15, "PE", 0.012)?;
    println!(
        "black-scholes put: price {:?} status {}",
        put.price, put.status
    );

    let iv = implied_volatility(
        85.5,
        24_050.0,
        24_000.0,
        3.0 / 365.0,
        0.065,
        "CE",
        IvOptions::default(),
    )?;
    println!("implied volatility {iv:?}");

    let model: Model = "bsm".parse()?;
    let options = FromPriceOptions::default()
        .model(model)
        .dividend_yield(0.012)
        .tick_size(0.05);
    let g = greeks_from_price(
        Some(85.5),
        Some(24_000.0),
        24_000.0,
        3.0 / 365.0,
        0.065,
        "CE",
        options,
    )?;
    println!(
        "{}: iv {:?} delta {:?} gamma {:?}",
        g.status, g.iv, g.delta, g.gamma
    );
    Ok(())
}
