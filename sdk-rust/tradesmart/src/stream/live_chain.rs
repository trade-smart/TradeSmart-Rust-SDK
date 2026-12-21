//! The live option chain (contract §9.9): one option series watched on the stream, its contracts from the
//! script master, its values from the touchline messages. Building, reading, recentring, reconnecting and closing a
//! chain send no REST request; the script-master download (through the client's row cache) is its only HTTP traffic.
//!
//! **Locks.** `op` orders the window changes (the factory's first window, explicit and automatic recentres, the
//! release at close); it is taken before the engine's lock and never inside it, and never across an `.await` (an
//! explicit recentre reads the script master first). `state` guards the chain's data; the engine's feed takes it with
//! the engine's lock held, so it is never held while calling the engine or user code. The hub's lock is a leaf.
//!
//! **Tasks.** The feed only records, marks rows as waiting (one dispatch-queue entry per chain, however many rows wait)
//! and starts an automatic move on a task of the hub's, which the stream awaits when it stops. `on_update` runs only on
//! the stream's dispatcher task, one call at a time with the stream's other handlers.

use std::collections::{HashMap, HashSet};
use std::fmt;
#[cfg(test)]
use std::future::Future;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use chrono::{DateTime, FixedOffset, NaiveDate};
use futures_util::future::{BoxFuture, Either, select};
use rust_decimal::Decimal;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::chain_holders::{ChainFeed, HolderId};
use super::chain_options::{OptionChainOptions, UpdateHandler};
use super::chain_window::{
    ChainContract, ChainSeries, listed_strikes, nearest_index, recenter_target, series_contracts,
    window_around,
};
use super::dispatch::Delivery;
use super::engine::CLOSED_MESSAGE;
use super::proto::CLOSE_TIMEOUT;
use super::scrip_key::{ScripKey, wire_key};
use super::snapshots::Snapshots;
use super::{AsyncTradeSmartStream, ScriptSource, StreamInner};
use crate::client::{AsyncTradeSmart, ClientOptions, utc_now};
use crate::core::decimal::parse_decimal_text;
use crate::core::fields::{FieldValue, field_stream_price, field_volume, py_strip};
use crate::error::Error;
use crate::instruments::rows::IndexRef;
use crate::log::{SafeText, ts_debug, ts_warn};
use crate::models::Exchange;
use crate::net::failure::TransportFailure;
use crate::net::pool::{Phase, SendErrorSource, SendFailure, SendOptions};
use crate::net::transport::{PreparedRequest, RawResponse, Transport};
use crate::price::Price;
use crate::time_input::{IST, TimeInput};

/// The error of a call on a closed chain.
pub(crate) const CHAIN_CLOSED_MESSAGE: &str = "live option chain is closed";

/// The least time between two automatic tries (the first window or a recentre), counted from the start of the
/// previous try, refused or not.
const RECENTER_COOLDOWN: Duration = Duration::from_secs(5);

/// The longest window: `count` listed strikes on each side (the REST `GetOptionChain` cap).
const MAX_COUNT: u32 = 50;

/// The exchanges whose script master lists options.
const OPTION_EXCHANGES: [&str; 5] = ["BCD", "BFO", "CDS", "MCX", "NFO"];

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---- the public records ----

/// One option contract of a chain (contract §11.5): its strike, type and identity, and the stream's latest values.
///
/// A live chain's rows (contract §9.9) take their values from the stream's merged snapshot of each contract, so a row
/// starts with the touchline acknowledgement's values and changes with each feed; a value the stream has not received
/// is `None`.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainRow {
    /// The strike.
    pub strike: Decimal,
    /// `CE` or `PE`.
    pub option_type: String,
    /// The trading symbol (the script master's `TradingSymbol`).
    pub tradingsymbol: String,
    /// The instrument token.
    pub token: String,
    /// The last traded price (`lp`).
    pub last_price: Option<Decimal>,
    /// The open interest (`oi`).
    pub open_interest: Option<Decimal>,
    /// The traded volume (`v`).
    pub volume: Option<Decimal>,
    /// The previous close (`c`).
    pub close: Option<Decimal>,
    /// The best bid (`bp1`).
    pub bid: Option<Decimal>,
    /// The best ask (`sp1`).
    pub ask: Option<Decimal>,
    /// The previous day's open interest (`poi`).
    pub previous_open_interest: Option<Decimal>,
    /// When the last touchline message (acknowledgement or feed) of this contract arrived while the chain held it, in
    /// IST; `None` until the first one.
    pub updated_at: Option<DateTime<FixedOffset>>,
}

/// Quotes of a set of option contracts taken at `fetched_at` (contract §11.5): a live chain's
/// [`snapshot`](LiveOptionChain::snapshot).
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OptionChainSnapshot {
    /// The exchange code, such as `NFO`.
    pub exchange: String,
    /// The symbol the chain was built for.
    pub tradingsymbol: String,
    /// When the values were read (IST).
    pub fetched_at: DateTime<FixedOffset>,
    /// The rows with values, by strike, then CE before PE.
    pub rows: Vec<ChainRow>,
    /// The contracts with no values yet: their trading symbol (their token when it has none).
    pub missing: Vec<String>,
}

// ---- the hub: the stream's chains ----

/// The hub's state.
#[derive(Default)]
struct HubState {
    chains: Vec<Arc<ChainCore>>,
    /// The stream has ended: no chain is added any more.
    closed: bool,
    /// The automatic moves under way.
    moves: JoinSet<()>,
    /// The stream is stopping: no move starts any more.
    moves_closed: bool,
}

