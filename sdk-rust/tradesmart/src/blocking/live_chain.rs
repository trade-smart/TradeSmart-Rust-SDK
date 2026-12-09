//! The blocking live option chain (contract §9.9): an async [`LiveOptionChain`](crate::LiveOptionChain)
//! driven by its stream's runtime thread, its `on_update` a plain closure on the stream's dispatcher thread (through the
//! same forwarder as the stream's handlers, so the async chain's rules hold: one call at a time with the stream's
//! other handlers, after the client's own `on_touchline`, none after `close()` returns).

use std::fmt;
use std::sync::Arc;

use chrono::NaiveDate;
use rust_decimal::Decimal;

use super::stream::{Bound, Orphan, TradeSmartStream, forward};
use crate::error::Error;
use crate::models::Exchange;
use crate::price::Price;
use crate::stream::{ChainRow, OptionChainSnapshot};
use crate::time_input::TimeInput;

/// The `Error::RequestTimeout` texts of the chain calls (`{timeout}` filled in), as Python's sync chain.
const OPEN_TIMEOUT: &str = "live option chain was not created within {timeout}s; the call was cancelled and anything \
                            it subscribed is released";
const RECENTER_TIMEOUT: &str = "live option chain recentre did not finish within {timeout}s; it was cancelled, and the \
                                chain keeps its old window or has the new one";
const CLOSE_TIMEOUT_TEXT: &str = "live option chain close did not finish within {timeout}s; the chain is closed and \
                                  its keys are released in the background";
/// The same calls made inside one of the stream's handlers: they run inline on the stream's dispatcher and cannot be
/// cancelled, so they keep running after the timeout.
const OPEN_INLINE_TIMEOUT: &str = "live option chain was not created within {timeout}s; the call is still running on \
                                   the stream's dispatcher, and the chain it creates will be closed";
const RECENTER_INLINE_TIMEOUT: &str = "live option chain recentre did not finish within {timeout}s; it is still \
                                       running on the stream's dispatcher, and the chain will keep its old window or \
                                       have the new one";
const CLOSE_INLINE_TIMEOUT: &str = "live option chain close did not finish within {timeout}s; the chain is closed and \
                                    its keys are released when the call finishes";

/// The blocking `on_update` handler.
type UpdateFn = Arc<dyn Fn(&LiveOptionChain, &ChainRow) + Send + Sync>;

/// The optional settings of a blocking live option chain (contract §9.9): as
/// [`OptionChainOptions`](crate::OptionChainOptions), with a plain-closure [`on_update`](Self::on_update). A strike, an
/// underlying or both must be given.
///
/// ```
/// use tradesmart::ChainRow;
/// use tradesmart::blocking::{LiveOptionChain, OptionChainOptions};
///
/// let options = OptionChainOptions::default()
///     .underlying("NSE|26000")
///     .count(10)
///     .on_update(|_chain: &LiveOptionChain, row: &ChainRow| {
///         let _ = (row.strike, row.last_price);
///     });
/// # let _ = options;
/// ```
#[derive(Clone, Default)]
pub struct OptionChainOptions {
    /// The settings (its `on_update` stays unset).
    base: crate::stream::OptionChainOptions,
    on_update: Option<UpdateFn>,
}

impl OptionChainOptions {
    /// The series' expiry date; see [`OptionChainOptions::expiry`](crate::OptionChainOptions::expiry).
    #[must_use]
    pub fn expiry(mut self, expiry: impl Into<TimeInput>) -> Self {
        self.base = self.base.expiry(expiry);
        self
    }

    /// The centre of the window; see [`OptionChainOptions::strike`](crate::OptionChainOptions::strike).
    #[must_use]
    pub fn strike(mut self, strike: impl Into<Price>) -> Self {
        self.base = self.base.strike(strike);
        self
    }

    /// The listed strikes on each side of the centre, 1 to 50 (default 25); see
    /// [`OptionChainOptions::count`](crate::OptionChainOptions::count).
    #[must_use]
    pub fn count(mut self, count: u32) -> Self {
        self.base = self.base.count(count);
        self
    }

