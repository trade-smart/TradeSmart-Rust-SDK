//! Read the account: profile, margins, positions, holdings and today's order book. Read-only.
//!
//! Uses the saved login or `TRADESMART_CLIENT_ID` with `TRADESMART_ACCESS_TOKEN` (`from_env`).
//!
//! ```text
//! cargo run -p examples --bin account
//! ```

use tradesmart::{AsyncTradeSmart, ClientConfig, HoldingsOptions};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = AsyncTradeSmart::from_env(ClientConfig::default())?;

    let profile = client.profile().await?;
    if let Some(id) = &profile.user_id {
        println!("user {id}");
    }
    let limits = client.margins().await?;
    if let Some(cash) = limits.cash {
        println!("cash {cash}"); // a Decimal: the digits TradeSmart sent
    }
    println!("{} open positions", client.positions().await?.len());
    println!(
        "{} holdings",
        client.holdings(HoldingsOptions::default()).await?.len()
    );

    for order in client.orders().await? {
        if let (Some(id), Some(status)) = (&order.order_id, &order.status) {
            println!("order {id}: {}", status.as_str());
        }
    }
    client.close().await;
    Ok(())
}