/// The live option chains of one stream: their list (the dispatcher notifies them after the client's handlers), their
/// automatic moves, and the identities of their holdings.
#[derive(Default)]
pub(crate) struct ChainHub {
    state: Mutex<HubState>,
    /// The number of chains (read on every message without the lock).
    count: AtomicUsize,
    next_id: AtomicU64,
}

impl ChainHub {
    /// Adds `core`; refused once the stream has ended.
    fn register(&self, core: &Arc<ChainCore>) -> Result<(), Error> {
        let mut state = lock(&self.state);
        if state.closed {
            return Err(Error::tradesmart(CLOSED_MESSAGE));
        }
        state.chains.push(Arc::clone(core));
        self.count.store(state.chains.len(), Ordering::SeqCst);
        Ok(())
    }

    /// Removes the chain `id`.
    fn unregister(&self, id: HolderId) {
        let mut state = lock(&self.state);
        state.chains.retain(|c| c.id != id);
        self.count.store(state.chains.len(), Ordering::SeqCst);
    }

    /// Whether the stream has no chain (read without the lock).
    pub(crate) fn is_empty(&self) -> bool {
        self.count.load(Ordering::SeqCst) == 0
    }

    /// Whether the stream has ended (no chain is added any more).
    fn is_closed(&self) -> bool {
        lock(&self.state).closed
    }

    /// The chains (a copy, taken without holding the lock afterwards).
    pub(crate) fn chains(&self) -> Vec<Arc<ChainCore>> {
        if self.count.load(Ordering::SeqCst) == 0 {
            return Vec::new();
        }
        lock(&self.state).chains.clone()
    }

    /// Closes every chain because the stream has ended, and refuses new ones. It takes only the hub's lock and each
    /// chain's own: the stream's sink calls it with the engine's lock held.
    pub(crate) fn abandon_all(&self) {
        let chains = {
            let mut state = lock(&self.state);
            state.closed = true;
            self.count.store(0, Ordering::SeqCst);
            std::mem::take(&mut state.chains)
        };
        for chain in chains {
            chain.abandon();
        }
    }

    /// Runs an automatic move of `core` on a task of its own, which [`ChainHub::end_moves`] awaits; nothing once the
    /// stream is stopping. The feed calls it with the engine's lock held: it only starts the task.
    fn launch(&self, core: Arc<ChainCore>) {
        let mut state = lock(&self.state);
        if state.moves_closed {
            core.move_finished();
            return;
        }
        while state.moves.try_join_next().is_some() {}
        state.moves.spawn(async move {
            // From the receive path a move logs its refusal itself and returns nothing to raise.
            let _ = core.automatic_move(false);
        });
    }

    /// Refuses further automatic moves and waits for those under way (they do no I/O and run no handler, so they end
    /// at once).
    pub(crate) async fn end_moves(&self) {
        let mut moves = {
            let mut state = lock(&self.state);
            state.moves_closed = true;
            std::mem::take(&mut state.moves)
        };
        while moves.join_next().await.is_some() {}
    }

    /// Waits until no automatic move is under way (tests).
    #[cfg(test)]
    pub(crate) async fn moves_settled(&self) {
        loop {
            {
                let mut state = lock(&self.state);
                while state.moves.try_join_next().is_some() {}
                if state.moves.is_empty() {
                    return;
                }
            }
            tokio::task::yield_now().await;
        }
    }

    fn next_id(&self) -> HolderId {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }
}

// ---- one chain ----

/// The chain's data.
struct ChainState {
    /// The series' contracts and their listed strikes (from creation or the last explicit recentre).
    series: Arc<Vec<ChainContract>>,
    listed: Arc<Vec<Decimal>>,
    /// The pivot; `None` while there is no window yet.
    centre: Option<Decimal>,
    strikes: Vec<Decimal>,
    /// The window's contracts, by strike, then CE before PE.
    contracts: Vec<ChainContract>,
    /// The window's contracts by key.
    by_key: HashMap<String, usize>,
    /// The keys with a touchline message since the chain holds them (their snapshot time is the row's `updated_at`).
    fed: HashSet<String>,
    /// The keys whose update waits for the dispatcher; `marker_waiting` says the chain's entry is in its queue.
    pending: HashSet<String>,
    marker_waiting: bool,
    /// When the last automatic try started.
    last_try: Option<Instant>,
    closed: bool,
    /// The stream closed the chain (it ended) before any `close()`: the factory's reason to fail.
    abandoned: bool,
}

/// What every handle of one chain shares.
pub(crate) struct ChainCore {
    id: HolderId,
    me: Weak<ChainCore>,
    stream: Weak<StreamInner>,
    delivery: Weak<Delivery>,
    snapshots: Arc<Snapshots>,
    exchange: Exchange,
    code: String,
    symbol: String,
    expiry: NaiveDate,
    count: usize,
    underlying: Option<String>,
    auto_recenter: bool,
    /// The first centre comes from the underlying's price (no strike given).
    from_underlying: bool,
    on_update: Option<UpdateHandler>,
    op: Mutex<()>,
    state: Mutex<ChainState>,
    /// An automatic move was started and has not finished.
    moving: watch::Sender<bool>,
    /// The chain is closed.
    stopped: watch::Sender<bool>,
    /// The number of this chain's `on_update` calls running.
    updating: watch::Sender<usize>,
}

