//! The blocking client [`TradeSmart`]: an [`AsyncTradeSmart`] driven by a private runtime on its own
//! thread. Every REST method is generated from one list ([`blocking_calls!`]), so the two clients cannot drift; a test
//! compares their method names in the public API pin.

use std::borrow::Cow;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::runtime::{BlockingRuntime, Lost};
use crate::analytics::{BuildupReading, OptionChainSnapshot};
use crate::auth::AccessToken;
use crate::client::{
    AsyncTradeSmart, ClientOptions, FromEnvOptions, HistoricalDataOptions, HoldingsOptions,
    ModifyGttParams, ModifyOcoParams, ModifyOrderParams, OptionGreeksOptions, OrderMarginParams,
    PlaceGttParams, PlaceOcoParams, PlaceOrderParams, PlaceSlicedOrderParams, RequestOptions,
    SlicedOrderResult,
};
use crate::config::ClientConfig;
use crate::environments::Environment;
use crate::error::Error;
use crate::greeks::OptionGreeks;
use crate::instruments::{DownloadInstrumentsOptions, InstrumentRow, InstrumentsOptions};
use crate::models::{
    Candle, DailyCandle, Exchange, Gtt, Holding, Limits, OptionContract, Order, OrderHistoryEntry,
    OrderMargin, Position, Product, Quote, ScripMatch, SecurityInfo, Trade, TriggeredGtt,
    UserDetails,
};
use crate::payload::Payload;
use crate::price::Price;
use crate::raw::RawValue;
use crate::time_input::TimeInput;

/// The blocking REST client of one account (contract §2), for programs without an async runtime.
///
/// It has every method of [`AsyncTradeSmart`] under the same name and with the same arguments, minus `async`, and the
/// same behaviour: rate limits, the outcome rules of orders (never resent; an ambiguous outcome is
/// `Error::OrderStatusUnknown`), logging and errors. A client keeps a private tokio runtime on its own thread
/// (`tradesmart-rt`); each call hands its work to that thread and waits for the answer, so a client (or its clones,
/// which share everything) may be used from many threads at once, each call blocking only its own thread.
///
/// Inside async code use [`AsyncTradeSmart`]: a blocking call made from an async task completes, but blocks that
/// task's worker thread until it does. A blocking call cannot be cancelled; the client's timeouts bound it, and an order
/// that timed out after it was sent is `Error::OrderStatusUnknown` (check `orders()` before acting).
///
/// [`close`](Self::close) releases the connections, then stops the runtime and joins its thread (a stream built with
/// [`TradeSmartStream::from_client`](crate::blocking::TradeSmartStream::from_client) keeps the runtime until it is
/// closed too). Every later call returns `Error::Configuration` and sends nothing. Dropping the last clone without
/// `close` signals the runtime to stop without waiting.
///
/// ```no_run
/// use tradesmart::{ClientConfig, Exchange, OrderType, Price, Product, PlaceOrderParams, TradeSmart, TransactionType};
///
/// # fn run() -> Result<(), tradesmart::Error> {
/// let client = TradeSmart::from_env(ClientConfig::default())?;
/// let quote = client.quote(Exchange::Nse, "2885")?;
/// let _ = quote.last_price;
/// let order_id = client.place_order(
///     PlaceOrderParams::new(Exchange::Nse, "RELIANCE-EQ", 1, TransactionType::Buy, Product::Mis, OrderType::Limit)
///         .price(Price::text("2500.05")),
/// )?;
/// # let _ = order_id;
/// client.close();
/// # Ok(())
/// # }
/// ```
///
/// `Debug` shows only the client id and the environment.
#[derive(Clone)]
pub struct TradeSmart {
    inner: Arc<Inner>,
}

/// What every clone shares.
pub(crate) struct Inner {
    pub(crate) client: AsyncTradeSmart,
    pub(crate) runtime: Arc<BlockingRuntime>,
    closed: AtomicBool,
}

impl Drop for Inner {
    /// The last clone is gone without `close()`: the runtime is signalled to stop, without waiting.
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            self.runtime.release_background();
        }
    }
}

