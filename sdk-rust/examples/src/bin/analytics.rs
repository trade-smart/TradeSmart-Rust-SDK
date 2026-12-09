//! Option-chain analytics: a buildup reading from stream-style fields runs offline, and `--live <TRADINGSYMBOL>
//! <STRIKE>` reads the option chain around that strike and prints its put-call ratio and max pain (read-only; one
//! chain request and up to 40 quotes). Give a strike that exists for the symbol.
//!
//! ```text
//! cargo run -p examples --bin analytics
//! cargo run -p examples --bin analytics -- --live <an option's trading symbol, for example NIFTY29DEC26C24000> 24000
//! ```

use tradesmart::analytics::{PcrBy, buildup_from_snapshot};
use tradesmart::{AsyncTradeSmart, ClientConfig, Exchange, Price};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The merged snapshot fields of one contract (last price `lp`, previous close `c`, open interest `oi`, previous
    // open interest `poi`): price up and open interest up is a long buildup.
    let fields: Vec<(String, String)> = [
        ("lp", "101.5"),
        ("c", "100"),
        ("oi", "1500"),
        ("poi", "1200"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    let reading = buildup_from_snapshot(&fields);
    println!(
        "{} (price change {:?}, OI change {:?})",
        reading.state, reading.price_change, reading.oi_change
    );

    let by: PcrBy = "oi".parse()?;
    println!("put-call ratio basis: {by:?}");

    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [flag, symbol, strike] = args.as_slice() {
        if flag == "--live" {
            let client = AsyncTradeSmart::from_env(ClientConfig::default())?;
            let snapshot = client
                .option_chain_snapshot(Exchange::Nfo, symbol, Price::text(strike.as_str()), 10)
                .await?;
            println!(
                "{} rows, missing {:?}",
                snapshot.rows.len(),
                snapshot.missing
            );
            println!("PCR {:?}", snapshot.pcr(by));
            println!("max pain {:?}", snapshot.max_pain().map(|m| m.strike));
            client.close().await;
        }
    }
    Ok(())
}
