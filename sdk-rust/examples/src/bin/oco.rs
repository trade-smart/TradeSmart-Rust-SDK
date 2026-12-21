//! An OCO (one cancels the other) exit: a stop-loss and a target wait on TradeSmart's server, and the one that
//! fires cancels the other.
//!
//! TEST ACCOUNT ONLY. This program changes state. It is a dry run unless you pass `--place`. Both triggers are far
//! from the market. A trigger already crossed when an OCO is placed may fire at once, so check yours.
//!
//! Try it in the sandbox first (TradeSmart's test environment, not your live account): run
//! `tradesmart login --sandbox` once, then run this with `TRADESMART_ENVIRONMENT=sandbox` set in the same shell (see
//! docs/guide/sandbox.md). The first line it prints names the environment.
//!
//! ```text
//! cargo run -p examples --bin oco            # prints the request, sends nothing
//! cargo run -p examples --bin oco -- --place # places the OCO, then cancels it
//! ```

use tradesmart::{
    AsyncTradeSmart, ClientConfig, Exchange, OcoLeg, OrderType, PlaceOcoParams, Price, Product,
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

    // Closing a long: SELL, so the stop-loss trigger sits below the target's. The stop-loss comes first, then the
    // target, so a swapped pair is a mistake you can see in the call.
    let stop_loss = OcoLeg::new()
        .trigger_value(Price::text("100.05"))
        .order_type(OrderType::Limit)
        .price(Price::text("100.05"));
    let target = OcoLeg::new()
        .trigger_value(Price::text("5000.05"))
        .order_type(OrderType::Limit)
        .price(Price::text("5000.05"));
    let params = PlaceOcoParams::new(
        Exchange::Nse,
        "SBIN-EQ",
        TransactionType::Sell,
        1,
        Product::Cnc,
        stop_loss,
        target,
    )
    .tag("example-0004");
    println!("oco: {params:?}");
    if !place {
        println!("dry run: pass --place to send it (test account only)");
        return Ok(());
    }

    let alert_id = match client.place_oco(params).await {
        Ok(id) => id,
        Err(e) if e.is_order_status_unknown() => {
            eprintln!("outcome unknown ({e}): check pending_gtts() for the tag example-0004");
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    println!("oco placed: {alert_id}");
    println!("cancelled: {}", client.cancel_oco(&alert_id).await?);
    client.close().await;
    Ok(())
}
