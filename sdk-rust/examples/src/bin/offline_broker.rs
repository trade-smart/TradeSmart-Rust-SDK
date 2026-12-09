//! The offline broker: a local TradeSmart server your code talks to with the SDK's real client, so a strategy can be
//! tested with no account, keys or network. It needs the `testing` feature of this crate:
//!
//! ```text
//! cargo run -p examples --features testing --bin offline_broker
//! ```
//!
//! `cargo test -p examples --features testing` runs the same flow as a test.
//!
//! Local broker only; never touches an account.

use tradesmart::testing::{Instrument, OfflineBroker};
use tradesmart::{Exchange, OrderStatus, OrderType, PlaceOrderParams, Product, TransactionType};

/// Starts a broker, places one order through the client and fills it from the test's side.
async fn run() -> Result<OrderStatus, tradesmart::Error> {
    let broker = OfflineBroker::start(None).await?;
    broker.add_instrument(Instrument::new("NSE", "3045", "SBIN-EQ"))?;
    broker.set_quote("NSE", "3045", &[("last_price", "101.10")])?;

    let client = broker.client()?;
    let quote = client.quote(Exchange::Nse, "3045").await?;
    let order = PlaceOrderParams::new(
        Exchange::Nse,
        "SBIN-EQ",
        10,
        TransactionType::Buy,
        Product::Mis,
        OrderType::Limit,
    )
    .price(quote.last_price.unwrap_or_default());
    let id = client.place_order(order).await?;
    println!("placed {id}");

    // The test plays the exchange: the whole order fills at 101.10.
    broker.fill(&id, "101.10".parse().unwrap_or_default(), None)?;
    let book = client.orders().await?;
    let status = book
        .first()
        .and_then(|o| o.status.clone())
        .unwrap_or(OrderStatus::Unknown(String::new()));
    println!("status {}", status.as_str());

    broker.close().await;
    Ok(status)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    run().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use tradesmart::OrderStatus;

    #[tokio::test]
    async fn the_example_runs_offline_and_the_order_completes() {
        assert_eq!(super::run().await.unwrap(), OrderStatus::Complete);
    }
}
