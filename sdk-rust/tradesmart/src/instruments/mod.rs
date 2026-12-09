//! The script master (contract §8): every instrument of an exchange, from the file TradeSmart publishes
//! as `{script_master_base_url}/{EXCH}_symbols.txt.zip`. The download ([`download`]) is a `GET` on a fresh connection,
//! never retried and never redirected; the file is saved atomically as `<EXCH>_symbols.txt` in the cache folder
//! ([`cache_dir`]), stamped with the server's `Last-Modified`, and reused while it is fresh ([`freshness`]). The parse
//! ([`parse`]) and every file operation run on tokio's blocking pool, so a runtime thread is never held; the
//! parsed-row cache ([`rows`]) serves the sliced orders, the live option chain and `instruments()`.
//!
//! One download at a time per target file and client: calls of one client that find a file stale at the same time
//! share one download (the second waits, then finds the file fresh). `close()` ends a download in flight (its own
//! connection is dropped) and every call waiting for one, with the closed-client error; a call that gets the gate
//! after `close()` sends nothing. No save starts after `close()`; a save already under way is abandoned if the close
//! comes before its final rename (the saved copy is unchanged), else it finishes.

pub(crate) mod cache_dir;
pub(crate) mod download;
pub(crate) mod freshness;
pub(crate) mod parse;
pub(crate) mod rows;

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use chrono::{DateTime, Utc};
use futures_util::future::{Either, select};
use http::{HeaderMap, HeaderValue};
use tokio::sync::watch;

pub use parse::InstrumentRow;

use crate::client::{AsyncTradeSmart, utc_now};
use crate::error::Error;
use crate::log::{SafeText, ts_debug};
use crate::models::Exchange;
use crate::net::connect::TcpTlsConnect;
use crate::net::failure::CLOSED_MESSAGE;
use crate::net::proxy::ProxySettings;
use cache_dir::script_master_target;
use download::{
    Answer, Fetch, Fetched, MAX_UNPACKED_BYTES, NetFetch, Notes, finish, keep_cached, too_large,
};
use freshness::{Freshness, freshness_decision};
use parse::{ENDPOINT, LoadError, vanished};
use rows::{IndexRef, RowCache};

/// The optional settings of [`AsyncTradeSmart::instruments`]. It has none yet; pass `InstrumentsOptions::default()`.
/// It exists so that options can be added later without changing the method's signature.
#[non_exhaustive]
#[derive(Debug, Clone, Default)]
pub struct InstrumentsOptions {}

/// The optional settings of [`AsyncTradeSmart::download_instruments`].
#[non_exhaustive]
#[derive(Debug, Clone, Default)]
pub struct DownloadInstrumentsOptions {
    /// The folder of the file. `None` (the default) means [`ClientConfig::instruments_dir`], else the user cache
    /// folder (`%LOCALAPPDATA%\tradesmart\Cache` on Windows, `$XDG_CACHE_HOME/tradesmart` or `~/.cache/tradesmart` on
    /// Linux and macOS). A leading `~` is the home folder; a relative folder is taken from the current folder.
    ///
    /// [`ClientConfig::instruments_dir`]: crate::ClientConfig::instruments_dir
    pub dest_dir: Option<PathBuf>,
    /// Download the file even when the saved one is fresh.
    pub force: bool,
}

impl DownloadInstrumentsOptions {
    /// Sets [`DownloadInstrumentsOptions::dest_dir`].
    #[must_use]
    pub fn dest_dir(mut self, dest_dir: impl Into<PathBuf>) -> Self {
        self.dest_dir = Some(dest_dir.into());
        self
    }

    /// Sets [`DownloadInstrumentsOptions::force`].
    #[must_use]
    pub fn force(mut self, force: bool) -> Self {
        self.force = force;
        self
    }
}

/// The clock of the freshness rules and the sidecar stamp (tests pin it).
pub(crate) type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// The script master of one client: the download gates, the parsed-row cache and the download path.
pub(crate) struct ScriptMaster {
    /// One gate per target file: one download at a time.
    gates: Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
    /// Shared with the save on the blocking pool, which drops the exchange's rows itself.
    rows: Arc<RowCache>,
    /// The download; built on first use from the client's configuration and environment (tests set their own).
    fetch: OnceLock<Arc<dyn Fetch>>,
    /// The clock; the system clock when unset.
    clock: OnceLock<Clock>,
    /// The unpack limit (tests lower it).
    unpack_limit: AtomicU64,
    /// `true` once the client is closed: a download in flight or a call waiting on a gate ends then.
    closed: watch::Sender<bool>,
    /// Test seam: the next save on the blocking pool waits for this hold's release.
    #[cfg(test)]
    save_hold: Mutex<Option<SaveHold>>,
}

