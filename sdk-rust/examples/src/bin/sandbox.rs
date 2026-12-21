//! A read-only check of the TradeSmart sandbox: your profile, funds, one quote and up to three live ticks. Run it once
//! after your first sandbox login to see that the switch, the login and the stream all work. It places no order.
//!
//! ```text
//! tradesmart login --sandbox
//! cargo run -p examples --bin sandbox
//! ```
//!
//! Set-up: see the "The sandbox" guide page (sandbox access comes from TradeSmart). The program asks for the sandbox
//! itself (`ClientConfig::environment`), so it reads only the `TRADESMART_SANDBOX_*` variables or the saved sandbox
//! login, never your production login.
//!
//! Exit codes: 0 once the sandbox answered the reads and the stream connected (a quiet sandbox that sends fewer than
//! three ticks in 30 seconds is not a failure: the program says how many arrived); 1 on any SDK error, including no
//! usable sandbox login; and 1 when NSE `RELIANCE-EQ` is not found, on purpose: the sandbox shares production's
//! script master, so a missing symbol means a broken setup.

use std::time::Duration;

use futures_util::StreamExt;
use tradesmart::{
    AsyncTradeSmart, AsyncTradeSmartStream, ClientConfig, Environment, Exchange, ScripKey,
    StreamMessage, StreamOptions,
};

const TICKS_WANTED: usize = 3;
const TICK_WAIT: Duration = Duration::from_secs(30);

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut config = ClientConfig::default();
    config.environment = Some(Environment::Sandbox);
    let client = AsyncTradeSmart::from_env(config)?;
    println!("Environment:  {}", client.environment());

    let profile = client.profile().await?;
    println!("Profile:      {}", profile.uname.as_deref().unwrap_or("-"));
    let limits = client.margins().await?;
    match limits.cash {
        Some(cash) => println!("Cash:         {cash}"),
        None => println!("Cash:         -"),
    }

    let matches = client.search_instruments("RELIANCE-EQ").await?;
    let token = matches
        .iter()
        .find(|m| {
            m.exchange.as_deref() == Some("NSE")
                && m.tradingsymbol.as_deref() == Some("RELIANCE-EQ")
        })
        .and_then(|m| m.token.as_deref())
        .ok_or("NSE RELIANCE-EQ was not found in the sandbox")?
        .to_owned();
    let quote = client.quote(Exchange::Nse, &token).await?;
    match quote.last_price {
        Some(last) => println!("RELIANCE-EQ:  last price {last}"),
        None => println!("RELIANCE-EQ:  last price -"),
    }

    // The sandbox client's own stream: it connects to the sandbox WebSocket.
    let stream = AsyncTradeSmartStream::from_client(&client, StreamOptions::default())?;
    let result = watch(&stream, &token).await;
    stream.close().await;
    client.close().await;
    result
}

/// Subscribes to the touchline of `token` and counts up to three ticks within 30 seconds.
async fn watch(
    stream: &AsyncTradeSmartStream,
    token: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut messages = stream.messages(); // take it before start(): one consumer at a time
    stream.start().await?;
    stream
        .subscribe_touchline(&[ScripKey::new(Exchange::Nse, token)])
        .await?;

    let mut ticks = 0;
    // The 30 s start now; a quiet sandbox is not a failure.
    let wait = tokio::time::timeout(TICK_WAIT, async {
        while ticks < TICKS_WANTED {
            match messages.next().await {
                // The subscription's acknowledgement (the snapshot), not a tick.
                Some(Ok(StreamMessage::TouchlineAck(ack))) => println!(
                    "Snapshot:     {}|{}",
                    ack.exchange.as_deref().unwrap_or("-"),
                    ack.token.as_deref().unwrap_or("-")
                ),
                Some(Ok(StreamMessage::TouchlineFeed(tick))) => {
                    ticks += 1;
                    let price = tick
                        .last_price
                        .map_or_else(|| "-".to_owned(), |p| p.to_string());
                    println!(
                        "Tick {ticks}:       {}|{} {price}",
                        tick.exchange.as_deref().unwrap_or("-"),
                        tick.token.as_deref().unwrap_or("-")
                    );
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(e),
                None => break, // the stream ended
            }
        }
        Ok(())
    })
    .await;
    if let Ok(outcome) = wait {
        outcome?;
    }
    drop(messages);
    stream.stop().await;
    if ticks < TICKS_WANTED {
        println!(
            "{ticks} of {TICKS_WANTED} ticks arrived in {} s (the sandbox may be quiet; that is not a failure).",
            TICK_WAIT.as_secs()
        );
    }
    println!("Sandbox check passed.");
    Ok(())
}