/// A live option chain on an [`AsyncTradeSmartStream`] (contract §9.9): the CE and PE of `count` listed strikes on
/// each side of a centre, their values from the stream's touchline messages, and optionally the underlying, which can
/// move the window. Build one with [`AsyncTradeSmartStream::option_chain`]; [`close`](Self::close) it when done
/// (stopping or closing the stream closes it too).
///
/// Clones are cheap and share one chain. Dropping every clone without [`close`](Self::close) does not close the chain:
/// its keys stay subscribed (and count toward the 1000-subscription limit) until the stream stops or closes. Reading a
/// closed chain returns its last values. `Debug` shows the exchange,
/// symbol, expiry, centre and whether it is closed; since it shows the symbol and the centre (a strike), the SDK never
/// logs it, and neither should a program that keeps symbols and prices out of its logs.
#[derive(Clone)]
pub struct LiveOptionChain {
    core: Arc<ChainCore>,
}

/// The checked arguments of a chain.
struct ChainArgs {
    exchange: Exchange,
    code: String,
    symbol: String,
    expiry: Option<NaiveDate>,
    strike: Option<Decimal>,
    count: usize,
    underlying: Option<String>,
    auto_recenter: bool,
    on_update: Option<UpdateHandler>,
}

/// The factory's checks (contract §9.9), before anything is downloaded or subscribed: an exchange with options in the
/// script master, a non-blank symbol, a count from 1 to 50, an underlying for an automatic recentre, a strike or an
/// underlying, a strike that is a decimal, an underlying that is one instrument key, an expiry that is a date. Each
/// refusal is an `Error::RequestValidation` naming its field.
fn check_args(
    exchange: Exchange,
    symbol: &str,
    options: OptionChainOptions,
) -> Result<ChainArgs, Error> {
    let code = exchange.as_str().to_owned();
    if !exchange.is_known() || !OPTION_EXCHANGES.contains(&code.as_str()) {
        return Err(Error::validation(
            "exchange",
            "value_error",
            "the exchange has no options in the script master; use one of BCD, BFO, CDS, MCX, NFO",
        ));
    }
    let symbol = py_strip(symbol);
    if symbol.is_empty() {
        return Err(Error::validation(
            "symbol",
            "value_error",
            "the symbol must not be blank",
        ));
    }
    if !(1..=MAX_COUNT).contains(&options.count) {
        return Err(Error::validation(
            "count",
            "value_error",
            "count must be from 1 to 50",
        ));
    }
    if options.auto_recenter && options.underlying.is_none() {
        return Err(Error::validation(
            "auto_recenter",
            "value_error",
            "auto_recenter needs underlying",
        ));
    }
    if options.strike.is_none() && options.underlying.is_none() {
        return Err(Error::validation(
            "strike",
            "value_error",
            "give strike, underlying or both",
        ));
    }
    let strike = options.strike.as_ref().map(strike_of).transpose()?;
    let underlying = options
        .underlying
        .as_deref()
        .map(|text| {
            ScripKey::from_str(text)
                .ok()
                .and_then(|key| wire_key(&key))
                .ok_or_else(|| {
                    Error::validation(
                        "underlying",
                        "value_error",
                        "underlying must be one instrument key, such as NSE|26000",
                    )
                })
        })
        .transpose()?;
    let expiry = options.expiry.as_ref().map(expiry_date).transpose()?;
    Ok(ChainArgs {
        exchange,
        code,
        symbol: symbol.to_owned(),
        expiry,
        strike,
        count: usize::try_from(options.count).unwrap_or(25),
        underlying,
        auto_recenter: options.auto_recenter,
        on_update: options.on_update,
    })
}

/// A strike as a decimal, else an `Error::RequestValidation` on `strike` (never holding the value).
fn strike_of(price: &Price) -> Result<Decimal, Error> {
    let text = price.wire_text("strike")?;
    parse_decimal_text(&text)
        .ok_or_else(|| Error::validation("strike", "decimal_parsing", "expected decimal text"))
}

/// The date of an expiry input: a date as it is, an instant (or epoch seconds) by its IST date; anything else is an
/// `Error::RequestValidation` on `expiry`.
fn expiry_date(input: &TimeInput) -> Result<NaiveDate, Error> {
    input.ist_date().ok_or_else(|| {
        Error::validation(
            "expiry",
            "value_error",
            "expiry must be a date, such as 2026-12-03",
        )
    })
}