/// Test seam: a save on the blocking pool sends `reached`, waits for `release`, then sends `done` once its work there
/// (the save and the drop of the cached rows) is over.
#[cfg(test)]
pub(crate) struct SaveHold {
    pub(crate) reached: std::sync::mpsc::Sender<()>,
    pub(crate) release: std::sync::mpsc::Receiver<()>,
    pub(crate) done: std::sync::mpsc::Sender<()>,
}

impl Default for ScriptMaster {
    fn default() -> Self {
        Self {
            gates: Mutex::new(HashMap::new()),
            rows: Arc::new(RowCache::new()),
            fetch: OnceLock::new(),
            clock: OnceLock::new(),
            unpack_limit: AtomicU64::new(MAX_UNPACKED_BYTES),
            closed: watch::channel(false).0,
            #[cfg(test)]
            save_hold: Mutex::new(None),
        }
    }
}

/// Runs the blocking `f` on tokio's blocking pool and waits for it.
///
/// # Errors
///
/// `Error::Configuration` outside a tokio runtime; `Error::TradeSmart` when the work panicked (a bug in the SDK) or
/// did not finish (the runtime is shutting down).
pub(crate) async fn blocking<R, F>(f: F) -> Result<R, Error>
where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
{
    let handle = tokio::runtime::Handle::try_current().map_err(|_| {
        Error::configuration(&format!(
            "{ENDPOINT}: no tokio runtime to run on; call it inside a tokio runtime or use the blocking client"
        ))
    })?;
    handle.spawn_blocking(f).await.map_err(|e| {
        if e.is_panic() {
            Error::tradesmart(&format!(
                "{ENDPOINT}: the file work panicked; this is a bug in the SDK, please report it"
            ))
        } else {
            Error::tradesmart(&format!(
                "{ENDPOINT}: the file work did not finish (the tokio runtime is shutting down)"
            ))
        }
    })
}

/// Logs at DEBUG that the saved file of the exchange `code` is current, so nothing is downloaded (the message is
/// built only when a subscriber takes it).
fn log_current(code: &str) {
    ts_debug!(
        T_INSTRUMENTS,
        SafeText::owned(format!(
            "script master {code}_symbols.txt is current; nothing downloaded"
        ))
    );
}

/// The wire code of a known exchange, else the `RequestValidationError` of field `exch` (nothing is sent).
fn exchange_code(exchange: &Exchange) -> Result<&str, Error> {
    if exchange.is_known() {
        Ok(exchange.as_str())
    } else {
        Err(Error::validation("exch", "enum", "unknown exchange"))
    }
}

impl ScriptMaster {
    /// Answers downloads with `fetch` instead of HTTP (only before the first download).
    #[cfg(test)]
    pub(crate) fn set_fetch(&self, fetch: Arc<dyn Fetch>) {
        let _ = self.fetch.set(fetch);
    }

    /// Reads the time from `clock` (only before the first read).
    #[cfg(test)]
    pub(crate) fn set_clock(&self, clock: Clock) {
        let _ = self.clock.set(clock);
    }

    /// Lowers the unpack limit.
    #[cfg(test)]
    pub(crate) fn set_unpack_limit(&self, limit: u64) {
        self.unpack_limit.store(limit, Ordering::SeqCst);
    }

    /// The parsed-row cache.
    #[cfg(test)]
    pub(crate) fn rows(&self) -> &RowCache {
        &self.rows
    }

    /// Holds the next save on the blocking pool (see [`SaveHold`]).
    #[cfg(test)]
    pub(crate) fn hold_save(&self, hold: SaveHold) {
        *self
            .save_hold
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(hold);
    }

    /// Marks the client closed: every download in flight and every call waiting on a gate ends with the closed-client
    /// error (`AsyncTradeSmart::close`).
    pub(crate) fn close(&self) {
        self.closed.send_replace(true);
    }

