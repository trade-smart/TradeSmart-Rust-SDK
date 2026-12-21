//! [`OfflineBroker`]: the public face of the offline broker. It owns the state, the loopback HTTP server and a private
//! folder, and builds real clients wired to them.

use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_util::future::{Either, select};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response};
use hyper_util::rt::TokioIo;
use rust_decimal::Decimal;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

use super::drills::Drill;
use super::instrument::Instrument;
use super::invalid_input;
use super::memory::MemoryRest;
use super::replies::{CANDLE_FIELDS, EXCHANGES, QUOTE_FIELDS, payload_object, string};
use super::rest::{Action, REST_PATH, Reply, ZIP_SUFFIX, handle, random_hex, script_master};
use super::state::{OfflineOrder, OfflineRequest, PlaceMode, State};
use super::ws::{Kind, WS_PATH, classify, serve_stream};
use crate::auth::AccessToken;
use crate::client::{AsyncTradeSmart, ClientOptions, utc_now};
use crate::config::ClientConfig;
use crate::core::json::parse_json;
use crate::env::ProcessEnv;
use crate::error::Error;
use crate::payload::Payload;
use crate::raw::RawValue;
use crate::secret::Secret;
use crate::stream::WeakStream;

/// Synthetic app credentials, so `login_url` and `generate_session` work against the broker.
const APP_KEY: &str = "offline-app-key";
const SECRET_KEY: &str = "offline-secret-key";
/// The smallest back-off: retries and reconnects keep their production count but never wait.
const NO_WAIT: Duration = Duration::from_millis(1);
/// How often the clients' streams send a heartbeat (a silence is found after twice as long).
const HEARTBEAT: Duration = Duration::from_millis(500);
/// How long the synthetic login of the broker's clients stays valid.
const LOGIN_LIFETIME: chrono::Duration = chrono::Duration::hours(24);
/// The largest request body the broker reads.
const MAX_BODY: usize = 1 << 20;
/// The longest a held request ([`Drill::TimeoutAfterSend`]) waits for its client to give up before the broker resets
/// it; closing the broker ends it at once.
const HOLD_LIMIT: Duration = Duration::from_secs(120);

/// An offline TradeSmart server for testing strategy code with the SDK's real clients (contract §16).
///
/// [`start`](Self::start) it inside a tokio runtime (with the time driver), build clients with
/// [`client`](Self::client) or [`memory_client`](Self::memory_client) and streams with [`stream`](Self::stream),
/// drive the orders and the market ([`tick`](Self::tick)), then [`close`](Self::close) it: `close` stops the streams it
/// built, then its server, then removes its private folder, within 5 s. Dropping it without `close` does the same in
/// the background, never waiting. One loopback port serves the REST calls, the stream connections and the script
/// master; the server listens on `127.0.0.1` only and accepts any token; nothing leaves the machine.
///
/// It is `Send` and `Sync`: share it between tasks behind an `Arc` or a reference. Two brokers never share an order,
/// a port or a folder.
///
/// What it does not model: no market (it never fills, prices or rejects by itself), no margin, RMS or funds checks,
/// and none of the SDK's client-side validation is repeated. `PlaceMultiOrder`, `GetOrderMargin`, the iceberg orders
/// and every other endpoint without a route answer `Not_Ok` "... does not model `<endpoint>`; set a reply ..." until
/// [`set_reply`](Self::set_reply) gives one. OCO alerts are never triggered. Every stream stays open,
/// where TradeSmart closes the older stream of a login.
pub struct OfflineBroker {
    pub(super) state: Arc<State>,
    address: SocketAddr,
    pub(super) folder: PathBuf,
    /// The synthetic token of the clients it builds (broker-local; the server accepts any token).
    token: String,
    pub(super) stop: watch::Sender<bool>,
    pub(super) server: Mutex<Option<JoinHandle<()>>>,
    /// The streams [`stream`](Self::stream) built and the closed flag of the broker, under one lock (a stream is
    /// never added after `close` took the list). Weak: the broker never keeps a dropped stream alive.
    pub(super) streams: Mutex<Vec<WeakStream>>,
    /// The runtime the broker was started on: its server runs there, and `Drop` closes the broker's streams there,
    /// also when it runs outside any runtime.
    pub(super) runtime: tokio::runtime::Handle,
    /// The completion signal of the clean-up task (`true` once it has finished), set when the first `close()` or `Drop`
    /// spawned it: every `close()` awaits it, so a `close()` whose future was dropped half-way interrupts nothing.
    pub(super) cleanup: Mutex<Option<watch::Receiver<bool>>>,
}