impl TradeSmart {
    /// The client of `client_id` (the account's client id, sent as `uid`); see [`AsyncTradeSmart::new`].
    ///
    /// # Errors
    ///
    /// As [`AsyncTradeSmart::new`]; `Error::Configuration` when the client's runtime thread cannot be started.
    pub fn new(client_id: impl Into<String>, options: ClientOptions) -> Result<Self, Error> {
        Self::wrap(AsyncTradeSmart::new(client_id, options)?)
    }

    /// The client the environment and the saved login describe; see [`AsyncTradeSmart::from_env`].
    ///
    /// # Errors
    ///
    /// As [`AsyncTradeSmart::from_env`]; `Error::Configuration` when the client's runtime thread cannot be started.
    pub fn from_env(config: ClientConfig) -> Result<Self, Error> {
        Self::wrap(AsyncTradeSmart::from_env(config)?)
    }

    /// [`TradeSmart::from_env`] with options; see [`AsyncTradeSmart::from_env_with`].
    ///
    /// # Errors
    ///
    /// As [`TradeSmart::from_env`].
    pub fn from_env_with(options: FromEnvOptions) -> Result<Self, Error> {
        Self::wrap(AsyncTradeSmart::from_env_with(options)?)
    }

    /// The blocking client of `client` (tests build `client` over an in-memory transport).
    pub(crate) fn wrap(client: AsyncTradeSmart) -> Result<Self, Error> {
        Ok(Self {
            inner: Arc::new(Inner {
                client,
                runtime: BlockingRuntime::new()?,
                closed: AtomicBool::new(false),
            }),
        })
    }

    /// The shared state (the streams built from the client use its async client and runtime).
    pub(crate) fn inner(&self) -> &Inner {
        &self.inner
    }

    /// The client id.
    pub fn client_id(&self) -> &str {
        self.inner.client.client_id()
    }

    /// The environment the client talks to, `production` or `sandbox`; see [`AsyncTradeSmart::environment`].
    pub fn environment(&self) -> Environment {
        self.inner.client.environment()
    }

    /// The client's resolved configuration (validated; `environment` set, the addresses the client uses, `base_url`
    /// without trailing slashes).
    ///
    /// Reusing a sandbox client's configuration keeps the sandbox addresses even if you change its `environment` to
    /// production (such a client logs a warning): build a production client from `ClientConfig::default()`.
    pub fn config(&self) -> &ClientConfig {
        self.inner.client.config()
    }

    /// The token when it was set as an [`AccessToken`]; see [`AsyncTradeSmart::access_token`].
    pub fn access_token(&self) -> Option<AccessToken> {
        self.inner.client.access_token()
    }

    /// Replaces the token by `token` as text; see [`AsyncTradeSmart::set_access_token`].
    ///
    /// # Errors
    ///
    /// As [`AsyncTradeSmart::set_access_token`].
    pub fn set_access_token(&self, token: &str) -> Result<(), Error> {
        self.inner.client.set_access_token(token)
    }

    /// Replaces the token by `token`; see [`AsyncTradeSmart::set_token`].
    pub fn set_token(&self, token: AccessToken) {
        self.inner.client.set_token(token);
    }

    /// The login page address to open in a browser; see [`AsyncTradeSmart::login_url`].
    ///
    /// # Errors
    ///
    /// As [`AsyncTradeSmart::login_url`].
    pub fn login_url(&self) -> Result<String, Error> {
        self.inner.client.login_url()
    }

