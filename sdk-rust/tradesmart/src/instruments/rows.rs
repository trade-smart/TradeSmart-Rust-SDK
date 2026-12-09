//! The parsed-row cache of one client (contract §8.4), read by the sliced orders, the live option chain and
//! `instruments()`, which returns a fresh copy of the cached rows (a list of the caller's own, as §8.4 requires, without
//! a parse per call). One entry per exchange, keyed by the file's path,
//! modification time (ns) and size: a refreshed file is parsed again and the old entry dropped; a file the client
//! saves itself drops its exchange's entry (`forget`), since its key can equal the old one's. An entry taken out is
//! never freed while the cache's lock is held, nor on a runtime's thread (a replaced one is freed on the blocking
//! pool; `forget` already runs there), since freeing a large index takes a while; nor is an index a caller still
//! held when its entry went (the caller's [`IndexRef`] hands the last reference to the blocking pool). Concurrent first
//! calls for one version parse once (the first starts the parse on the blocking pool, every caller awaits the same
//! shared result). A failed parse reaches every caller waiting for it and is not kept, so the next call parses again.
//! A caller that is dropped while waiting does not stop the parse: the others still get it.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::UNIX_EPOCH;

use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};

use super::blocking;
use super::parse::{InstrumentRow, LoadError, load_script_master};
use crate::core::fields::py_strip;
use crate::error::Error;
use crate::models::Exchange;

/// A (Symbol, Exchange) pair, trimmed and upper-cased.
type SymbolKey = (String, String);

/// The indexes of one parsed script master, each in file order. Shared by every caller; never changed.
pub(crate) struct RowIndex {
    /// Every row, in file order.
    rows: Vec<InstrumentRow>,
    /// The option rows (`Instrument` starting `OPT`) by `TradingSymbol`.
    options: HashMap<String, Vec<usize>>,
    /// The future rows (`Instrument` starting `FUT`) by (`Symbol`, `Exchange`).
    futures: HashMap<SymbolKey, Vec<usize>>,
    /// The first row of every `TradingSymbol`, any instrument.
    instruments: HashMap<String, usize>,
    /// The option rows by (`Symbol`, `Exchange`), every expiry.
    series: HashMap<SymbolKey, Vec<usize>>,
    /// Test seam: called when the index is freed.
    #[cfg(test)]
    probe: Option<DropProbe>,
}

/// A caller's reference to a cached [`RowIndex`] (what `script_index` returns). The cache may let go of its entry
/// while a caller still reads the index (the file was replaced or saved again meanwhile), so the caller's reference
/// can be the last one: dropping it then frees the index on the blocking pool, like the cache's own entries, never on
/// a runtime's thread.
pub(crate) struct IndexRef(Arc<RowIndex>);

impl Drop for IndexRef {
    fn drop(&mut self) {
        // An empty index holds no allocation of its own; only the `Arc` around it is allocated.
        let index = std::mem::replace(&mut self.0, Arc::new(RowIndex::build(Vec::new())));
        // `into_inner` gives the index to exactly one of the last holders, however their drops interleave.
        if let Some(last) = Arc::into_inner(index) {
            free_off_runtime(last);
        }
    }
}

impl IndexRef {
    /// Wraps a reference the cache returned.
    pub(crate) fn new(index: Arc<RowIndex>) -> Self {
        Self(index)
    }

    /// Whether both refer to the same parsed index (tests).
    #[cfg(test)]
    pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl fmt::Debug for IndexRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IndexRef")
            .field("rows", &self.0.rows.len())
            .finish_non_exhaustive()
    }
}

impl std::ops::Deref for IndexRef {
    type Target = RowIndex;

    fn deref(&self) -> &RowIndex {
        &self.0
    }
}

/// Test seam: what runs when a cached index is freed.
#[cfg(test)]
pub(crate) type DropProbe = Arc<dyn Fn() + Send + Sync>;

#[cfg(test)]
impl Drop for RowIndex {
    fn drop(&mut self) {
        if let Some(probe) = &self.probe {
            probe();
        }
    }
}

/// `text` trimmed (Python's `str.strip()`) and upper-cased.
fn normal(text: &str) -> String {
    py_strip(text).to_uppercase()
}

impl RowIndex {
    /// The indexes of `rows`.
    pub(crate) fn build(rows: Vec<InstrumentRow>) -> Self {
        let mut idx = Self {
            rows: Vec::new(),
            options: HashMap::new(),
            futures: HashMap::new(),
            instruments: HashMap::new(),
            series: HashMap::new(),
            #[cfg(test)]
            probe: None,
        };
        for (i, row) in rows.iter().enumerate() {
            let name = normal(row.get("TradingSymbol").unwrap_or(""));
            if !name.is_empty() {
                idx.instruments.entry(name.clone()).or_insert(i);
            }
            let instrument = row.get("Instrument").unwrap_or("").to_uppercase();
            let key = (
                normal(row.get("Symbol").unwrap_or("")),
                normal(row.get("Exchange").unwrap_or("")),
            );
            if instrument.starts_with("OPT") {
                if !name.is_empty() {
                    idx.options.entry(name).or_default().push(i);
                }
                idx.series.entry(key).or_default().push(i);
            } else if instrument.starts_with("FUT") {
                idx.futures.entry(key).or_default().push(i);
            }
        }
        idx.rows = rows;
        idx
    }

