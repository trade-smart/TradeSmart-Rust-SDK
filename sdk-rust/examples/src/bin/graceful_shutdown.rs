//! A long-running service skeleton: one client, one stream, and a clean shutdown on Ctrl+C. Read-only as written; a
//! strategy's order calls go where the comment says (and belong on a test account while you develop them).
//!
//! The pattern: keep the client and the stream, wait for the signal beside the work, then `stop` the stream and
//! `close` both. When `close()` returns, every task the SDK started has ended, so the runtime can shut down.
//!
//! ```text
//! cargo run -p examples --bin graceful_shutdown
//! ```

use futures_util::StreamExt;
use tradesmart::{
    AsyncTradeSmart, AsyncTradeSmartStream, ClientConfig, Exchange, ScripKey, StreamMessage,
    StreamOptions,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = AsyncTradeSmart::from_env(ClientConfig::default())?;
    client.profile().await?; // a warm connection before the first tick (see the Latency page)

    let stream = AsyncTradeSmartStream::from_client(&client, StreamOptions::default())?;
    let mut messages = stream.messages();
    stream.start().await?;
    stream
        .subscribe_touchline(&[ScripKey::new(Exchange::Nse, "22")])
        .await?;

    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => {
                println!("shutting down");
                break;
            }
            item = messages.next() => match item {
                Some(Ok(StreamMessage::TouchlineFeed(tick))) => {
                    // Decide here. An order call is awaited right here, in the loop, for example
                    // `client.place_order(params).await`; keep the call short and handle OrderStatusUnknown.
                    let _ = tick.last_price;
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => eprintln!("stream error: {e}"),
                None => break,
            },
        }
    }

    drop(messages);
    stream.close().await;
    client.close().await;
    Ok(())
}