    /// Releases the client's connections, then stops its runtime and joins the runtime's thread (once the streams
    /// built from the client are closed too). Every later call (on any clone) returns `Error::Configuration` ("client
    /// is closed; create a new client") and sends nothing; an order call logs `not_sent`. Calling it again does
    /// nothing.
    ///
    /// Calls still running on other threads get up to 2 s to finish; the runtime's shutdown then cancels the rest
    /// (a call so cut off before its request was handed off returns `Error::Configuration`, nothing sent, and an order
    /// call logs `not_sent`; a state-changing call cut off after the hand-off returns `Error::OrderStatusUnknown`,
    /// since it may already have been sent) and waits up to 5 s more for the runtime's threads. So `close()` blocks
    /// for at most the async close (immediate: it only releases connections), plus 2 s, plus 5 s; with no call
    /// running it returns at once.
    pub fn close(&self) {
        if self.inner.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let client = self.inner.client.clone();
        let _ = self.inner.runtime.run(
            async move {
                client.close().await;
                Ok(())
            },
            Lost::Read("close"),
        );
        self.inner.runtime.release();
    }
}

impl fmt::Debug for TradeSmart {
    /// The client id and the environment only, never a token or key.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TradeSmart")
            .field("client_id", &self.client_id())
            .field("environment", &format_args!("{}", self.environment()))
            .finish()
    }
}

/// Takes an argument of a blocking method into the `'static` future that runs on the runtime: `text` (`&str`) as an
/// owned copy, `into T` converted to `T` on the caller's thread, `val` as it is.
macro_rules! carry {
    (text, $arg:ident) => {
        $arg.to_owned()
    };
    (val, $arg:ident) => {
        $arg
    };
    (into $target:ty, $arg:ident) => {{
        let value: $target = $arg.into();
        value
    }};
}

/// Passes a carried argument to the async method.
macro_rules! lend {
    (text, $arg:ident) => {
        &$arg
    };
    (val, $arg:ident) => {
        $arg
    };
    (into, $arg:ident) => {
        $arg
    };
}

/// What a method answers when its reply is lost ([`Lost`]): `read`, `write "<Endpoint>"`, `session`, or `request`
/// (decided per call from its endpoint and options arguments).
macro_rules! lost {
    ($name:ident, read) => {
        Lost::Read(stringify!($name))
    };
    ($name:ident, write $endpoint:literal) => {
        Lost::Write(Cow::Borrowed($endpoint))
    };
    ($name:ident, session) => {
        Lost::Session
    };
    ($name:ident, request $endpoint:ident $options:ident) => {
        Lost::of_request($endpoint, &$options)
    };
}

/// The blocking twins of the async REST methods, from one list: each takes the async method's arguments (`[mode]`
/// says how it travels to the runtime thread) and returns its result.
macro_rules! blocking_calls {
    ($(
        fn $name:ident( $( $arg:ident : $ty:ty [$mode:ident $($target:ty)?] ),* ) -> $ret:ty [$($lost:tt)+];
    )*) => {
        impl TradeSmart {
            $(
                #[doc = concat!(
                    "The blocking form of [`AsyncTradeSmart::", stringify!($name), "`]: the same request, ",
                    "arguments and result. The calling thread waits while the client's runtime thread runs it."
                )]
                ///
                /// # Errors
                ///
                #[doc = concat!(
                    "As [`AsyncTradeSmart::", stringify!($name), "`]; `Error::Configuration` once the client is ",
                    "closed (nothing is sent). `close()` on another thread cutting the call off before its request ",
                    "was handed off is also `Error::Configuration` (nothing sent; an order call logs `not_sent`). A ",
                    "state-changing call cut off after the hand-off, or whose answer is lost to an internal error, is ",
                    "`Error::OrderStatusUnknown`: check `orders()` (`pending_gtts()` for GTT and OCO orders) before ",
                    "acting."
                )]
                pub fn $name(&self $(, $arg: $ty)*) -> Result<$ret, Error> {
                    let lost = lost!($name, $($lost)+);
                    $( let $arg = carry!($mode $($target)?, $arg); )*
                    let client = self.inner.client.clone();
                    self.inner.runtime.run(
                        async move { client.$name($( lend!($mode, $arg) ),*).await },
                        lost,
                    )
                }
            )*
        }

        /// The methods generated by `blocking_calls!` (the parity test).
        #[cfg(test)]
        pub(crate) const BLOCKING_CALLS: &[&str] = &[$( stringify!($name) ),*];
    };
}

