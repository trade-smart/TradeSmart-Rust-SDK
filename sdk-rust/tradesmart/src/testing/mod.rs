//! The offline broker (feature `testing`): a local TradeSmart server that the SDK's real clients talk to, so your
//! strategy code can be tested with no account, keys, network or market hours (contract §16).
//!
//! [`OfflineBroker::start`] binds a loopback HTTP server on `127.0.0.1` (a free port) and
//! [`OfflineBroker::client`] builds a real [`AsyncTradeSmart`](crate::AsyncTradeSmart) wired to it, already logged in
//! with a synthetic token valid for 24 hours. [`OfflineBroker::memory_client`] answers from the same state in memory,
//! without a socket. The test sets the market (instruments, quotes, candles, funds, holdings, positions) and drives
//! every order (accept, fill, trigger, cancel, reject); the broker never fills, prices or rejects by itself.
//! [`OfflineBroker::fail_next`] arms a [`Drill`]: a failure on the next call of one endpoint.
//!
//! The same loopback port serves the stream and the script master: [`OfflineBroker::stream`] builds a real
//! [`AsyncTradeSmartStream`](crate::AsyncTradeSmartStream) that gets an `om` after every order change, a `pm` after a
//! fill and the touchline and depth feeds of [`OfflineBroker::tick`]; the stream drills
//! ([`drop_stream`](OfflineBroker::drop_stream), [`refuse_stream_login`](OfflineBroker::refuse_stream_login),
//! [`silence_stream`](OfflineBroker::silence_stream)) exercise reconnects, refused logins and heartbeat silence.
//! [`OfflineBroker::close`] stops the streams it built, then the server, then removes the private folder
//! ([`OfflineBroker::instruments_dir`]); dropping the broker does the same without waiting.
//!
//! ```
//! use tradesmart::testing::{Instrument, OfflineBroker};
//! use tradesmart::{Exchange, OrderType, PlaceOrderParams, Product, TransactionType};
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), tradesmart::Error> {
//! let broker = OfflineBroker::start(None).await?;
//! broker.add_instrument(Instrument::new("NSE", "3045", "SBIN-EQ"))?;
//! let client = broker.client()?;
//! let order = PlaceOrderParams::new(
//!     Exchange::Nse,
//!     "SBIN-EQ",
//!     10,
//!     TransactionType::Buy,
//!     Product::Mis,
//!     OrderType::Market,
//! );
//! let id = client.place_order(order).await?;
//! broker.fill(&id, "101.50".parse().unwrap_or_default(), None)?;
//! assert_eq!(client.positions().await?[0].net_quantity, Some(10));
//! broker.close().await;
//! # Ok(())
//! # }
//! ```
//!
//! Nothing here is loaded unless the feature is on, and no client, stream or configuration code depends on it.

mod broker;
mod drills;
mod instrument;
mod lifecycle;
mod memory;
mod replies;
mod rest;
mod state;
mod stream_routes;
mod ws;

pub use broker::OfflineBroker;
pub use drills::Drill;
pub use instrument::Instrument;
pub use state::{OfflineOrder, OfflineRequest, PlaceMode};

use crate::error::Error;

/// The error of a broker method given an unusable value (an unknown field, a value that is not a number, an order in
/// the wrong state, a closed broker): the contract's `ValueError`. `message` says what is wrong and never holds a
/// price, a token or another secret.
pub(crate) fn invalid_input(message: &str) -> Error {
    Error::value(message)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod rest_tests;
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod stream_tests;
