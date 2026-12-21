//! Place a large order in slices, each below the exchange's freeze quantity, and cancel what was placed.
//!
//! TEST ACCOUNT ONLY. This program changes state. It is a dry run unless you pass `--place`. The price is far below
//! the market: TradeSmart is expected to refuse the first slice by the price band (`Error::PriceBand`), which stops
//! the sliced order with nothing placed; with a price inside the band the slices rest without filling.
//!
//! Try it in the sandbox first (TradeSmart's test environment, not your live account): run
//! `tradesmart login --sandbox` once, then run this with `TRADESMART_ENVIRONMENT=sandbox` set in the same shell (see
//! docs/guide/sandbox.md). The first line it prints names the environment.
//!
//! ```text
//! cargo run -p examples --bin sliced_order            # prints the request, sends nothing
//! cargo run -p examples --bin sliced_order -- --place # sends the slices, then cancels them
//! ```

use tradesmart::{
    AsyncTradeSmart, ClientConfig, Error, Exchange, OrderType, PlaceSlicedOrderParams, Price,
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
    // The client is closed whatever happens below.
    let outcome = run(&client, place).await;
    client.close().await;
    outcome
}

async fn run(client: &AsyncTradeSmart, place: bool) -> Result<(), Box<dyn std::error::Error>> {
    // 10 shares in slices of at most 4, at 250.05: far below the market, a test account only.
    let params = PlaceSlicedOrderParams::new(
        Exchange::Nse,
        "SBIN-EQ",
        10,
        TransactionType::Buy,
        Product::Cnc,
        OrderType::Limit,
    )
    .price(Price::text("250.05"))
    .max_slice_quantity(4)
    .tag("example-0002");
    println!("sliced order: {params:?}");
    if !place {
        println!("dry run: pass --place to send it (test account only)");
        return Ok(());
    }

    let result = match client.place_sliced_order(params).await {
        Ok(result) => result,
        Err(Error::OrderStatusUnknown(unknown)) => {
            // One slice's outcome is unknown: it may exist (look for the tag in orders()). The slices placed before it
            // are known and are cancelled below.
            eprintln!(
                "a slice's outcome is unknown ({unknown}): check orders() for the tag example-0002"
            );
            match unknown.sliced_result {
                Some(result) => result,
                None => return Ok(()),
            }
        }
        Err(e) => return Err(e.into()),
    };
    if result.order_ids.is_empty() && matches!(result.error, Some(Error::PriceBand(_))) {
        // The expected outcome at this price: the first slice is outside the day's price band, so nothing was placed.
        println!("the first slice was refused by the price band, as expected: nothing was placed");
        return Ok(());
    }
    println!(
        "placed {} of {} in slices {:?}",
        result.placed_quantity, result.requested_quantity, result.slice_quantities
    );
    if let Some(error) = &result.error {
        // Sending stopped at a definite refusal; what was placed before it is yours to keep or cancel.
        eprintln!("stopped early: {error}");
    }
    // Cancel every placed slice, carrying on after a failed cancel, and report every failure at the end.
    let mut failures = Vec::new();
    for id in &result.order_ids {
        match client.cancel_order(id).await {
            Ok(cancelled) => println!("cancelled {cancelled}"),
            Err(e) => failures.push(format!("{id}: {e}")),
        }
    }
    if !failures.is_empty() {
        eprintln!("cancel failed for: {failures:?} (check orders())");
        return Err(format!("{} cancel(s) failed", failures.len()).into());
    }
    Ok(())
}
