//! Place one limit order far from the market, look it up, and cancel it.
//!
//! TEST ACCOUNT ONLY. This program changes state. It is a dry run unless you pass `--place`, and even then it
//! belongs on an account you can afford to be wrong on. The price is far below the market: TradeSmart is expected to
//! refuse it by the price band (`Error::PriceBand`), so nothing rests. With a price inside the band but below the
//! market the order rests without filling, and the program looks it up and cancels it.
//!
//! Try it in the sandbox first (TradeSmart's test environment, not your live account): run
//! `tradesmart login --sandbox` once, then run this with `TRADESMART_ENVIRONMENT=sandbox` set in the same shell (see
//! docs/guide/sandbox.md). The first line it prints names the environment.
//!
//! ```text
//! cargo run -p examples --bin place_and_cancel            # prints the order, sends nothing
//! cargo run -p examples --bin place_and_cancel -- --place # sends it, then cancels it
//! ```

use tradesmart::{
    AsyncTradeSmart, ClientConfig, Error, Exchange, OrderType, PlaceOrderParams, Price, Product,
    TransactionType,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let place = std::env::args().any(|a| a == "--place");
    let client = AsyncTradeSmart::from_env(ClientConfig::default())?;
    // Before anything is sent: which account the orders go to.
    println!(
        "environment: {} (REST {})",
        client.environment(),
        client.config().base_url
    );

    // One share of SBIN at 250.05, far below the market (expect the price-band refusal): a test account only.
    let params = PlaceOrderParams::new(
        Exchange::Nse,
        "SBIN-EQ",
        1,
        TransactionType::Buy,
        Product::Cnc,
        OrderType::Limit,
    )
    .price(Price::text("250.05"))
    .tag("example-0001");
    println!("order: {params:?}");
    if !place {
        println!("dry run: pass --place to send it (test account only)");
        return Ok(());
    }

    let order_id = match client.place_order(params).await {
        Ok(id) => id,
        Err(e @ Error::PriceBand(_)) => {
            // Outside the day's price band: refused, nothing rests.
            eprintln!("refused by the price band, as expected: {e}");
            return Ok(());
        }
        Err(e) if e.is_order_status_unknown() => {
            // It may exist. Never send it again blindly: look for the tag in the order book first.
            eprintln!("outcome unknown ({e}): check orders() for the tag example-0001");
            return Ok(());
        }
        Err(e) if e.is_order_rejected() => {
            eprintln!("rejected: {e}");
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    println!("accepted: {order_id}"); // accepted is not filled

    // The lookup may fail; the order is cancelled whatever happens.
    match client.order_history(&order_id).await {
        Ok(history) => {
            for entry in history {
                if let Some(status) = &entry.status {
                    println!("status: {}", status.as_str());
                }
            }
        }
        Err(e) => eprintln!("could not read the order's history ({e}); cancelling it anyway"),
    }
    let cancelled = client.cancel_order(&order_id).await;
    client.close().await;
    println!("cancelled: {}", cancelled?);
    Ok(())
}