    fn pick<'a>(&'a self, list: Option<&'a Vec<usize>>) -> Vec<&'a InstrumentRow> {
        list.map(|list| list.iter().filter_map(|&i| self.rows.get(i)).collect())
            .unwrap_or_default()
    }

    /// Every row, in file order (`instruments()` returns a copy).
    pub(crate) fn rows(&self) -> &[InstrumentRow] {
        &self.rows
    }

    /// The option rows with this `TradingSymbol` (trimmed, any case), in file order; empty when there is none.
    pub(crate) fn option_rows(&self, trading_symbol: &str) -> Vec<&InstrumentRow> {
        self.pick(self.options.get(&normal(trading_symbol)))
    }

    /// The future rows of one `Symbol` on one `Exchange` (trimmed, any case), in file order. A caller that needs
    /// contract §10.4's OPT → FUT fallback asks for each symbol in turn.
    pub(crate) fn future_rows(&self, symbol: &str, exchange: &str) -> Vec<&InstrumentRow> {
        self.pick(self.futures.get(&(normal(symbol), normal(exchange))))
    }

    /// The first row of any instrument with this `TradingSymbol` (trimmed, any case): what the sliced orders resolve
    /// (contract §5.7).
    pub(crate) fn instrument_row(&self, trading_symbol: &str) -> Option<&InstrumentRow> {
        self.instruments
            .get(&normal(trading_symbol))
            .and_then(|&i| self.rows.get(i))
    }

    /// The option rows of one `Symbol` on one `Exchange` (trimmed, any case), every expiry, in file order: the live
    /// option chain's series (contract §9.9).
    pub(crate) fn option_series(&self, symbol: &str, exchange: &str) -> Vec<&InstrumentRow> {
        self.pick(self.series.get(&(normal(symbol), normal(exchange))))
    }

    /// The `Symbol`s (trimmed, upper-cased) that have option rows on the exchange (any case), unordered: the live
    /// option chain's no-match hint.
    pub(crate) fn option_symbols(&self, exchange: &str) -> Vec<String> {
        let wanted = normal(exchange);
        self.series
            .keys()
            .filter(|(_, e)| *e == wanted)
            .map(|(s, _)| s.clone())
            .collect()
    }
}

impl fmt::Debug for RowIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RowIndex")
            .field("rows", &self.rows.len())
            .finish()
    }
}

/// A file version.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileKey {
    path: PathBuf,
    mtime_ns: i128,
    size: u64,
}

/// The shared result of one parse.
type Parse = Shared<BoxFuture<'static, Result<Arc<RowIndex>, LoadError>>>;

/// One exchange's entry: the file version and its parse.
struct Entry {
    key: FileKey,
    parse: Parse,
}

/// The parsed-row cache of one client.
#[derive(Default)]
pub(crate) struct RowCache {
    entries: Mutex<HashMap<String, Entry>>,
    /// How many parses were started (the tests count them).
    parses: AtomicUsize,
    /// Test seam: the next parse waits for a permit of this semaphore.
    #[cfg(test)]
    hold: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    /// Test seam: how many callers have joined a parse.
    #[cfg(test)]
    joined: AtomicUsize,
    /// Test seam: attached to every index parsed from now on, called when that index is freed.
    #[cfg(test)]
    probe: Mutex<Option<DropProbe>>,
}

impl RowCache {
    /// An empty cache.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The index of `path`, the script master of the exchange `code`: the cached one while the file is unchanged,
    /// else parsed now on the blocking pool (once, however many callers ask at the same time). The key is read
    /// before the file: content newer than its key only costs one more parse.
    ///
    /// # Errors
    ///
    /// [`LoadError::Missing`] when the file does not exist; the parse's error otherwise.
    pub(crate) async fn get(
        &self,
        code: &str,
        exchange: &Exchange,
        path: &Path,
    ) -> Result<Arc<RowIndex>, LoadError> {
        let owned = path.to_path_buf();
        let key = blocking(move || file_key(&owned))
            .await
            .map_err(LoadError::Failed)??;
        let (parse, replaced) = {
            let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            match entries.get(code) {
                Some(entry) if entry.key == key => (entry.parse.clone(), None),
                _ => {
                    let parse = self.start_parse(path.to_path_buf(), exchange.clone());
                    // Never two versions of one exchange. The old entry is taken out, not freed here.
                    let replaced = entries.insert(
                        code.to_owned(),
                        Entry {
                            key,
                            parse: parse.clone(),
                        },
                    );
                    (parse, replaced)
                }
            }
        };
        if let Some(old) = replaced {
            free_off_runtime(old);
        }
        #[cfg(test)]
        self.joined.fetch_add(1, Ordering::SeqCst);
        let result = parse.clone().await;
        if result.is_err() {
            // A failed parse holds no index; still dropped after the lock, like every entry.
            let _failed = {
                let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
                if entries
                    .get(code)
                    .is_some_and(|entry| Shared::ptr_eq(&entry.parse, &parse))
                {
                    entries.remove(code)
                } else {
                    None
                }
            };
        }
        result
    }

