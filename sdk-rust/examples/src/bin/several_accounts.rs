//! Several accounts in one process: one client per account. Each client keeps its own token, rate limits,
//! connections and logging, so one account's orders never wait for another's. Read-only.
//!
//! Set `TRADESMART_CLIENT_ID_A` and `TRADESMART_ACCESS_TOKEN_A`, and the same with `_B`.
//!
//! ```text
//! cargo run -p examples --bin several_accounts
//! ```

use tradesmart::{AsyncTradeSmart, ClientOptions};

fn account(suffix: &str) -> Result<AsyncTradeSmart, Box<dyn std::error::Error>> {
    let id = std::env::var(format!("TRADESMART_CLIENT_ID_{suffix}"))?;
    let token = std::env::var(format!("TRADESMART_ACCESS_TOKEN_{suffix}"))?;
    Ok(AsyncTradeSmart::new(
        id,
        ClientOptions::default().access_token(token),
    )?)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let clients = [account("A")?, account("B")?];

    // A client is cheap to clone and every clone shares its pool, limits and token, so each task takes a clone.
    let mut tasks = Vec::new();
    for client in &clients {
        let client = client.clone();
        tasks.push(tokio::spawn(async move {
            let limits = client.margins().await?;
            println!("{}: cash {:?}", client.client_id(), limits.cash);
            Ok::<(), tradesmart::Error>(())
        }));
    }
    for task in tasks {
        task.await??;
    }
    for client in &clients {
        client.close().await;
    }
    Ok(())
}
