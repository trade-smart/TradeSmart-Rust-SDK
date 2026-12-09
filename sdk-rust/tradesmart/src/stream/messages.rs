//! [`MessageStream`]: a stream's messages as a `futures_core::Stream` (contract §9.7).

use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll};

use super::StreamMessage;
use super::dispatch::Delivery;
use crate::error::Error;

/// The messages of an [`AsyncTradeSmartStream`](crate::AsyncTradeSmartStream), from
/// [`messages`](crate::AsyncTradeSmartStream::messages): each `Ok` in arrival order, after its handlers; when the stream
/// has ended, the messages already received, then the terminal error (when one ended the stream) as the last item.
///
/// This is the lowest-latency way to act on ticks: await orders inline in the loop.
///
/// ```no_run
/// use futures_util::StreamExt;
/// use tradesmart::{AsyncTradeSmartStream, StreamMessage, StreamOptions};
///
/// # async fn run() -> Result<(), tradesmart::Error> {
/// let stream = AsyncTradeSmartStream::from_env(StreamOptions::default())?;
/// stream.start().await?;
/// stream.subscribe_touchline(&["NSE|22".parse()?]).await?;
/// let mut messages = stream.messages();
/// while let Some(msg) = messages.next().await {
///     if let StreamMessage::TouchlineFeed(tick) = msg? {
///         let _ = tick.last_price; // decide, then e.g. `client.place_order(..).await`
///     }
/// }
/// # Ok(())
/// # }
/// ```
///
/// Messages are kept for it from the first `messages()` call on, under the backlog limit and merge rule
/// ([`ClientConfig::stream_backlog_limit`](crate::ClientConfig::stream_backlog_limit)): a slow or idle taker never
/// holds up the reading of the connection, and waiting ticks of one instrument merge. Dropping it leaves the messages
/// waiting for the next one. One taker at a time: a second one yields one `Error::Configuration` and ends.
pub struct MessageStream {
    state: State,
}

enum State {
    /// The taker of the stream's messages.
    Active(Arc<Delivery>),
    /// A refused taker: one error, then the end.
    Refused(Option<Error>),
    /// Ended.
    Done,
}

impl MessageStream {
    pub(crate) fn active(delivery: Arc<Delivery>) -> Self {
        Self {
            state: State::Active(delivery),
        }
    }

    pub(crate) fn refused(error: Error) -> Self {
        Self {
            state: State::Refused(Some(error)),
        }
    }
}

impl futures_core::Stream for MessageStream {
    type Item = Result<StreamMessage, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match &mut this.state {
            State::Active(delivery) => match delivery.poll_loop(cx) {
                Poll::Ready(Some(msg)) => Poll::Ready(Some(Ok(msg))),
                Poll::Ready(None) => {
                    let terminal = delivery.terminal();
                    this.end();
                    Poll::Ready(terminal.map(Err))
                }
                Poll::Pending => Poll::Pending,
            },
            State::Refused(error) => {
                let error = error.take();
                this.state = State::Done;
                Poll::Ready(error.map(Err))
            }
            State::Done => Poll::Ready(None),
        }
    }
}

impl MessageStream {
    /// Ends this taker; another may be taken.
    fn end(&mut self) {
        if let State::Active(delivery) = std::mem::replace(&mut self.state, State::Done) {
            delivery.taken.store(false, Ordering::SeqCst);
        }
    }
}

impl Drop for MessageStream {
    fn drop(&mut self) {
        self.end();
    }
}

impl fmt::Debug for MessageStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = match self.state {
            State::Active(_) => "active",
            State::Refused(_) => "refused",
            State::Done => "done",
        };
        f.debug_struct("MessageStream")
            .field("state", &state)
            .finish()
    }
}