impl fmt::Debug for OfflineBroker {
    /// The account and the address, never the token.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OfflineBroker")
            .field("client_id", &self.state.client_id)
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

impl OfflineBroker {
    /// Starts a broker for the account `client_id` (`None`: `OFFLINE01`) on `127.0.0.1` (a free port), with a new
    /// private folder for the script master.
    ///
    /// # Errors
    ///
    /// The contract's `ValueError` for a client id that is empty or holds white space; `Error::Configuration` when the
    /// folder or the port cannot be had, or outside a tokio runtime.
    pub async fn start(client_id: Option<&str>) -> Result<Self, Error> {
        let client_id = client_id.unwrap_or("OFFLINE01");
        if client_id.is_empty() || client_id.chars().any(char::is_whitespace) {
            return Err(invalid_input(
                "the client id must not be empty or hold white space",
            ));
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return Err(Error::configuration(
                "the offline broker must be started inside a tokio runtime",
            ));
        };
        let folder = private_folder()?;
        let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await {
            Ok(l) => l,
            Err(_) => {
                remove_folder(&folder);
                return Err(Error::configuration(
                    "the offline broker could not listen on 127.0.0.1",
                ));
            }
        };
        let address = listener.local_addr().map_err(|_| {
            remove_folder(&folder);
            Error::configuration("the offline broker could not read its address")
        })?;
        let state = Arc::new(State::new(client_id, utc_now()));
        let (stop, stopped) = watch::channel(false);
        let server = runtime.spawn(serve(listener, Arc::clone(&state), stopped));
        Ok(Self {
            state,
            address,
            folder,
            token: format!("offline-token-{}", random_hex(16)),
            stop,
            server: Mutex::new(Some(server)),
            streams: Mutex::new(Vec::new()),
            runtime,
            cleanup: Mutex::new(None),
        })
    }

    /// The address the server listens on (`127.0.0.1` and its port).
    #[cfg(test)]
    pub(crate) fn address(&self) -> SocketAddr {
        self.address
    }

    /// A fresh configuration pointing at the broker: its REST, login, script-master and stream URLs, its private
    /// script-master folder, a back-off of 1 ms (reads keep their retry count but never wait) and a 0.5 s stream
    /// heartbeat. Change it (for example `max_retries = 0` to see a read drill's error at once, or a short
    /// `read_timeout` for [`Drill::TimeoutAfterSend`]) and build a client from [`client_options`](Self::client_options)
    /// with it; keep the URLs.
    pub fn config(&self) -> ClientConfig {
        let root = format!("http://{}", self.address);
        ClientConfig {
            base_url: format!("{root}{REST_PATH}"),
            authorize_url: format!("{root}/authorize"),
            ws_url: format!("ws://{}{WS_PATH}", self.address),
            script_master_base_url: root,
            instruments_dir: Some(self.folder.clone()),
            backoff_base: NO_WAIT,
            backoff_cap: NO_WAIT,
            reconnect_backoff_base: NO_WAIT,
            reconnect_backoff_cap: NO_WAIT,
            heartbeat_interval: HEARTBEAT,
            ..ClientConfig::default()
        }
    }