    /// Runs `work` until it ends, or until the client is closed: then `work` is dropped (a download's own connection
    /// pool with it, which aborts its connection task) and the closed-client error returned.
    async fn until_closed<F: Future>(&self, work: F) -> Result<F::Output, Error> {
        let mut closed = self.closed.subscribe();
        let closed = async move {
            if closed.wait_for(|c| *c).await.is_err() {
                // The sender lives as long as this script master: never reached while `self` is borrowed.
                std::future::pending::<()>().await;
            }
        };
        match select(pin!(work), pin!(closed)).await {
            Either::Left((output, _)) => Ok(output),
            Either::Right(_) => Err(Error::configuration(CLOSED_MESSAGE)),
        }
    }

    /// The client's clock: the system clock, or the one tests set.
    pub(crate) fn now(&self) -> DateTime<Utc> {
        self.clock.get().map_or_else(utc_now, |clock| clock())
    }

    /// The download: the one set, else HTTP through a TLS connector with the environment's proxy.
    fn fetcher(&self, client: &AsyncTradeSmart) -> Result<Arc<dyn Fetch>, Error> {
        if let Some(fetch) = self.fetch.get() {
            return Ok(Arc::clone(fetch));
        }
        let connector = TcpTlsConnect::new(&[])
            .map_err(|_| Error::configuration("the TLS configuration could not be built"))?
            .with_proxy(ProxySettings::from_env(client.environment().as_ref()));
        let fetch: Arc<dyn Fetch> = Arc::new(NetFetch {
            config: Arc::new(client.config().clone()),
            connector: Arc::new(connector),
        });
        // A racing first call may have set one already: use whichever was set.
        Ok(Arc::clone(self.fetch.get_or_init(|| fetch)))
    }

    /// The gate of `target`.
    fn gate(&self, target: &Path) -> Arc<tokio::sync::Mutex<()>> {
        let mut gates = self.gates.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(gates.entry(target.to_path_buf()).or_default())
    }

    /// How many handles of `target`'s gate exist (the map's and one per call holding or waiting for it); 0 when it
    /// has none. Tests wait on it to know a call is queued.
    #[cfg(test)]
    pub(crate) fn gate_users(&self, target: &Path) -> usize {
        let gates = self.gates.lock().unwrap_or_else(PoisonError::into_inner);
        gates.get(target).map_or(0, Arc::strong_count)
    }

    /// Saves the exchange's file unless it is fresh and returns its path (`download_instruments`).
    async fn download(
        &self,
        client: &AsyncTradeSmart,
        exchange: &Exchange,
        dest_dir: Option<&Path>,
        force: bool,
    ) -> Result<PathBuf, Error> {
        let code = exchange_code(exchange)?; // checked before any path is built
        let config = client.config();
        let target = script_master_target(client.environment().as_ref(), config, code, dest_dir)?;
        if self.decide(client, &target, force).await?.0 == Freshness::UseCached {
            log_current(code);
            return Ok(target);
        }
        let gate = self.gate(&target);
        let _held = self.until_closed(gate.lock()).await?;
        // Closed while this call waited: it sends nothing.
        client.ensure_open()?;
        // Decided again: a download that ran while this call waited may have made the file fresh.
        let (decision, now) = self.decide(client, &target, force).await?;
        match decision {
            Freshness::UseCached => {
                log_current(code);
                return Ok(target);
            }
            Freshness::Conditional(since) => {
                match self
                    .fetch_once(client, code, &target, Some(since), now)
                    .await?
                {
                    Fetched::Current | Fetched::Saved => return Ok(target),
                    Fetched::Gone => ts_debug!(
                        T_INSTRUMENTS,
                        SafeText::owned(format!(
                            "cached {code}_symbols.txt vanished during the re-check; downloading it"
                        ))
                    ),
                }
            }
            Freshness::Full => {}
        }
        // A full download: a 304 is not an answer to it, so it never reports the file gone.
        self.fetch_once(client, code, &target, None, now).await?;
        Ok(target)
    }

    /// The freshness decision for `target` now (on the blocking pool), and that now.
    async fn decide(
        &self,
        client: &AsyncTradeSmart,
        target: &Path,
        force: bool,
    ) -> Result<(Freshness, DateTime<Utc>), Error> {
        let now = self.now();
        let target = target.to_path_buf();
        let config = client.config().clone();
        let decision = blocking(move || freshness_decision(&target, force, &config, now)).await?;
        Ok((decision, now))
    }