impl AsyncTradeSmartStream {
    /// Watches one option series live (contract §9.9): its contracts from the script master of `exchange` (downloaded
    /// or reused like a client's, through the client's parsed-row cache), its values from the touchline messages; no
    /// REST request is ever sent. `symbol` is the script master's `Symbol` (`NIFTY`; on BFO the common name, `SENSEX`,
    /// or the code in the file, `BSXOPT`), compared trimmed and ignoring case. `options` must give a strike, an underlying or both.
    ///
    /// It returns once the contracts are read and the first window is subscribed (without a strike: once the
    /// underlying is subscribed or, when the stream already holds it with a known price, once that first window is).
    /// Before [`start`](Self::start) only the subscriptions are registered, as with
    /// [`subscribe_touchline`](Self::subscribe_touchline). A chain its own first `on_update` closed before this returned
    /// is returned closed.
    ///
    /// ```no_run
    /// use tradesmart::{AsyncTradeSmartStream, Exchange, OptionChainOptions};
    ///
    /// # async fn run(stream: AsyncTradeSmartStream) -> Result<(), tradesmart::Error> {
    /// let chain = stream
    ///     .option_chain(Exchange::Nfo, "NIFTY", OptionChainOptions::default().underlying("NSE|26000").count(10))
    ///     .await?;
    /// for row in chain.rows() {
    ///     let _ = (row.strike, &row.option_type, row.last_price);
    /// }
    /// chain.close().await;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// `Error::RequestValidation` for an argument the contract refuses (before anything is downloaded or subscribed)
    /// and for a symbol and expiry with no option contracts (its message lists similar symbols; nothing subscribed);
    /// `Error::SubscriptionLimit` over 1000 subscriptions (nothing sent); `Error::TradeSmart` for a stopped stream (also
    /// one that stops while the chain starts); a script-master download's error (the stream stays usable).
    pub async fn option_chain(
        &self,
        exchange: Exchange,
        symbol: &str,
        options: OptionChainOptions,
    ) -> Result<LiveOptionChain, Error> {
        let args = check_args(exchange, symbol, options)?;
        let inner = &self.inner;
        inner.chains_allowed()?;
        let index = inner.chain_index(&args.exchange).await?;
        inner.chains_allowed()?;
        let series = series_contracts(&index, &args.code, &args.symbol, args.expiry, utc_now())?;
        drop(index);
        let strike = args.strike;
        let core = ChainCore::new(inner, args, series);
        core.start(strike, inner).await?;
        Ok(LiveOptionChain { core })
    }

    /// The client the chains read the script master through, made on first use (tests).
    #[cfg(test)]
    pub(crate) fn script_client_for_test(&self) -> Result<AsyncTradeSmart, Error> {
        self.inner.script_client()
    }

    /// Reads script masters for the chains through `client` (tests).
    #[cfg(test)]
    pub(crate) fn set_script_client(&self, client: AsyncTradeSmart) {
        let _ = self.inner.script_client.set(Ok(client));
    }

    /// Runs `f` after a chain's first window is held, before its factory returns (tests: a chain closed by its own first
    /// `on_update` before the factory returned).
    #[cfg(test)]
    pub(crate) fn set_after_chain_held<F, Fut>(&self, f: F)
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        *lock(&self.inner.after_chain_held) = Some(Arc::new(move || Box::pin(f())));
    }
}

/// The test hook run after a chain's first window is held.
#[cfg(test)]
pub(crate) type AfterHeld = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

/// The transport of the client a stream makes for its chains' script master: it refuses every REST request (a chain
/// sends none; the script-master download has its own connection).
struct NoRest;

impl Transport for NoRest {
    fn send(
        &self,
        _req: PreparedRequest,
        _opts: SendOptions,
    ) -> BoxFuture<'_, Result<RawResponse, TransportFailure>> {
        Box::pin(async {
            Err(TransportFailure::from_send(&SendFailure {
                phase: Phase::PoolWait,
                error: SendErrorSource::Closed,
            }))
        })
    }

    fn close(&self) {}
}

impl StreamInner {
    /// Refuses a chain on a stopped or ended stream.
    fn chains_allowed(&self) -> Result<(), Error> {
        if self.delivery.stop_requested() || self.delivery.chains.is_closed() {
            return Err(Error::tradesmart(CLOSED_MESSAGE));
        }
        Ok(())
    }

    /// The client whose script master the chains read: the client the stream was built from, else one made on first
    /// use from the stream's configuration and environment, which sends no REST request.
    fn script_client(&self) -> Result<AsyncTradeSmart, Error> {
        self.script_client
            .get_or_init(|| match &self.script_source {
                ScriptSource::Client(client) => Ok(client.clone()),
                ScriptSource::Build(config, env) => AsyncTradeSmart::with_deps_unannounced(
                    self.client_id.clone(),
                    ClientOptions::default().config((**config).clone()),
                    Arc::new(NoRest),
                    Arc::clone(env),
                ),
                #[cfg(test)]
                ScriptSource::Unset => Err(Error::configuration("no script master for the chains")),
            })
            .clone()
    }

    /// The script master of `exchange` for a chain (downloaded or reused, parsed once per file version); a read the
    /// stream's end cuts short is the stream's closed error.
    async fn chain_index(&self, exchange: &Exchange) -> Result<IndexRef, Error> {
        let client = self.script_client()?;
        let mut done = self.delivery.done();
        let read = std::pin::pin!(client.script_index(exchange));
        let ended = std::pin::pin!(async move {
            let _ = done.wait_for(|d| *d).await;
        });
        match select(read, ended).await {
            Either::Left((result, _)) => result,
            Either::Right(_) => Err(Error::tradesmart(CLOSED_MESSAGE)),
        }
    }
}

impl ChainCore {
    fn new(inner: &Arc<StreamInner>, args: ChainArgs, series: ChainSeries) -> Arc<Self> {
        let listed = Arc::new(listed_strikes(
            &series
                .contracts
                .iter()
                .map(|c| c.strike)
                .collect::<Vec<_>>(),
        ));
        Arc::new_cyclic(|me| Self {
            id: inner.delivery.chains.next_id(),
            me: me.clone(),
            stream: Arc::downgrade(inner),
            delivery: Arc::downgrade(&inner.delivery),
            snapshots: inner.engine.snapshots(),
            exchange: args.exchange,
            code: args.code,
            symbol: args.symbol,
            expiry: series.expiry,
            count: args.count,
            underlying: args.underlying,
            auto_recenter: args.auto_recenter,
            from_underlying: args.strike.is_none(),
            on_update: args.on_update,
            op: Mutex::new(()),
            state: Mutex::new(ChainState {
                series: Arc::new(series.contracts),
                listed,
                centre: None,
                strikes: Vec::new(),
                contracts: Vec::new(),
                by_key: HashMap::new(),
                fed: HashSet::new(),
                pending: HashSet::new(),
                marker_waiting: false,
                last_try: None,
                closed: false,
                abandoned: false,
            }),
            moving: watch::Sender::new(false),
            stopped: watch::Sender::new(false),
            updating: watch::Sender::new(0),
        })
    }