    /// The underlying's instrument key; see [`OptionChainOptions::underlying`](crate::OptionChainOptions::underlying).
    #[must_use]
    pub fn underlying(mut self, key: &str) -> Self {
        self.base = self.base.underlying(key);
        self
    }

    /// Moves the window with the underlying's price; see
    /// [`OptionChainOptions::auto_recenter`](crate::OptionChainOptions::auto_recenter).
    #[must_use]
    pub fn auto_recenter(mut self, on: bool) -> Self {
        self.base = self.base.auto_recenter(on);
        self
    }

    /// Called with the chain and the changed row after the stream merged a tick of one of the chain's contracts. It
    /// runs on the stream's dispatcher thread, one call at a time with the stream's other handlers, after the client's
    /// own `on_touchline` when the client also holds that contract; inside it the chain may be read, recentred or
    /// closed. A panic is logged and passed to `on_error`, like any handler's. Setting it again replaces it.
    #[must_use]
    pub fn on_update(
        mut self,
        f: impl Fn(&LiveOptionChain, &ChainRow) + Send + Sync + 'static,
    ) -> Self {
        self.on_update = Some(Arc::new(f));
        self
    }
}

impl fmt::Debug for OptionChainOptions {
    /// The settings, and whether `on_update` is set.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = &self.base;
        f.debug_struct("OptionChainOptions")
            .field("expiry", &b.expiry)
            .field("strike", &b.strike)
            .field("count", &b.count)
            .field("underlying", &b.underlying)
            .field("auto_recenter", &b.auto_recenter)
            .field("on_update", &self.on_update.is_some())
            .finish()
    }
}

/// A blocking live option chain (contract §9.9), from [`TradeSmartStream::option_chain`]: the same readers as
/// [`LiveOptionChain`](crate::LiveOptionChain), with [`recenter`](Self::recenter) and [`close`](Self::close) blocking.
/// Clones share one chain. It keeps its stream's handle; the chain itself ends with [`close`](Self::close) or with the
/// stream: dropping every clone without `close()` keeps its keys subscribed until the stream stops or closes.
///
/// `Debug` shows the exchange, symbol, expiry, centre and whether it is closed (the SDK never logs it).
#[derive(Clone)]
pub struct LiveOptionChain {
    chain: crate::stream::LiveOptionChain,
    stream: TradeSmartStream,
}

impl LiveOptionChain {
    /// The chain's exchange.
    pub fn exchange(&self) -> Exchange {
        self.chain.exchange()
    }

    /// The symbol as passed, trimmed.
    pub fn symbol(&self) -> &str {
        self.chain.symbol()
    }

    /// The series' expiry date.
    pub fn expiry(&self) -> NaiveDate {
        self.chain.expiry()
    }

    /// The pivot of the window, or `None` while there is no window yet.
    pub fn centre(&self) -> Option<Decimal> {
        self.chain.centre()
    }

    /// The window's strikes, ascending.
    pub fn strikes(&self) -> Vec<Decimal> {
        self.chain.strikes()
    }

    /// Whether the chain is closed.
    pub fn is_closed(&self) -> bool {
        self.chain.is_closed()
    }

    /// The window's rows, by strike, then CE before PE; see [`LiveOptionChain::rows`](crate::LiveOptionChain::rows).
    pub fn rows(&self) -> Vec<ChainRow> {
        self.chain.rows()
    }

    /// The current values as an [`OptionChainSnapshot`]; see
    /// [`LiveOptionChain::snapshot`](crate::LiveOptionChain::snapshot).
    pub fn snapshot(&self) -> OptionChainSnapshot {
        self.chain.snapshot()
    }