    /// Sends one `GET` (conditional when `since` is set) and handles its answer.
    async fn fetch_once(
        &self,
        client: &AsyncTradeSmart,
        code: &str,
        target: &Path,
        since: Option<String>,
        now: DateTime<Utc>,
    ) -> Result<Fetched, Error> {
        let url = format!(
            "{}/{code}_symbols.txt.zip",
            client.config().script_master_base_url.trim_end_matches('/')
        );
        let conditional = since.is_some();
        let mut headers = HeaderMap::new();
        if let Some(since) = since {
            let value = HeaderValue::from_str(&since)
                .map_err(|_| Error::tradesmart("script_master: the file time cannot be sent"))?;
            headers.insert(http::header::IF_MODIFIED_SINCE, value);
        }
        let fetch = self.fetcher(client)?;
        let owned = target.to_path_buf();
        client.ensure_open()?;
        let answer = self.until_closed(fetch.fetch(url, headers)).await?;
        // Closed after the answer arrived: nothing is written.
        client.ensure_open()?;
        match answer {
            Err(failure) => {
                if let Some(cap) = failure.too_large() {
                    return Err(too_large(cap));
                }
                let failed = failure.to_error(false, ENDPOINT);
                if conditional && matches!(failed, Error::Network(_) | Error::RequestTimeout(_)) {
                    let for_check = failed.clone();
                    let (kept, notes) = blocking(move || {
                        let mut notes = Notes::default();
                        let kept = keep_cached(&owned, true, &for_check, now, &mut notes);
                        (kept, notes)
                    })
                    .await?;
                    notes.emit();
                    if kept {
                        return Ok(Fetched::Current);
                    }
                }
                Err(failed)
            }
            Ok(resp) => {
                let owned_code = code.to_owned();
                let limit = self.unpack_limit.load(Ordering::SeqCst);
                let closed = self.closed.subscribe();
                let rows = Arc::clone(&self.rows);
                #[cfg(test)]
                let hold = self
                    .save_hold
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                let (result, notes) = blocking(move || {
                    #[cfg(test)]
                    if let Some(hold) = &hold {
                        let _ = hold.reached.send(());
                        let _ = hold.release.recv();
                    }
                    let mut notes = Notes::default();
                    // A close that comes while the file is unpacked abandons the save before its rename.
                    let ready = || {
                        if *closed.borrow() {
                            Err(Error::configuration(CLOSED_MESSAGE))
                        } else {
                            Ok(())
                        }
                    };
                    let answer = Answer {
                        code: &owned_code,
                        target: &owned,
                        conditional,
                        now,
                        unpack_limit: limit,
                        ready: &ready,
                    };
                    let result = finish(&resp, &answer, &mut notes);
                    // A new file was saved: its version key (path, modification time from `Last-Modified`, size) can
                    // equal the old file's, so the exchange's parsed rows are dropped rather than trusted. Done here,
                    // on the blocking pool with the save, so it happens even when the caller has dropped the call.
                    if matches!(result, Ok(Fetched::Saved)) {
                        rows.forget(&owned_code);
                    }
                    #[cfg(test)]
                    if let Some(hold) = &hold {
                        let _ = hold.done.send(());
                    }
                    (result, notes)
                })
                .await?;
                notes.emit();
                result
            }
        }
    }

    /// Downloads (or reuses) the exchange's file in the default folder and reads it with `read`. A file removed
    /// between the download and the read (a cleanup job, another process) is downloaded once more; removed again,
    /// `Error::ResponseParse` (contract §8.2).
    pub(crate) async fn with_file<T, F, Fut>(
        &self,
        client: &AsyncTradeSmart,
        exchange: &Exchange,
        mut read: F,
    ) -> Result<T, Error>
    where
        F: FnMut(PathBuf) -> Fut,
        Fut: Future<Output = Result<T, LoadError>>,
    {
        let path = self.download(client, exchange, None, false).await?;
        match read(path).await {
            Ok(value) => return Ok(value),
            Err(LoadError::Failed(e)) => return Err(e),
            Err(LoadError::Missing) => {}
        }
        let path = self.download(client, exchange, None, false).await?;
        match read(path).await {
            Ok(value) => Ok(value),
            Err(LoadError::Failed(e)) => Err(e),
            Err(LoadError::Missing) => Err(vanished(exchange)),
        }
    }
}