    fn stream(&self) -> Result<Arc<StreamInner>, Error> {
        self.stream
            .upgrade()
            .ok_or_else(|| Error::tradesmart(CLOSED_MESSAGE))
    }

    pub(crate) fn is_closed(&self) -> bool {
        lock(&self.state).closed
    }

    // ---- start ----

    /// Registers the chain with the stream and holds the first window, or only the underlying (no strike). With no
    /// strike and an underlying someone already held (no new acknowledgement comes), its known positive price makes
    /// the first window here; a move the feed started meanwhile is waited for. On failure the chain is closed (its
    /// keys released) and the error returned.
    async fn start(
        self: &Arc<Self>,
        strike: Option<Decimal>,
        inner: &Arc<StreamInner>,
    ) -> Result<(), Error> {
        let held = self.hold_first(strike, inner);
        #[cfg(test)]
        {
            let hook = lock(&inner.after_chain_held).clone();
            if let Some(hook) = hook {
                hook().await;
            }
        }
        let result = match held {
            Ok(true) => self.first_window_from_known_price().await,
            Ok(false) => Ok(()),
            Err(error) => Err(error),
        };
        self.finish_start(result).await
    }

    /// The registration and the first holding; `Ok(true)` when the first window should come from the underlying's
    /// known price.
    fn hold_first(
        self: &Arc<Self>,
        strike: Option<Decimal>,
        inner: &Arc<StreamInner>,
    ) -> Result<bool, Error> {
        inner.delivery.chains.register(self)?;
        let feed: Arc<dyn ChainFeed> = Arc::clone(self) as Arc<dyn ChainFeed>;
        inner.engine.chain_register(self.id, feed);
        let _op = lock(&self.op);
        match (strike, &self.underlying) {
            (Some(strike), _) => self.move_to(strike, None).map(|()| false),
            // Already held by another holder (its price may be known) when this acquire did not give it its first
            // holder: decided by the acquire itself, under the engine's lock.
            (None, Some(underlying)) => inner
                .engine
                .chain_acquire(self.id, std::slice::from_ref(underlying))
                .map(|first| first.is_empty()),
            (None, None) => Ok(false),
        }
    }

    /// Makes the first window from the underlying's known price (that counts as the first automatic try), or waits for
    /// the move the feed started meanwhile.
    async fn first_window_from_known_price(&self) -> Result<(), Error> {
        let due = {
            let mut state = lock(&self.state);
            self.due_move_locked(&mut state, Instant::now())
        };
        if due {
            return self.automatic_move(true);
        }
        let mut moving = self.moving.subscribe();
        let mut stopped = self.stopped.subscribe();
        let idle = std::pin::pin!(async move {
            let _ = moving.wait_for(|m| !*m).await;
        });
        let closed = std::pin::pin!(async move {
            let _ = stopped.wait_for(|s| *s).await;
        });
        let _ = select(idle, closed).await;
        Ok(())
    }

    /// The factory's result once the first window is held: the closed error when the stream closed the chain; `Ok`
    /// when the chain's own `close()` closed it first (its first `on_update` can run before the factory returns);
    /// else `result`, the chain closed when it is an error.
    async fn finish_start(self: &Arc<Self>, result: Result<(), Error>) -> Result<(), Error> {
        let (closed, abandoned) = {
            let state = lock(&self.state);
            (state.closed, state.abandoned)
        };
        let handle = LiveOptionChain {
            core: Arc::clone(self),
        };
        if abandoned {
            handle.close().await;
            return Err(Error::tradesmart(CHAIN_CLOSED_MESSAGE));
        }
        if closed {
            return Ok(());
        }
        if let Err(error) = result {
            handle.close().await;
            return Err(error);
        }
        Ok(())
    }

    // ---- the feed (the engine's lock is held) ----

    /// Starts an automatic try when one is due (no window yet, or a recentre by at least 2 listed strikes) outside the
    /// 5-second wait: records the try's start and marks a move under way; `true` then. It never calls the engine.
    fn due_move_locked(&self, state: &mut ChainState, now: Instant) -> bool {
        if state.closed || self.underlying.is_none() || *self.moving.borrow() {
            return false;
        }
        if state.centre.is_none() && !self.from_underlying {
            return false; // the factory makes the first window from the strike
        }
        let Some(price) = self.underlying_price() else {
            return false;
        };
        if let Some(centre) = state.centre {
            if !self.auto_recenter || recenter_target(&state.listed, centre, price).is_none() {
                return false;
            }
        }
        if state
            .last_try
            .is_some_and(|last| now.saturating_duration_since(last) < RECENTER_COOLDOWN)
        {
            return false;
        }
        state.last_try = Some(now);
        self.moving.send_replace(true);
        true
    }

    /// The underlying's last price, when it is known and positive.
    fn underlying_price(&self) -> Option<Decimal> {
        let key = self.underlying.as_ref()?;
        let (fields, _) = self.snapshots.get_timed(key)?;
        let price = snapshot_price(&fields, "lp")?;
        (price > Decimal::ZERO).then_some(price)
    }