blocking_calls! {
    // ---- reads ----
    fn profile() -> UserDetails [read];
    fn margins() -> Limits [read];
    fn positions() -> Vec<Position> [read];
    fn holdings(options: HoldingsOptions [val]) -> Vec<Holding> [read];
    fn orders() -> Vec<Order> [read];
    fn order_history(order_id: &str [text]) -> Vec<OrderHistoryEntry> [read];
    fn trades() -> Vec<Trade> [read];
    fn pending_gtts() -> Vec<Gtt> [read];
    fn triggered_gtts() -> Vec<TriggeredGtt> [read];
    fn gtt_alert_types() -> Vec<String> [read];
    fn search_instruments(text: &str [text]) -> Vec<ScripMatch> [read];
    fn quote(exchange: Exchange [val], token: &str [text]) -> Quote [read];
    fn security_info(exchange: Exchange [val], token: &str [text]) -> SecurityInfo [read];
    fn option_chain(
        exchange: Exchange [val],
        tradingsymbol: &str [text],
        strike_price: impl Into<Price> [into Price],
        count: u32 [val]
    ) -> Vec<OptionContract> [read];
    fn historical_data(
        exchange: Exchange [val],
        token: &str [text],
        options: HistoricalDataOptions [val]
    ) -> Vec<Candle> [read];
    fn daily_history(
        exchange: Exchange [val],
        tradingsymbol: &str [text],
        from: impl Into<TimeInput> [into TimeInput],
        to: impl Into<TimeInput> [into TimeInput]
    ) -> Vec<DailyCandle> [read];
    // ---- derived reads ----
    fn option_greeks(
        exchange: Exchange [val],
        tradingsymbol: &str [text],
        options: OptionGreeksOptions [val]
    ) -> OptionGreeks [read];
    fn option_chain_snapshot(
        exchange: Exchange [val],
        tradingsymbol: &str [text],
        strike_price: impl Into<Price> [into Price],
        count: u32 [val]
    ) -> OptionChainSnapshot [read];
    fn buildup(exchange: Exchange [val], token: &str [text]) -> BuildupReading [read];
    // ---- writes ----
    fn place_order(params: PlaceOrderParams [val]) -> String [write "PlaceOrder"];
    fn modify_order(order_id: &str [text], params: ModifyOrderParams [val]) -> String [write "ModifyOrder"];
    fn cancel_order(order_id: &str [text]) -> String [write "CancelOrder"];
    fn exit_order(order_id: &str [text], product: Product [val]) -> String [write "ExitSNOOrder"];
    fn order_margin(params: OrderMarginParams [val]) -> OrderMargin [read];
    fn place_gtt(params: PlaceGttParams [val]) -> String [write "PlaceGTTOrder"];
    fn modify_gtt(alert_id: &str [text], params: ModifyGttParams [val]) -> String [write "ModifyGTTOrder"];
    fn cancel_gtt(alert_id: &str [text]) -> String [write "CancelGTTOrder"];
    fn place_oco(params: PlaceOcoParams [val]) -> String [write "PlaceOCOOrder"];
    fn modify_oco(alert_id: &str [text], params: ModifyOcoParams [val]) -> String [write "ModifyOCOOrder"];
    fn cancel_oco(alert_id: &str [text]) -> String [write "CancelOCOOrder"];
    // ---- sliced orders ----
    fn place_sliced_order(params: PlaceSlicedOrderParams [val]) -> SlicedOrderResult [write "PlaceOrder"];
    // ---- instruments ----
    fn instruments(exchange: Exchange [val], options: InstrumentsOptions [val]) -> Vec<InstrumentRow> [read];
    fn download_instruments(exchange: Exchange [val], options: DownloadInstrumentsOptions [val]) -> PathBuf [read];
    // ---- login and the raw request ----
    fn generate_session(code: &str [text]) -> AccessToken [session];
    fn request(endpoint: &str [text], payload: Payload [val], options: RequestOptions [val]) -> RawValue [request endpoint options];
}