    /// The options of a client of the broker: [`config`](Self::config), synthetic app keys (so `login_url` and
    /// `generate_session` work) and a synthetic login issued now and valid for 24 hours, so a test run never meets the
    /// 06:00 IST expiry. Build any client form from them, async or blocking:
    ///
    /// ```
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), tradesmart::Error> {
    /// use tradesmart::AsyncTradeSmart;
    /// use tradesmart::testing::OfflineBroker;
    ///
    /// let broker = OfflineBroker::start(None).await?;
    /// let mut config = broker.config();
    /// config.max_retries = 0;
    /// let client = AsyncTradeSmart::new(broker.client_id(), broker.client_options().config(config))?;
    /// # let _ = client;
    /// # broker.close().await;
    /// # Ok(())
    /// # }
    /// ```
    pub fn client_options(&self) -> ClientOptions {
        let issued = utc_now();
        let expires = (issued + LOGIN_LIFETIME).fixed_offset();
        let token = AccessToken::until(Secret::new(self.token.as_str()), issued, expires);
        ClientOptions::default()
            .token(token)
            .app_key(APP_KEY)
            .secret_key(Secret::new(SECRET_KEY))
            .config(self.config())
    }

    /// A real client of the broker over loopback, built from [`client_options`](Self::client_options).
    ///
    /// # Errors
    ///
    /// The contract's `ValueError` once the broker is closed.
    pub fn client(&self) -> Result<AsyncTradeSmart, Error> {
        self.check_open()?;
        AsyncTradeSmart::new(self.client_id(), self.client_options())
    }

    /// A real client answered from the same state in memory, with no socket for its REST calls. Only those calls are in
    /// memory: a stream built from it still connects to the broker's loopback port.
    /// A [`Drill::ConnectError`] sends nothing here, and a [`Drill::TimeoutAfterSend`] times out at once.
    ///
    /// # Errors
    ///
    /// The contract's `ValueError` once the broker is closed.
    pub fn memory_client(&self) -> Result<AsyncTradeSmart, Error> {
        self.check_open()?;
        AsyncTradeSmart::with_deps(
            self.client_id(),
            self.client_options(),
            Arc::new(MemoryRest::new(Arc::clone(&self.state))),
            Arc::new(ProcessEnv),
        )
    }

    /// The client id of the offline account (`OFFLINE01` unless given).
    pub fn client_id(&self) -> &str {
        &self.state.client_id
    }

    pub(super) fn check_open(&self) -> Result<(), Error> {
        if self.state.closed.load(Ordering::SeqCst) {
            return Err(invalid_input(
                "the offline broker is closed; start a new one",
            ));
        }
        Ok(())
    }

    // ----- state set by the test -----

    /// Adds an instrument, or replaces the one with the same exchange and token; search, chains, quotes, security
    /// info and the script master serve it. The private folder's saved script master of its exchange is removed, so
    /// the next read downloads the new list.
    ///
    /// # Errors
    ///
    /// The contract's `ValueError` for an instrument without an exchange, token or symbol, a lot size of 0 or a tick
    /// size that is not above 0 (nothing changes). `Error::Configuration` when the saved script master exists and
    /// cannot be removed (the instrument is added).
    pub fn add_instrument(&self, instrument: Instrument) -> Result<(), Error> {
        let row = instrument.row().map_err(invalid_input)?;
        let key = instrument.key();
        let exchange = key.0.clone();
        {
            let mut book = self.state.lock();
            match book.instruments.iter_mut().find(|(k, _)| *k == key) {
                Some(slot) => slot.1 = row,
                None => book.instruments.push((key, row)),
            }
        }
        self.forget_script_master(&exchange)
    }

    /// Removes the saved script master of `exchange` (and its check stamp) from the private folder: the SDK reuses a
    /// file saved since the last daily refresh without asking the server, and every client of the broker shares the
    /// folder.
    fn forget_script_master(&self, exchange: &str) -> Result<(), Error> {
        if !EXCHANGES.contains(&exchange) {
            return Ok(()); // no script master is served for it
        }
        let saved = self.folder.join(format!("{exchange}_symbols.txt"));
        let stamp = self.folder.join(format!("{exchange}_symbols.txt.checked"));
        for path in [saved, stamp] {
            match std::fs::remove_file(&path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    return Err(Error::configuration(
                        "the offline broker could not remove its saved script master",
                    ));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Sets quote fields of an instrument (`GetQuotes`): the friendly names `last_price`, `open`, `high`, `low`,
    /// `close`, `volume`, `oi`, `change_percent`, `bid`, `ask`, `bid_qty` and `ask_qty`, or the API's wire keys.
    /// Fields never set are 0; a quote never set is "no data".
    ///
    /// # Errors
    ///
    /// The contract's `ValueError` for an unknown name or a value that must be a number and is not (nothing changes).
    pub fn set_quote(
        &self,
        exchange: &str,
        token: &str,
        fields: &[(&str, &str)],
    ) -> Result<(), Error> {
        let wire = QUOTE_FIELDS.check(fields).map_err(|m| invalid_input(&m))?;
        self.state.lock().merge_quote(exchange, token, &wire);
        Ok(())
    }

    /// Sets the candles `historical_data` (`TPSeries`) and `daily_history` (`EODChartData`) serve for an instrument,
    /// each a list of `(field, value)` pairs: the friendly names `open`, `high`, `low`, `close`, `volume`, `oi` and
    /// `vwap`, or the wire keys, and `time`. A `time` given as an RFC 3339 date-time with an offset
    /// (`2026-12-01T09:15:00+05:30`) is that instant, `YYYY-MM-DD` is that day (00:00 IST for an intraday candle);
    /// other text is sent as it is, with `ssboe` 0 unless given. Replies are newest first and filtered to the
    /// requested range; candles without a time are kept, last.
    ///
    /// # Errors
    ///
    /// The contract's `ValueError` for an unknown field or a value that is not a number (nothing changes).
    pub fn set_candles(
        &self,
        exchange: &str,
        token: &str,
        candles: Vec<Vec<(String, String)>>,
    ) -> Result<(), Error> {
        for candle in &candles {
            let fields: Vec<(&str, &str)> = candle
                .iter()
                .filter(|(k, _)| k != "time")
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            CANDLE_FIELDS
                .check(&fields)
                .map_err(|m| invalid_input(&m))?;
        }
        self.state
            .lock()
            .candles
            .insert((exchange.to_owned(), token.to_owned()), candles);
        Ok(())
    }

    /// Sets `Limits` fields (wire keys, such as `("cash", "100000")`); the others are 0.
    ///
    /// # Errors
    ///
    /// None today; the `Result` leaves room for checks.
    pub fn set_funds(&self, fields: &[(&str, &str)]) -> Result<(), Error> {
        let mut book = self.state.lock();
        for (key, value) in fields {
            book.funds.insert((*key).to_owned(), string(*value));
        }
        Ok(())
    }

    /// Sets `UserDetails` fields (wire keys, such as `("uname", "...")`).
    ///
    /// # Errors
    ///
    /// None today; the `Result` leaves room for checks.
    pub fn set_user(&self, fields: &[(&str, &str)]) -> Result<(), Error> {
        let mut book = self.state.lock();
        for (key, value) in fields {
            book.user.insert((*key).to_owned(), string(*value));
        }
        Ok(())
    }

    /// Sets the `Holdings` records (wire keys; `exch_tsym` a list of objects with `exch`, `tsym` and `token`).
    ///
    /// # Errors
    ///
    /// The contract's `ValueError` for a value that cannot be written (an invalid [`Price`](crate::Price)).
    pub fn set_holdings(&self, rows: Vec<Payload>) -> Result<(), Error> {
        let holdings = rows
            .iter()
            .map(payload_object)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|m| invalid_input(&m))?;
        self.state.lock().holdings = holdings;
        Ok(())
    }

    /// Sets the starting positions (wire keys; at least `exch`, `tsym` and `prd`, a product name such as `MIS` or
    /// the API's code). A row with only `netqty` and `netavgprc` is carried forward as a buy or a sell. Quantities
    /// may be whole-number text (`10.0`).
    ///
    /// # Errors
    ///
    /// The contract's `ValueError` for an unknown product, a quantity that is not a whole number or an amount that
    /// is not a number (nothing changes).
    pub fn set_positions(&self, rows: Vec<Payload>) -> Result<(), Error> {
        let given = rows
            .iter()
            .map(payload_object)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|m| invalid_input(&m))?;
        let mut book = self.state.lock();
        let positions = book.position_rows(given).map_err(|m| invalid_input(&m))?;
        book.positions = positions;
        Ok(())
    }

    /// Answers every later call of `endpoint` with `body`, a JSON object or array (HTTP 200): for an endpoint the
    /// broker does not model (`PlaceMultiOrder`, `GetOrderMargin`, the iceberg orders, ...) or to override one.
    ///
    /// # Errors
    ///
    /// The contract's `ValueError` for a blank endpoint or a body that is not a JSON object or array.
    pub fn set_reply(&self, endpoint: &str, body: &str) -> Result<(), Error> {
        if endpoint.trim().is_empty() {
            return Err(invalid_input("the endpoint must not be empty"));
        }
        match parse_json(body.as_bytes()) {
            Ok(RawValue::Object(_) | RawValue::Array(_)) => {}
            _ => return Err(invalid_input("the reply must be a JSON object or array")),
        }
        self.state
            .lock()
            .replies
            .insert(endpoint.to_owned(), body.as_bytes().to_vec());
        Ok(())
    }

    // ----- orders, driven by the test -----

    /// Moves a `PENDING` order to `OPEN` (`TRIGGER_PENDING` for a stop order).
    ///
    /// # Errors
    ///
    /// The contract's `ValueError` for an unknown order or one in another state.
    pub fn accept(&self, order_id: &str) -> Result<(), Error> {
        let now = utc_now();
        self.state
            .lock()
            .accept(order_id, now)
            .map_err(|m| invalid_input(&m))
    }

    /// Rejects an open order (`PENDING`, `OPEN` or `TRIGGER_PENDING`) with `message` as the reason.
    ///
    /// # Errors
    ///
    /// The contract's `ValueError` for an unknown order or one that is not open.
    pub fn reject(&self, order_id: &str, message: &str) -> Result<(), Error> {
        let now = utc_now();
        self.state
            .lock()
            .reject(order_id, message, now)
            .map_err(|m| invalid_input(&m))
    }

    /// Fills `quantity` (`None`: all that is still open) of an `OPEN` or `TRIGGER_PENDING` order at `price`; partial
    /// fills accumulate and the order is `COMPLETE` once filled. Each fill adds a trade-book row and updates the
    /// position's net quantity and average (no funds change).
    ///
    /// # Errors
    ///
    /// The contract's `ValueError` for an unknown order, one in another state, or a quantity of 0 or more than is
    /// open (nothing changes).
    pub fn fill(&self, order_id: &str, price: Decimal, quantity: Option<u64>) -> Result<(), Error> {
        let now = utc_now();
        self.state
            .lock()
            .fill(order_id, price, quantity, now)
            .map_err(|m| invalid_input(&m))
    }

    /// Cancels an open order, as the exchange would.
    ///
    /// # Errors
    ///
    /// The contract's `ValueError` for an unknown order or one that is not open.
    pub fn cancel(&self, order_id: &str) -> Result<(), Error> {
        let now = utc_now();
        self.state
            .lock()
            .cancel(order_id, now)
            .map_err(|m| invalid_input(&m))
    }

    /// Moves a `TRIGGER_PENDING` order to `OPEN`.
    ///
    /// # Errors
    ///
    /// The contract's `ValueError` for an unknown order or one in another state.
    pub fn trigger(&self, order_id: &str) -> Result<(), Error> {
        let now = utc_now();
        self.state
            .lock()
            .trigger(order_id, now)
            .map_err(|m| invalid_input(&m))
    }

    /// Fires a pending GTT: its order is placed as a new order would be (as the place mode says, with `add_ord_id` =
    /// `alert_id`) and the GTT moves to `triggered_gtts()`. Returns the new order id. A GTT never fires by itself.
    ///
    /// # Errors
    ///
    /// The contract's `ValueError` for an alert id that is not pending, and for an OCO: OCO alerts are never
    /// triggered by the offline broker, since no fired OCO has been observed.
    pub fn trigger_gtt(&self, alert_id: &str) -> Result<String, Error> {
        let now = utc_now();
        self.state
            .lock()
            .trigger_gtt(alert_id, now)
            .map_err(|m| invalid_input(&m))
    }

    /// Arms `drill` for the next call of `endpoint` (such as `PlaceOrder`); drills queue up per endpoint and each
    /// fires once.
    ///
    /// # Errors
    ///
    /// The contract's `ValueError` for a blank endpoint or a [`Drill::ServerError`] status outside 500 to 599.
    pub fn fail_next(&self, endpoint: &str, drill: Drill) -> Result<(), Error> {
        if endpoint.trim().is_empty() {
            return Err(invalid_input("the endpoint must not be empty"));
        }
        if let Drill::ServerError { status, .. } = drill {
            if !(500..=599).contains(&status) {
                return Err(invalid_input(
                    "a server error drill needs a status from 500 to 599",
                ));
            }
        }
        self.state
            .lock()
            .drills
            .entry(endpoint.to_owned())
            .or_default()
            .push_back(drill);
        Ok(())
    }

    // ----- read access and settings -----

    /// The orders the strategy sent, oldest first (copies).
    pub fn orders(&self) -> Vec<OfflineOrder> {
        self.state.lock().orders.clone()
    }

    /// Every REST call received, oldest first, secrets masked (`***`). Calls made at the same time are listed in the
    /// order they arrived.
    pub fn requests(&self) -> Vec<OfflineRequest> {
        self.state.lock().requests.clone()
    }

    /// How a new order is booked.
    pub fn default_place(&self) -> PlaceMode {
        self.state.lock().default_place
    }

    /// Sets how a new order is booked: [`PlaceMode::Open`] (the default), [`PlaceMode::Pending`] or
    /// [`PlaceMode::Reject`].
    pub fn set_default_place(&self, mode: PlaceMode) {
        self.state.lock().default_place = mode;
    }

    /// The reason given to the orders [`PlaceMode::Reject`] rejects.
    pub fn default_reject_message(&self) -> String {
        self.state.lock().default_reject_message.clone()
    }

    /// Sets the reason given to the orders [`PlaceMode::Reject`] rejects.
    ///
    /// # Errors
    ///
    /// The contract's `ValueError` for a blank message.
    pub fn set_default_reject_message(&self, message: &str) -> Result<(), Error> {
        if message.trim().is_empty() {
            return Err(invalid_input("the reject message must not be blank"));
        }
        self.state.lock().default_reject_message = message.to_owned();
        Ok(())
    }
}

// ----- the private folder -----

/// A new, empty folder `tradesmart-offline-<random>` in the system's temporary folder (owner-only on Unix).
fn private_folder() -> Result<PathBuf, Error> {
    let base = std::env::temp_dir();
    for _ in 0..8 {
        let path = base.join(format!("tradesmart-offline-{}", random_hex(8)));
        // Owner-only on Unix; on Windows the temporary folder is already the user's own.
        #[cfg(unix)]
        let builder = {
            let mut builder = std::fs::DirBuilder::new();
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder
        };
        #[cfg(not(unix))]
        let builder = std::fs::DirBuilder::new();
        match builder.create(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => break,
        }
    }
    Err(Error::configuration(
        "the offline broker could not create its private folder",
    ))
}

/// Removes the private folder; a failure leaves it (best effort).
pub(super) fn remove_folder(path: &std::path::Path) {
    let _ = std::fs::remove_dir_all(path);
}

// ----- the loopback server -----

/// Accepts connections until `stopped` turns true (or the broker is gone), then ends every connection.
async fn serve(listener: TcpListener, state: Arc<State>, stopped: watch::Receiver<bool>) {
    let mut connections = JoinSet::new();
    loop {
        // Forget the connections that have ended.
        while connections.try_join_next().is_some() {}
        let accepted = {
            let mut watch = stopped.clone();
            let stop = pin!(watch.wait_for(|stop| *stop));
            let accept = pin!(listener.accept());
            match select(accept, stop).await {
                Either::Left((accepted, _)) => Some(accepted.map(|(stream, _)| stream)),
                // Stopped, or the broker is gone.
                Either::Right(_) => None,
            }
        };
        match accepted {
            None => break,
            Some(Ok(stream)) => {
                connections.spawn(connection(stream, Arc::clone(&state), stopped.clone()));
            }
            // A failed accept (such as too many open files): try again shortly.
            Some(Err(_)) => tokio::time::sleep(NO_WAIT).await,
        }
    }
    connections.shutdown().await;
}

/// The connection's stream; when `cut` is set, dropping it resets the connection (`SO_LINGER` 0) instead of closing it
/// gracefully, so the client sees a reset and no answer.
struct CutIo {
    stream: TcpStream,
    cut: Arc<AtomicBool>,
}

impl Drop for CutIo {
    fn drop(&mut self) {
        if self.cut.load(Ordering::SeqCst) {
            let _ = self.stream.set_zero_linger();
        }
    }
}

impl AsyncRead for CutIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for CutIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// The service's refusal to answer: hyper ends the connection, and its [`CutIo`] resets it.
#[derive(Debug)]
struct Cut;

impl fmt::Display for Cut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the offline broker reset the connection")
    }
}