    /// Drops the entry of the exchange `code`: the client has just saved a new file for it, whose version key may
    /// equal the old file's (the same `Last-Modified` and size). The next caller parses the file again; a caller
    /// already waiting for the old parse still gets it. Called on the blocking pool (by the save), so the index is
    /// freed here, once the lock is released.
    pub(crate) fn forget(&self, code: &str) {
        let forgotten = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(code);
        drop(forgotten);
    }

    /// Starts the parse of `path` on the blocking pool (when first awaited); its result is shared by every caller.
    fn start_parse(&self, path: PathBuf, exchange: Exchange) -> Parse {
        self.parses.fetch_add(1, Ordering::SeqCst);
        #[cfg(test)]
        let hold = self
            .hold
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        #[cfg(test)]
        let probe = self
            .probe
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        async move {
            #[cfg(test)]
            if let Some(hold) = hold {
                let _permit = hold.acquire().await;
            }
            blocking(move || {
                load_script_master(&path, &exchange).map(|rows| {
                    #[allow(unused_mut)]
                    let mut index = RowIndex::build(rows);
                    #[cfg(test)]
                    {
                        index.probe = probe;
                    }
                    Arc::new(index)
                })
            })
            .await
            .map_err(LoadError::Failed)?
        }
        .boxed()
        .shared()
    }

    /// Holds the next parse until the returned semaphore gets a permit (test seam: callers then overlap for certain).
    #[cfg(test)]
    pub(crate) fn hold_parses(&self) -> Arc<tokio::sync::Semaphore> {
        let hold = Arc::new(tokio::sync::Semaphore::new(0));
        *self.hold.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&hold));
        hold
    }

    /// Calls `probe` whenever an index parsed from now on is freed.
    #[cfg(test)]
    pub(crate) fn probe_drops(&self, probe: DropProbe) {
        *self.probe.lock().unwrap_or_else(PoisonError::into_inner) = Some(probe);
    }

    /// Whether the entries' lock is held right now (by any thread, this one included).
    #[cfg(test)]
    pub(crate) fn is_locked(&self) -> bool {
        matches!(
            self.entries.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        )
    }

    /// How many callers have joined a parse (started or shared) so far.
    #[cfg(test)]
    pub(crate) fn joined(&self) -> usize {
        self.joined.load(Ordering::SeqCst)
    }

    /// How many exchanges have an entry.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// How many parses were started.
    #[cfg(test)]
    pub(crate) fn parse_count(&self) -> usize {
        self.parses.load(Ordering::SeqCst)
    }
}

/// Frees a replaced entry (or a caller's last index, [`IndexRef`]) on the blocking pool when called on a runtime (the
/// caller is an async task, which must not spend the time hundreds of thousands of rows take to free), else here. An
/// entry's index, when the cache held the last reference, goes with it; a caller still holding the index keeps it
/// alive, and its [`IndexRef`] frees it the same way.
fn free_off_runtime<T: Send + 'static>(old: T) {
    match tokio::runtime::Handle::try_current() {
        // Detached: nothing waits for the free. A runtime shutting down drops the closure, and the entry with it.
        Ok(handle) => drop(handle.spawn_blocking(move || drop(old))),
        Err(_) => drop(old),
    }
}

/// The version of the file at `path`.
fn file_key(path: &Path) -> Result<FileKey, LoadError> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(LoadError::Missing),
        Err(e) => {
            return Err(LoadError::Failed(Error::tradesmart(&format!(
                "cannot read the script master file {}: {e}",
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            ))));
        }
    };
    let mtime_ns = meta
        .modified()
        .ok()
        .map_or(0, |m| match m.duration_since(UNIX_EPOCH) {
            Ok(d) => i128::try_from(d.as_nanos()).unwrap_or(i128::MAX),
            Err(e) => i128::try_from(e.duration().as_nanos()).map_or(i128::MIN, |n| -n),
        });
    Ok(FileKey {
        path: path.to_path_buf(),
        mtime_ns,
        size: meta.len(),
    })
}
