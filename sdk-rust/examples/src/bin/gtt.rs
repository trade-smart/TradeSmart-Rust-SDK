//! A good-till-triggered (GTT) order: an alert on the last price that places an order when it fires.
//!
//! TEST ACCOUNT ONLY. This program changes state. It is a dry run unless you pass `--place`. The trigger is far from
//! the market, so the alert should never fire.
//!
//! Try it in the sandbox first (TradeSmart's test environment, not your live account): run
//! `tradesmart login --sandbox` once, then run this with `TRADESMART_ENVIRONMENT=sandbox` set in the same shell (see
//! docs/guide/sandbox.md). The first line it prints names the environment.
//!
//! ```text
//! cargo run -p examples --bin gtt            # prints the request, sends nothing
//! cargo run -p examples --bin gtt -- --place # places the alert, lists it, cancels it
//! ```

use tradesmart::{
    AsyncTradeSmart, ClientConfig, Exchange, GttAlertType, OrderType, PlaceGttParams, Price,
    Product, TransactionType,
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

    // Buy 1 SBIN at 100.05 if the last price falls below 100.05: far below the market, a test account only.
    let params = PlaceGttParams::new(
        Exchange::Nse,
        "SBIN-EQ",
        GttAlertType::LtpBelow,
        1,
        TransactionType::Buy,
        Product::Cnc,
        OrderType::Limit,
    )
    .trigger_value(Price::text("100.05"))
    .price(Price::text("100.05"))
    .tag("example-0003");
    println!("gtt: {params:?}");
    if !place {
        println!("dry run: pass --place to send it (test account only)");
        return Ok(());
    }

    let alert_id = match client.place_gtt(params).await {
        Ok(id) => id,
        Err(e) if e.is_order_status_unknown() => {
            // It may exist: look in pending_gtts() before sending anything again.
            eprintln!("outcome unknown ({e}): check pending_gtts()");
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    println!("alert placed: {alert_id}");
    // The listing may fail; the alert is cancelled whatever happens.
    match client.pending_gtts().await {
        Ok(pending) => println!("{} pending alerts", pending.len()),
        Err(e) => eprintln!("could not list the pending alerts ({e}); cancelling anyway"),
    }
    let cancelled = client.cancel_gtt(&alert_id).await;
    client.close().await;
    println!("cancelled: {}", cancelled?);
    Ok(())
}