    /// Puts the chain's entry in the dispatch queue (rows wait for `on_update`).
    fn signal(&self) {
        let (Some(delivery), Some(me)) = (self.delivery.upgrade(), self.arc()) else {
            return;
        };
        delivery.signal_chain(me);
    }

    // ---- moves ----

    /// The end of an automatic move (or of one that never started).
    fn move_finished(&self) {
        self.moving.send_replace(false);
    }

    /// Makes the first window or an automatic recentre. From the receive path (`from_factory` false) nothing is
    /// returned: a refusal over the limit is logged at WARNING and the old window kept. From the factory a refusal is
    /// returned to the caller.
    fn automatic_move(&self, from_factory: bool) -> Result<(), Error> {
        let result = {
            let _op = lock(&self.op);
            let target = {
                let state = lock(&self.state);
                match (self.underlying_price(), state.closed, state.centre) {
                    (Some(price), false, None) => Some(price),
                    (Some(price), false, Some(centre)) if self.auto_recenter => {
                        recenter_target(&state.listed, centre, price)
                    }
                    _ => None,
                }
            };
            match target {
                Some(target) => self.move_to(target, None),
                None => Ok(()),
            }
        };
        self.move_finished();
        match result {
            Ok(()) => Ok(()),
            Err(error) if from_factory => Err(error),
            Err(error) if error.is_subscription_limit() => {
                ts_warn!(
                    T_STREAM,
                    SafeText::owned(format!(
                        "live option chain window not moved (old window kept): {error}"
                    ))
                );
                Ok(())
            }
            Err(error) => {
                // The chain or the stream closed meanwhile.
                ts_debug!(
                    T_STREAM,
                    SafeText::owned(format!("live option chain move skipped: {error}"))
                );
                Ok(())
            }
        }
    }

    /// Moves the window to the listed strike nearest `target` (`op` is held): acquire the new keys (over the limit this
    /// fails and changes nothing), commit, release the dropped keys. `fresh` is a contract list just read from the
    /// script master; `None` keeps the current one.
    fn move_to(&self, target: Decimal, fresh: Option<ChainSeries>) -> Result<(), Error> {
        let (all, listed) = match fresh {
            Some(series) => {
                let listed = listed_strikes(
                    &series
                        .contracts
                        .iter()
                        .map(|c| c.strike)
                        .collect::<Vec<_>>(),
                );
                (Arc::new(series.contracts), Arc::new(listed))
            }
            None => {
                let state = lock(&self.state);
                (Arc::clone(&state.series), Arc::clone(&state.listed))
            }
        };
        let pivot = nearest_index(&listed, target)
            .ok_or_else(|| Error::tradesmart("the series lists no strike"))?;
        let window = window_around(&listed, pivot, self.count);
        let (Some(&low), Some(&high), Some(&centre)) =
            (window.first(), window.last(), listed.get(pivot))
        else {
            return Err(Error::tradesmart("the series lists no strike"));
        };
        let picked: Vec<ChainContract> = all
            .iter()
            .filter(|c| c.strike >= low && c.strike <= high)
            .cloned()
            .collect();
        let mut by_key = HashMap::new();
        let mut keys: Vec<String> = Vec::new();
        for (i, contract) in picked.iter().enumerate() {
            let key = contract.key();
            if by_key.insert(key.clone(), i).is_none() {
                keys.push(key);
            }
        }
        if let Some(underlying) = &self.underlying {
            if !keys.contains(underlying) {
                keys.push(underlying.clone());
            }
        }
        let stream = self.stream()?;
        let engine = &stream.engine;
        let before: HashSet<String> = engine.held_by(self.id).into_iter().collect();
        let added: Vec<String> = keys
            .iter()
            .filter(|k| !before.contains(*k))
            .cloned()
            .collect();
        engine.chain_acquire(self.id, &added)?;
        let signal = {
            let mut state = lock(&self.state);
            if state.closed {
                // Whoever closed it releases what it holds.
                return Err(Error::tradesmart(CHAIN_CLOSED_MESSAGE));
            }
            state.series = all;
            state.listed = listed;
            state.centre = Some(centre);
            state.strikes = window;
            state.contracts = picked;
            state.by_key = by_key;
            let signal = !state.pending.is_empty() && !state.marker_waiting;
            state.marker_waiting |= signal;
            signal
        };
        if signal {
            self.signal(); // updates that came in before the commit
        }
        let kept: HashSet<&String> = keys.iter().collect();
        let dropped: Vec<String> = engine
            .held_by(self.id)
            .into_iter()
            .filter(|k| !kept.contains(k))
            .collect();
        if !dropped.is_empty() {
            engine.chain_release(self.id, &dropped);
            let mut state = lock(&self.state);
            for key in &dropped {
                state.fed.remove(key); // their feed has ended: no later instant comes
                state.pending.remove(key);
            }
        }
        Ok(())
    }

    // ---- close ----

    /// Closes the chain: no further `on_update`, its feed and its place in the stream given up. `true` the first time.
    fn stop(&self) -> bool {
        let first = {
            let mut state = lock(&self.state);
            let first = !state.closed;
            state.closed = true;
            state.pending.clear();
            first
        };
        self.stopped.send_replace(true);
        if first {
            if let Some(stream) = self.stream.upgrade() {
                stream.engine.chain_unregister(self.id);
                stream.delivery.chains.unregister(self.id);
            }
        }
        first
    }

