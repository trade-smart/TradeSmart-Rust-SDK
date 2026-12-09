//! The blocking client and stream (feature `blocking`, on by default), for programs without an async
//! runtime: [`TradeSmart`] (also at the crate root) has every method of [`AsyncTradeSmart`](crate::AsyncTradeSmart)
//! without `async`. Each client keeps a private tokio runtime on its own thread (`tradesmart-rt`) and every call hops
//! to it and waits for the answer, so it works from any thread.

mod client;
mod live_chain;
mod runtime;
mod stream;

pub use client::TradeSmart;
pub use live_chain::{LiveOptionChain, OptionChainOptions};
pub use stream::{Messages, StreamOptions, TradeSmartStream};

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod blocking_tests;
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod live_chain_tests;
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod stream_tests;
