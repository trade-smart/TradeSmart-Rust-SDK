//! Live prices and order updates with handlers. Read-only.
//!
//! A handler is an async closure; the stream awaits them one at a time, in arrival order, on its own task, so a
//! handler may `.await` client calls. Keep handlers short. Press Ctrl+C to stop.
//!
//! ```text
//! cargo run -p examples --bin stream_handlers
//! ```

use tradesmart::{AsyncTradeSmartStream, Exchange, ScripKey, StreamMessage, StreamOptions};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = StreamOptions::default()
        .on_touchline(|msg: StreamMessage| async move {
            if let StreamMessage::TouchlineFeed(tick) = msg {
                if let (Some(symbol), Some(price)) = (&tick.tradingsymbol, tick.last_price) {
                    println!("{symbol} {price}");
                }
            }
        })
        .on_order_update(|msg: StreamMessage| async move {
            if let StreamMessage::OrderUpdate(update) = msg {
                println!("order update: {:?}", update.status);
            }
        })
        .on_error(|e| async move { eprintln!("stream error: {e}") })
        .on_state_change(|state| async move { println!("state: {}", state.as_str()) });

    let stream = AsyncTradeSmartStream::from_env(options)?;
    stream.start().await?; // returns once the stream is CONNECTED
    stream.subscribe_orders().await?;
    stream
        .subscribe_touchline(&[ScripKey::new(Exchange::Nse, "22")])
        .await?;

    tokio::signal::ctrl_c().await?;
    stream.close().await; // every task the stream started has ended when this returns
    Ok(())
}