impl AsyncTradeSmart {
    /// Every instrument of the exchange (contract §8): the script master's rows, keyed by its header cells (trimmed;
    /// the files end with an empty column, key `""`), every value a trimmed string, in file order. The file is
    /// downloaded at most once per daily refresh (tasks of one client that find it stale at the same time share one
    /// download) and parsed on the blocking pool once per file version: the client keeps the parsed rows (shared with
    /// the sliced orders and the live option chain, which read the same file) and every call returns a copy of them,
    /// made on the blocking pool, so the list is the caller's own. Tasks that ask at the same time share one parse. The
    /// client holds the rows of each exchange read until the file changes, the client saves a new one
    /// or the client is dropped.
    ///
    /// # Errors
    ///
    /// An unknown exchange is `Error::RequestValidation` (field `exch`) and nothing is sent; a closed client
    /// `Error::Configuration`. The errors of [`AsyncTradeSmart::download_instruments`] apply; a file that is not
    /// UTF-8 text or not valid CSV, or one removed twice before it could be read, is `Error::ResponseParse`.
    pub async fn instruments(
        &self,
        exchange: Exchange,
        options: InstrumentsOptions,
    ) -> Result<Vec<InstrumentRow>, Error> {
        let InstrumentsOptions {} = options;
        let index = self.script_index(&exchange).await?;
        // A copy of every row is a copy of the file's text: off the runtime's threads, like the parse.
        blocking(move || index.rows().to_vec()).await
    }

    /// Saves the script master of the exchange as `<EXCH>_symbols.txt` unless the saved file is still fresh, and
    /// returns its absolute path (contract §8.1, §8.2). Freshness: a file written after TradeSmart's last daily
    /// refresh ([`ClientConfig::script_master_refresh_time`], IST) is used as is; an older one is re-checked with a
    /// conditional request at most every [`ClientConfig::script_master_recheck_minutes`]; `force` downloads it
    /// anyway. The download is one `GET` on a fresh connection, never retried and never redirected, capped at
    /// 256 MiB within 5 minutes and 512 MiB unpacked.
    ///
    /// [`ClientConfig::script_master_refresh_time`]: crate::ClientConfig::script_master_refresh_time
    /// [`ClientConfig::script_master_recheck_minutes`]: crate::ClientConfig::script_master_recheck_minutes
    ///
    /// # Errors
    ///
    /// An unknown exchange is `Error::RequestValidation` (field `exch`), nothing sent; a closed client, an unknown
    /// home or current folder or a path with a NUL character `Error::Configuration`; HTTP 401/403
    /// `Error::Authentication`, 404 `Error::NotFound`, 429 `Error::RateLimit`, 5xx `Error::Server`, any other 4xx
    /// `Error::Api` (endpoint `script_master`); a redirect, a download over the size limit, or a body that is not a
    /// zip with a `.txt` file `Error::ResponseParse`; a timeout `Error::RequestTimeout`, another failure
    /// `Error::Network`. A failed re-check (a network error, a timeout or a 5xx) of a saved file returns that file
    /// instead (one WARNING on `tradesmart.instruments`). A file that cannot be written is `Error::TradeSmart` naming
    /// the file.
    pub async fn download_instruments(
        &self,
        exchange: Exchange,
        options: DownloadInstrumentsOptions,
    ) -> Result<PathBuf, Error> {
        self.ensure_open()?;
        self.scripts()
            .download(self, &exchange, options.dest_dir.as_deref(), options.force)
            .await
    }

    /// The §8.4 indexes of the exchange's script master (downloaded or reused, parsed once per file version): the
    /// sliced orders, the derived reads and the live option chain read it. The reference frees the index on the
    /// blocking pool when it is the last one ([`IndexRef`]).
    pub(crate) async fn script_index(&self, exchange: &Exchange) -> Result<IndexRef, Error> {
        self.ensure_open()?;
        let code = exchange_code(exchange)?;
        let rows = &self.scripts().rows;
        self.scripts()
            .with_file(self, exchange, |path| async move {
                rows.get(code, exchange, &path).await
            })
            .await
            .map(IndexRef::new)
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod instruments_tests;
