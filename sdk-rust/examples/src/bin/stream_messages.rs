//! Live prices as a `futures` stream: `messages()`. Read-only.
//!
//! This is the loop the "Latency" guide page recommends for tick-to-order code: an order is awaited inline, with no
//! box or task per message. Press Ctrl+C to stop.
//!
//! ```text
//! cargo run -p examples --bin stream_messages
//! ```

use futures_util::StreamExt;
use tradesmart::{AsyncTradeSmartStream, Exchange, ScripKey, StreamMessage, StreamOptions};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let stream = AsyncTradeSmartStream::from_env(StreamOptions::default())?;
    let mut messages = stream.messages(); // take it before start(): one consumer at a time
    stream.start().await?;
    stream
        .subscribe_touchline(&[ScripKey::new(Exchange::Nse, "22")])
        .await?;

    let stop = tokio::signal::ctrl_c();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            _ = &mut stop => break,
            item = messages.next() => match item {
                Some(Ok(StreamMessage::TouchlineFeed(tick))) => {
                    if let Some(price) = tick.last_price {
                        // A strategy decides here and may `.await` an order call right here.
                        println!("{price}");
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => eprintln!("stream error: {e}"),
                None => break, // the stream ended
            },
        }
    }
    drop(messages);
    stream.close().await;
    Ok(())
}