    /// Closes the chain because the stream has ended: nothing is sent and no lock but the chain's own is taken (the
    /// stream's sink calls it with the engine's lock held).
    fn abandon(&self) {
        {
            let mut state = lock(&self.state);
            if !state.closed {
                state.abandoned = true;
            }
            state.closed = true;
            state.pending.clear();
        }
        self.stopped.send_replace(true);
    }

    // ---- reading ----

    /// The row of `contract` (the state is held) and whether the stream has values for it.
    fn row_of(&self, state: &ChainState, contract: &ChainContract) -> (ChainRow, bool) {
        let key = contract.key();
        let timed = self.snapshots.get_timed(&key);
        let seen = timed.is_some();
        let (fields, at) = timed.unwrap_or_default();
        let price = |k| snapshot_price(&fields, k);
        let volume = |k| snapshot_volume(&fields, k);
        let row = ChainRow {
            strike: contract.strike,
            option_type: contract.option_type.to_owned(),
            tradingsymbol: contract.trading_symbol.clone(),
            token: contract.token.clone(),
            last_price: price("lp"),
            open_interest: volume("oi"),
            volume: volume("v"),
            close: price("c"),
            bid: price("bp1"),
            ask: price("sp1"),
            previous_open_interest: volume("poi"),
            updated_at: at
                .filter(|_| state.fed.contains(&key))
                .map(|t| t.with_timezone(&IST)),
        };
        (row, seen)
    }

    /// The rows of the window keys whose updates wait (latest values, window order); they leave the set. A waiting key
    /// a move acquired but has not committed yet stays (the commit signals it). None once closed.
    pub(crate) fn take_pending(&self) -> Vec<ChainRow> {
        let mut state = lock(&self.state);
        state.marker_waiting = false;
        if state.closed {
            state.pending.clear();
            return Vec::new();
        }
        let mut rows = Vec::new();
        let waiting: Vec<ChainContract> = state
            .contracts
            .iter()
            .filter(|c| state.pending.contains(&c.key()))
            .cloned()
            .collect();
        for contract in waiting {
            state.pending.remove(&contract.key());
            rows.push(self.row_of(&state, &contract).0);
        }
        rows
    }

    /// After the client's handlers got a touchline message of `key`: the row to pass to `on_update`, or `None` when the
    /// chain is closed, has no `on_update` or lacks the key. A key a move acquired but has not committed yet waits like
    /// a chain-only update.
    pub(crate) fn notify_delivered(&self, key: &str) -> Option<ChainRow> {
        let mut state = lock(&self.state);
        if state.closed || self.on_update.is_none() {
            return None;
        }
        let Some(contract) = state
            .by_key
            .get(key)
            .and_then(|&i| state.contracts.get(i))
            .cloned()
        else {
            if state.fed.contains(key) && self.underlying.as_deref() != Some(key) {
                state.pending.insert(key.to_owned());
            }
            return None;
        };
        Some(self.row_of(&state, &contract).0)
    }
}

impl ChainFeed for ChainCore {
    /// Records a touchline message of `key` (the engine's lock is held): the underlying's may start an automatic move;
    /// an option's arrival is kept and, unless the dispatcher will notify the chain after the client's handlers, its
    /// update waits for the dispatcher (one queue entry per chain, however many keys wait).
    fn touchline(&self, key: &str, delivered: bool) {
        let inline = delivered && self.delivery.upgrade().is_some_and(|d| d.keeps_messages());
        let mut signal = false;
        let mut start_move = false;
        {
            let mut state = lock(&self.state);
            if state.closed {
                return;
            }
            if self.underlying.as_deref() == Some(key) {
                start_move = self.due_move_locked(&mut state, Instant::now());
            } else {
                state.fed.insert(key.to_owned());
                if self.on_update.is_some() && !inline {
                    state.pending.insert(key.to_owned());
                    signal = !state.marker_waiting;
                    state.marker_waiting = true;
                }
            }
        }
        if signal {
            self.signal();
        }
        if start_move {
            match (self.delivery.upgrade(), self.arc()) {
                (Some(delivery), Some(me)) => delivery.chains.launch(me),
                _ => self.move_finished(),
            }
        }
    }
}

// ---- the dispatcher's side ----

impl ChainCore {
    /// The chain's `on_update` with a handle, unless the chain is closed or has none (the dispatcher).
    pub(crate) fn update_call(self: &Arc<Self>) -> Option<(UpdateHandler, LiveOptionChain)> {
        let handler = self.on_update.clone()?;
        if self.is_closed() {
            return None;
        }
        Some((
            handler,
            LiveOptionChain {
                core: Arc::clone(self),
            },
        ))
    }

    /// The chain's own `Arc` (alive while any handle or the stream holds it).
    fn arc(&self) -> Option<Arc<Self>> {
        self.me.upgrade()
    }
}

/// Counts a running `on_update` of `core` until dropped (close waits for it, bounded).
pub(crate) struct Updating(Arc<ChainCore>);

impl Updating {
    pub(crate) fn new(core: &Arc<ChainCore>) -> Self {
        core.updating.send_modify(|n| *n += 1);
        Self(Arc::clone(core))
    }
}

impl Drop for Updating {
    fn drop(&mut self) {
        self.0.updating.send_modify(|n| *n = n.saturating_sub(1));
    }
}

// ---- the public handle ----

impl LiveOptionChain {
    /// The chain's exchange.
    pub fn exchange(&self) -> Exchange {
        self.core.exchange.clone()
    }