    /// Moves the window to `strike` and blocks until it is done; see
    /// [`LiveOptionChain::recenter`](crate::LiveOptionChain::recenter). Usable inside a handler.
    ///
    /// # Errors
    ///
    /// As [`LiveOptionChain::recenter`](crate::LiveOptionChain::recenter); `Error::RequestTimeout` when the runtime
    /// thread does not finish it in time (twice the connect and read timeouts, plus 32 s; it is cancelled, and the
    /// chain keeps its old window or has the new one).
    pub fn recenter(&self, strike: impl Into<Price>) -> Result<(), Error> {
        let (chain, strike) = (self.chain.clone(), strike.into());
        self.stream.hop(
            Box::pin(async move { chain.recenter(strike).await }),
            Some(self.bound(RECENTER_TIMEOUT, RECENTER_INLINE_TIMEOUT)),
        )
    }

    /// Stops the chain and releases its keys, blocking until done: no `on_update` of this chain starts once it
    /// returns; see [`LiveOptionChain::close`](crate::LiveOptionChain::close). Idempotent; usable inside `on_update`
    /// and any other handler of the stream (there it returns without waiting for the handler running it).
    pub fn close(&self) {
        let chain = self.chain.clone();
        // A timeout leaves the chain closed, its keys released in the background.
        let _ = self.stream.hop(
            Box::pin(async move {
                chain.close().await;
                Ok(())
            }),
            Some(self.bound(CLOSE_TIMEOUT_TEXT, CLOSE_INLINE_TIMEOUT)),
        );
    }

    fn bound(&self, message: &'static str, inline_message: &'static str) -> Bound {
        Bound {
            wait: self.stream.chain_wait(),
            message,
            inline_message,
        }
    }
}

impl fmt::Debug for LiveOptionChain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.chain, f)
    }
}

impl TradeSmartStream {
    /// Watches one option series live and blocks until the chain is subscribed; see
    /// [`AsyncTradeSmartStream::option_chain`](crate::AsyncTradeSmartStream::option_chain). No REST request is sent;
    /// the script-master download is its only HTTP traffic. `on_update` runs on the stream's dispatcher thread.
    ///
    /// # Errors
    ///
    /// As [`AsyncTradeSmartStream::option_chain`](crate::AsyncTradeSmartStream::option_chain); `Error::RequestTimeout`
    /// when the runtime thread does not finish in time (twice the connect and read timeouts, plus 32 s). Made
    /// outside a handler the call is cancelled; inside one it keeps running on the stream's dispatcher, and the chain
    /// it creates is closed.
    pub fn option_chain(
        &self,
        exchange: Exchange,
        symbol: &str,
        options: OptionChainOptions,
    ) -> Result<LiveOptionChain, Error> {
        let mut base = options.base;
        if let Some(f) = options.on_update {
            let (link, weak) = (Arc::clone(self.link()), Arc::new(self.downgrade()));
            base = base.on_update(
                move |chain: crate::stream::LiveOptionChain, row: ChainRow| {
                    let (f, weak) = (Arc::clone(&f), Arc::clone(&weak));
                    forward(
                        Arc::clone(&link),
                        Box::new(move || {
                            // Upgraded on the dispatcher thread: should this be the stream's last handle, it is let go here.
                            if let Some(stream) = weak.upgrade() {
                                f(&LiveOptionChain { chain, stream }, &row);
                            }
                        }),
                    )
                },
            );
        }
        let (stream, symbol) = (self.stream(), symbol.to_owned());
        // A chain created after this call gave up (inline in a handler, or just before the cancel landed) reached no
        // one: it is closed, so nothing stays subscribed for it.
        let orphan: Orphan<crate::stream::LiveOptionChain> = Box::new(|chain| {
            Box::pin(async move {
                chain.close().await;
            })
        });
        let chain = self.hop_with(
            Box::pin(async move { stream.option_chain(exchange, &symbol, base).await }),
            Some(Bound {
                wait: self.chain_wait(),
                message: OPEN_TIMEOUT,
                inline_message: OPEN_INLINE_TIMEOUT,
            }),
            Some(orphan),
        )?;
        Ok(LiveOptionChain {
            chain,
            stream: self.clone(),
        })
    }
}
