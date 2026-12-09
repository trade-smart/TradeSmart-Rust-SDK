//! A live option chain kept current by touchline ticks, with no REST requests after the script master. Read-only.
//!
//! The chain is the nearest expiry around the underlying's current price. Run it inside market hours.
//!
//! ```text
//! cargo run -p examples --bin live_option_chain
//! ```

use std::time::Duration;

use tradesmart::{
    AsyncTradeSmartStream, ChainRow, Exchange, LiveOptionChain, OptionChainOptions, StreamOptions,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let stream = AsyncTradeSmartStream::from_env(StreamOptions::default())?;
    stream.start().await?;

    let options = OptionChainOptions::default()
        .underlying("NSE|26000") // the NIFTY 50 index, as exchange|token
        .count(5) // five listed strikes on each side of the centre
        .auto_recenter(true)
        .on_update(|_chain: LiveOptionChain, row: ChainRow| async move {
            if let Some(price) = row.last_price {
                println!("{} {price}", row.tradingsymbol);
            }
        });
    let chain = stream.option_chain(Exchange::Nfo, "NIFTY", options).await?;

    tokio::time::sleep(Duration::from_secs(30)).await;
    for row in chain.rows() {
        println!(
            "{} {} bid {:?} ask {:?}",
            row.strike, row.option_type, row.bid, row.ask
        );
    }
    chain.close().await;
    stream.close().await;
    Ok(())
}