    /// The symbol as passed, trimmed.
    pub fn symbol(&self) -> &str {
        &self.core.symbol
    }

    /// The series' expiry date.
    pub fn expiry(&self) -> NaiveDate {
        self.core.expiry
    }

    /// The pivot of the window (the listed strike nearest to the centre), or `None` while there is no window yet.
    pub fn centre(&self) -> Option<Decimal> {
        lock(&self.core.state).centre
    }

    /// The window's strikes, ascending.
    pub fn strikes(&self) -> Vec<Decimal> {
        lock(&self.core.state).strikes.clone()
    }

    /// Whether the chain is closed.
    pub fn is_closed(&self) -> bool {
        self.core.is_closed()
    }

    /// The window's rows, by strike, then CE before PE: the stream's latest values of each contract and `updated_at`,
    /// the receive instant (IST) of its last touchline message while the chain held it.
    pub fn rows(&self) -> Vec<ChainRow> {
        let state = lock(&self.core.state);
        state
            .contracts
            .iter()
            .map(|c| self.core.row_of(&state, c).0)
            .collect()
    }

    /// The current values as an [`OptionChainSnapshot`]: the contracts with no values yet are named in `missing`
    /// (their trading symbol, else their token), `tradingsymbol` is the symbol passed and `fetched_at` the instant of
    /// the read (IST).
    pub fn snapshot(&self) -> OptionChainSnapshot {
        let state = lock(&self.core.state);
        let mut rows = Vec::new();
        let mut missing = Vec::new();
        for contract in &state.contracts {
            let (row, seen) = self.core.row_of(&state, contract);
            if seen {
                rows.push(row);
            } else if contract.trading_symbol.is_empty() {
                missing.push(contract.token.clone());
            } else {
                missing.push(contract.trading_symbol.clone());
            }
        }
        OptionChainSnapshot {
            exchange: self.core.code.clone(),
            tradingsymbol: self.core.symbol.clone(),
            fetched_at: utc_now().with_timezone(&IST),
            rows,
            missing,
        }
    }

    /// Reads the script master again for the chain's series (strikes listed since are used), then moves the window to
    /// `strike`: the new contracts are subscribed first, the dropped ones released after; contracts in both windows
    /// keep their values. No REST request is sent.
    ///
    /// # Errors
    ///
    /// `Error::RequestValidation` for a strike that is not a decimal, and when the chain's expiry is no longer listed
    /// (the chain unchanged); `Error::SubscriptionLimit` over 1000 subscriptions (the chain unchanged);
    /// `Error::TradeSmart` for a closed chain (also one closed meanwhile) or stream; a script-master download's error.
    pub async fn recenter(&self, strike: impl Into<Price>) -> Result<(), Error> {
        let core = &self.core;
        let closed = || Error::tradesmart(CHAIN_CLOSED_MESSAGE);
        if core.is_closed() {
            return Err(closed());
        }
        let target = strike_of(&strike.into())?;
        let stream = core.stream().map_err(|_| closed())?;
        let index = match stream.chain_index(&core.exchange).await {
            Ok(index) => index,
            Err(_) if core.is_closed() => return Err(closed()),
            Err(error) => return Err(error),
        };
        drop(stream);
        let fresh = series_contracts(
            &index,
            &core.code,
            &core.symbol,
            Some(core.expiry),
            utc_now(),
        )?;
        let _op = lock(&core.op);
        if core.is_closed() {
            return Err(closed());
        }
        core.move_to(target, Some(fresh))
    }

    /// Stops the chain (no further `on_update`, its feed unregistered, a started automatic move does nothing), waits up
    /// to 2 s for an `on_update` of this chain still running (not from inside one), then, after the window change in
    /// progress, releases every key it holds: a `u` goes out for those no one else holds. Idempotent; usable inside
    /// `on_update` and any other handler. A chain the stream closed releases nothing (the socket is closing).
    pub async fn close(&self) {
        let core = &self.core;
        core.stop();
        let on_dispatcher = core.delivery.upgrade().is_some_and(|d| d.on_dispatcher());
        if !on_dispatcher {
            let mut updating = core.updating.subscribe();
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, updating.wait_for(|n| *n == 0)).await;
        }
        let _op = lock(&core.op);
        if lock(&core.state).abandoned {
            return;
        }
        if let Some(stream) = core.stream.upgrade() {
            let held = stream.engine.held_by(core.id);
            if !held.is_empty() {
                stream.engine.chain_release(core.id, &held);
            }
        }
    }
}

impl fmt::Debug for LiveOptionChain {
    /// The exchange, symbol, expiry, centre and whether it is closed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiveOptionChain")
            .field("exchange", &self.core.code)
            .field("symbol", &self.core.symbol)
            .field("expiry", &self.core.expiry)
            .field("centre", &self.centre())
            .field("closed", &self.is_closed())
            .finish()
    }
}

/// A price of a snapshot; absent or unparsable is `None`.
fn snapshot_price(fields: &[(String, String)], key: &str) -> Option<Decimal> {
    let (_, text) = fields.iter().find(|(k, _)| k == key)?;
    field_stream_price(FieldValue::Str(text)).ok().flatten()
}

/// A volume or open interest of a snapshot; absent or unparsable is `None`.
fn snapshot_volume(fields: &[(String, String)], key: &str) -> Option<Decimal> {
    let (_, text) = fields.iter().find(|(k, _)| k == key)?;
    field_volume(FieldValue::Str(text)).ok().flatten()
}
