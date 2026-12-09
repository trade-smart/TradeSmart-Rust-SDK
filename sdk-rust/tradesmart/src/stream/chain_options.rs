//! The optional settings of [`AsyncTradeSmartStream::option_chain`](crate::AsyncTradeSmartStream::option_chain)
//! (contract §9.9).

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use futures_util::future::BoxFuture;

use super::live_chain::{ChainRow, LiveOptionChain};
use crate::price::Price;
use crate::time_input::TimeInput;

/// The `on_update` handler, boxed once.
pub(crate) type UpdateHandler =
    Arc<dyn Fn(LiveOptionChain, ChainRow) -> BoxFuture<'static, ()> + Send + Sync>;

/// The contract's default number of listed strikes on each side of the centre.
pub(crate) const DEFAULT_COUNT: u32 = 25;

/// The optional settings of a live option chain (contract §9.9). A strike, an underlying or both must be given; every
/// other setting has a default.
///
/// ```
/// use tradesmart::{ChainRow, LiveOptionChain, OptionChainOptions};
///
/// let options = OptionChainOptions::default()
///     .underlying("NSE|26000")
///     .count(10)
///     .auto_recenter(true)
///     .on_update(|_chain: LiveOptionChain, row: ChainRow| async move {
///         let _ = (row.strike, row.last_price);
///     });
/// # let _ = options;
/// ```
#[derive(Clone)]
pub struct OptionChainOptions {
    pub(crate) expiry: Option<TimeInput>,
    pub(crate) strike: Option<Price>,
    pub(crate) count: u32,
    pub(crate) underlying: Option<String>,
    pub(crate) auto_recenter: bool,
    pub(crate) on_update: Option<UpdateHandler>,
}

impl Default for OptionChainOptions {
    fn default() -> Self {
        Self {
            expiry: None,
            strike: None,
            count: DEFAULT_COUNT,
            underlying: None,
            auto_recenter: false,
            on_update: None,
        }
    }
}

impl OptionChainOptions {
    /// The series' expiry date: a date as it is, an instant (or epoch seconds) by its IST date. Default: the nearest
    /// listed expiry that has not passed its exchange close (NFO and BFO 15:30 IST, CDS and BCD 12:30, MCX 23:30). A
    /// naive date-time or text that is not a date is refused (`Error::RequestValidation` on `expiry`).
    #[must_use]
    pub fn expiry(mut self, expiry: impl Into<TimeInput>) -> Self {
        self.expiry = Some(expiry.into());
        self
    }

    /// The centre of the window: the listed strike nearest to it (equally near: the lower one) is the pivot. Default:
    /// the underlying's price once it is known (needs [`underlying`](Self::underlying)).
    #[must_use]
    pub fn strike(mut self, strike: impl Into<Price>) -> Self {
        self.strike = Some(strike.into());
        self
    }

    /// The listed strikes on each side of the centre: `count` at or below the pivot (the pivot included) and `count`
    /// above it, fewer at the edges of the listed range. From 1 to 50; default 25.
    #[must_use]
    pub fn count(mut self, count: u32) -> Self {
        self.count = count;
        self
    }

    /// The underlying's instrument key, such as `"NSE|26000"`. The chain holds it for its whole life; its price sets
    /// the first centre when no strike is given and moves the window under [`auto_recenter`](Self::auto_recenter).
    #[must_use]
    pub fn underlying(mut self, key: &str) -> Self {
        self.underlying = Some(key.to_owned());
        self
    }

    /// Moves the window when the listed strike nearest to the underlying's price is at least 2 listed strikes from
    /// the current pivot, at most once per 5 seconds (needs [`underlying`](Self::underlying)). Default: off.
    #[must_use]
    pub fn auto_recenter(mut self, on: bool) -> Self {
        self.auto_recenter = on;
        self
    }

    /// Called with the chain and the changed row after the stream merged a tick of one of the chain's contracts. It
    /// runs on the stream's dispatcher task, one call at a time with the stream's other handlers, after the client's
    /// own `on_touchline` when the client also holds that contract. A panic is logged and passed to `on_error`, like
    /// any handler's. Setting it again replaces it.
    #[must_use]
    pub fn on_update<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(LiveOptionChain, ChainRow) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.on_update = Some(Arc::new(move |chain, row| Box::pin(f(chain, row))));
        self
    }
}

impl fmt::Debug for OptionChainOptions {
    /// The settings, and whether `on_update` is set.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OptionChainOptions")
            .field("expiry", &self.expiry)
            .field("strike", &self.strike)
            .field("count", &self.count)
            .field("underlying", &self.underlying)
            .field("auto_recenter", &self.auto_recenter)
            .field("on_update", &self.on_update.is_some())
            .finish()
    }
}
