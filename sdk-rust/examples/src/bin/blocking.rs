//! A program with no async runtime: the blocking client. Read-only.
//!
//! `TradeSmart` has every method of `AsyncTradeSmart` without `async`. It keeps a private runtime on its own thread,
//! so call it from plain threads, not from inside async code.
//!
//! ```text
//! cargo run -p examples --bin blocking
//! ```

use tradesmart::{ClientConfig, Exchange, TradeSmart};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = TradeSmart::from_env(ClientConfig::default())?;

    let quote = client.quote(Exchange::Nse, "22")?;
    if let (Some(symbol), Some(price)) = (&quote.tradingsymbol, quote.last_price) {
        println!("{symbol} {price}");
    }
    let limits = client.margins()?;
    println!("cash {:?}", limits.cash);

    client.close(); // joins the client's runtime thread
    Ok(())
}