impl std::error::Error for Cut {}

/// Serves one connection until the client closes it or the broker stops: a stream connection (WebSocket), or
/// HTTP/1.1 with keep-alive.
async fn connection(stream: TcpStream, state: Arc<State>, stopped: watch::Receiver<bool>) {
    let _ = stream.set_nodelay(true);
    match classify(&stream).await {
        Some(Kind::Stream) => {
            serve_stream(stream, state).await;
            return;
        }
        Some(Kind::Http) => {}
        // The request head did not arrive in time: the connection is dropped.
        None => return,
    }
    let cut = Arc::new(AtomicBool::new(false));
    let io = TokioIo::new(CutIo {
        stream,
        cut: Arc::clone(&cut),
    });
    let service = service_fn(move |req| {
        let (state, cut, stopped) = (Arc::clone(&state), Arc::clone(&cut), stopped.clone());
        async move { route(req, &state, &cut, stopped).await }
    });
    // A connection that fails or is cut simply ends.
    let _ = http1::Builder::new().serve_connection(io, service).await;
}

/// Answers one HTTP request: a REST call, a script master, or 404. (Stream connections never reach here.)
async fn route(
    req: Request<Incoming>,
    state: &State,
    cut: &AtomicBool,
    mut stopped: watch::Receiver<bool>,
) -> Result<Response<Full<Bytes>>, Cut> {
    if req.method() == Method::GET {
        let code = req
            .uri()
            .path()
            .strip_prefix('/')
            .and_then(|p| p.strip_suffix(ZIP_SUFFIX));
        return Ok(http_response(match code {
            Some(code) => script_master(state, code),
            None => Reply::plain(404, "Not Found"),
        }));
    }
    let endpoint = (req.method() == Method::POST)
        .then(|| req.uri().path().strip_prefix(REST_PATH)?.strip_prefix('/'))
        .flatten()
        .map(str::to_owned);
    let Some(endpoint) = endpoint else {
        return Ok(http_response(Reply::plain(404, "Not Found")));
    };
    // Before the body is read: nothing is recorded or applied.
    if state.lock().take_connect_error(&endpoint) {
        cut.store(true, Ordering::SeqCst);
        return Err(Cut);
    }
    let Ok(body) = Limited::new(req.into_body(), MAX_BODY).collect().await else {
        cut.store(true, Ordering::SeqCst);
        return Err(Cut);
    };
    let reply = handle(state, &endpoint, &body.to_bytes(), utc_now());
    match reply.action {
        Action::Answer => Ok(http_response(reply)),
        Action::Hold => {
            // The client's read timeout ends its request; closing the broker ends the wait too.
            let _ = tokio::time::timeout(HOLD_LIMIT, stopped.wait_for(|stop| *stop)).await;
            cut.store(true, Ordering::SeqCst);
            Err(Cut)
        }
        Action::Cut => {
            cut.store(true, Ordering::SeqCst);
            Err(Cut)
        }
    }
}

/// A reply as an HTTP response.
fn http_response(reply: Reply) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(reply.body)));
    *response.status_mut() =
        http::StatusCode::from_u16(reply.status).unwrap_or(http::StatusCode::INTERNAL_SERVER_ERROR);
    let headers = response.headers_mut();
    headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static(reply.content_type),
    );
    if let Some(after) = reply
        .retry_after
        .and_then(|a| http::HeaderValue::from_str(&a).ok())
    {
        headers.insert(http::header::RETRY_AFTER, after);
    }
    response
}
