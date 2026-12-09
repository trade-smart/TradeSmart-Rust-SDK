//! The script-master download (contract §8.1; Python 2.3.0's limits): one `GET` of
//! `{script_master_base_url}/{EXCH}_symbols.txt.zip` through [`download_once`] (a fresh connection, the `User-Agent`
//! and the conditional header only, no `Authorization`, no rate limit, never retried, never redirected: a 3xx is a
//! `ResponseParseError`), the answer's handling and the atomic save.
//!
//! Limits: the download is capped at 256 MiB within 5 minutes ([`download_once`]); a zip declaring more than 256
//! entries is refused before the zip reader opens it; a zip member declaring more than 512 MiB is refused before it
//! is unpacked, and unpacking stops at 512 MiB whatever the zip says. Every file
//! operation here is blocking: the callers run it on the blocking pool, and log what it reports ([`Notes`]) on their
//! own task.

use std::fs::{self, File};
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use http::HeaderMap;
use ring::rand::{SecureRandom, SystemRandom};

use super::freshness::{check_stamp_text, checked_path, parse_http_date};
use super::parse::{ENDPOINT, parse_error};
use crate::config::ClientConfig;
use crate::core::json::parse_json;
use crate::error::{ApiError, Error, RateLimitError};
use crate::log::{SafeText, ts_debug, ts_warn};
use crate::net::connect::Connect;
use crate::net::failure::TransportFailure;
use crate::net::transport::{RawResponse, download_once};
use crate::raw::RawValue;

/// The most bytes the chosen zip member may unpack to (512 MiB, Python 2.3.0).
pub(crate) const MAX_UNPACKED_BYTES: u64 = 512 * 1024 * 1024;

/// How many temporary names are tried before a save gives up.
const MAX_TEMP_ATTEMPTS: usize = 8;

/// The most entries a script-master zip may declare (a real one holds one; Go's cap): more is a `ResponseParseError`.
pub(crate) const MAX_ZIP_ENTRIES: usize = 256;

/// One script-master `GET` (tests answer in memory).
pub(crate) trait Fetch: Send + Sync {
    /// Sends one `GET` of `url` with `headers` (the `User-Agent` is added); never retried, never redirected.
    fn fetch(
        &self,
        url: String,
        headers: HeaderMap,
    ) -> BoxFuture<'static, Result<RawResponse, TransportFailure>>;
}

/// The download over HTTP: [`download_once`] with the client's configuration and connector.
pub(crate) struct NetFetch {
    pub(crate) config: Arc<ClientConfig>,
    pub(crate) connector: Arc<dyn Connect>,
}

impl Fetch for NetFetch {
    fn fetch(
        &self,
        url: String,
        headers: HeaderMap,
    ) -> BoxFuture<'static, Result<RawResponse, TransportFailure>> {
        let config = Arc::clone(&self.config);
        let connector = Arc::clone(&self.connector);
        Box::pin(async move { download_once(&config, connector, &url, headers).await })
    }
}

/// Log lines produced on the blocking pool, written by the calling task (so they carry its context).
#[derive(Debug, Default)]
pub(crate) struct Notes(Vec<(bool, String)>);

impl Notes {
    fn warn(&mut self, text: String) {
        self.0.push((true, text));
    }

    fn debug(&mut self, text: String) {
        self.0.push((false, text));
    }

    /// Logs every note on `tradesmart.instruments` (WARN or DEBUG).
    pub(crate) fn emit(self) {
        for (warn, text) in self.0 {
            if warn {
                ts_warn!(T_INSTRUMENTS, SafeText::owned(text));
            } else {
                ts_debug!(T_INSTRUMENTS, SafeText::owned(text));
            }
        }
    }
}

/// The result of one handled answer.
#[derive(Debug)]
pub(crate) enum Fetched {
    /// The file at the target is current (not modified, or kept after a failed re-check).
    Current,
    /// A new file was saved at the target (the caller drops the parsed rows of the old one).
    Saved,
    /// A 304 found the file removed meanwhile: the caller downloads it in full.
    Gone,
}

/// The `ResponseParseError` of a download over the size limit (Python 2.3.0's text).
pub(crate) fn too_large(cap: usize) -> Error {
    parse_error(
        &format!("script master download is too large (over {cap} bytes)"),
        200,
    )
}

/// The `ResponseParseError` of a member over the unpack limit (Python 2.3.0's text).
fn unpack_error(limit: u64) -> Error {
    parse_error(
        &format!("script master zip member is too large to unpack (over {limit} bytes)"),
        200,
    )
}

/// The `ResponseParseError` of a body that is not a valid zip.
fn not_a_zip() -> Error {
    parse_error("script master response is not a valid zip file", 200)
}

/// The error of a refused download (contract §8.1): 401/403 `Authentication`, 404 `NotFound`, 429 `RateLimit`, 5xx
/// `Server`, any other `Api`; endpoint `script_master`, the message the status only, `raw` the body when it is a JSON
/// object (redacted).
fn status_error(resp: &RawResponse) -> Error {
    let status = resp.status;
    let raw = match parse_json(&resp.body) {
        Ok(RawValue::Object(o)) => Some(o),
        _ => None,
    };
    let api = ApiError::new(
        &format!("{ENDPOINT}: HTTP {status}"),
        ENDPOINT,
        Some(status),
        None,
        None,
        raw.as_ref(),
    );
    match status {
        401 | 403 => Error::authentication(api),
        404 => Error::not_found(api),
        429 => Error::rate_limit(RateLimitError::new(api, None)),
        s if s >= 500 => Error::server(api),
        _ => Error::api(api),
    }
}

/// What [`finish`] needs besides the response.
#[derive(Clone, Copy)]
pub(crate) struct Answer<'a> {
    /// The exchange code.
    pub(crate) code: &'a str,
    /// The file to save.
    pub(crate) target: &'a Path,
    /// Whether the request was a re-check (`If-Modified-Since`).
    pub(crate) conditional: bool,
    /// The time of the decision (the sidecar stamp, the `Last-Modified` cap).
    pub(crate) now: DateTime<Utc>,
    /// The unpack limit.
    pub(crate) unpack_limit: u64,
    /// Checked just before the saved file is replaced; an error abandons the save.
    pub(crate) ready: &'a dyn Fn() -> Result<(), Error>,
}

/// Handles one answer (blocking): a 304 to a re-check keeps the file (or reports it gone); a 5xx to a re-check of a
/// saved file keeps it too (one WARNING); any other error status is the §8.1 error; a redirect or another non-200 is a
/// `ResponseParseError`; a 200 is unzipped and saved atomically, stamped with its `Last-Modified` (never later than
/// `now`) and its check recorded. A save whose `ready` check fails just before its rename (the client was closed) is
/// abandoned: the saved copy is unchanged.
pub(crate) fn finish(
    resp: &RawResponse,
    answer: &Answer<'_>,
    notes: &mut Notes,
) -> Result<Fetched, Error> {
    let Answer {
        code,
        target,
        conditional,
        now,
        unpack_limit,
        ready,
    } = *answer;
    let status = resp.status;
    if conditional && status == 304 {
        if !target.is_file() {
            return Ok(Fetched::Gone);
        }
        notes.debug(format!(
            "script master {} not modified; the saved file is kept",
            name_of(target)
        ));
        mark_checked(target, now, notes); // not modified: the file is left untouched
        return Ok(Fetched::Current);
    }
    if status >= 500 {
        let failed = status_error(resp);
        if keep_cached(target, conditional, &failed, now, notes) {
            return Ok(Fetched::Current);
        }
        return Err(failed);
    }
    if status >= 400 {
        return Err(status_error(resp));
    }
    if status != 200 {
        let message = if (300..400).contains(&status) {
            format!(
                "script master download was redirected (HTTP {status}); redirects are never followed"
            )
        } else {
            format!("script master download returned HTTP {status}, not a zip file")
        };
        return Err(parse_error(&message, status));
    }
    // The directory headers are counted in the whole body before the zip reader loads the central directory, so a
    // hostile body cannot make it hold millions of entries, whatever its end records say.
    if central_headers(&resp.body, MAX_ZIP_ENTRIES) > MAX_ZIP_ENTRIES {
        return Err(parse_error(
            &format!(
                "script master zip holds more than {MAX_ZIP_ENTRIES} entries; nothing was saved"
            ),
            200,
        ));
    }
    let mut archive =
        zip::ZipArchive::new(Cursor::new(resp.body.as_ref())).map_err(|_| not_a_zip())?;
    let index = choose_member(&mut archive, code)?;
    let declared = archive.by_index_raw(index).map_err(|_| not_a_zip())?.size();
    if declared > unpack_limit {
        return Err(unpack_error(unpack_limit));
    }
    let modified = resp
        .headers
        .get(http::header::LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_http_date)
        .map(|t| SystemTime::from(t.min(now)));
    let stamped = write_atomic(
        target,
        |file| {
            let member = archive
                .by_index(index)
                .map_err(|_| FillError::Source(not_a_zip()))?;
            copy_capped(member, file, unpack_limit)
        },
        modified,
        Some(ready),
    )?;
    if modified.is_some() && !stamped {
        notes.debug(format!(
            "Could not set the modification time of {}; keeping the write time",
            name_of(target)
        ));
    }
    notes.debug(format!(
        "script master {} downloaded and saved",
        name_of(target)
    ));
    mark_checked(target, now, notes);
    Ok(Fetched::Saved)
}

/// Decides a failed re-check (a network error, a timeout or a 5xx) of a saved file: it keeps the file (one WARNING
/// naming the error class) and records the check, so during an outage the server is asked at most once per re-check
/// window. A first or forced download still fails, and so does any failure once the file has gone.
pub(crate) fn keep_cached(
    target: &Path,
    conditional: bool,
    failed: &Error,
    now: DateTime<Utc>,
    notes: &mut Notes,
) -> bool {
    if !conditional || !target.is_file() {
        return false;
    }
    notes.warn(format!(
        "using the cached script master; re-check failed: {}",
        failed.contract_name()
    ));
    mark_checked(target, now, notes);
    true
}

/// Records `now` as the last server check of `target`; a failure is a DEBUG note only.
fn mark_checked(target: &Path, now: DateTime<Utc>, notes: &mut Notes) {
    let stamp = check_stamp_text(now);
    let written = write_atomic(
        &checked_path(target),
        |file| file.write_all(stamp.as_bytes()).map_err(FillError::Write),
        None,
        None,
    );
    if written.is_err() {
        notes.debug(format!(
            "Could not record the check time of {}",
            name_of(target)
        ));
    }
}

/// The base name of a path, for messages.
fn name_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// How many central-directory header signatures (`PK\x01\x02`) the whole body holds, counted up to the first one past
/// `stop_after`. The zip reader loads one directory entry per such header at most, whichever end record it picks (a
/// decoy last record, one far from the end, this-disk and total counts that differ, a Zip64 record), so this bounds
/// what it can load without depending on its record selection. One linear pass, on the blocking pool.
pub(crate) fn central_headers(body: &[u8], stop_after: usize) -> usize {
    const SIGNATURE: &[u8; 4] = b"PK\x01\x02";
    let mut count = 0;
    let mut pos = 0;
    while let Some(found) = body
        .get(pos..)
        .and_then(|rest| rest.windows(4).position(|w| w == SIGNATURE))
    {
        count += 1;
        if count > stop_after {
            break;
        }
        pos += found + SIGNATURE.len();
    }
    count
}

/// The chosen `.txt` member: the first whose base name starts with the exchange code, else the first `.txt` (both
/// matched ignoring case; folders skipped; `/` and `\` both separate the base name). Member paths are never used
/// for writing.
fn choose_member(archive: &mut zip::ZipArchive<Cursor<&[u8]>>, code: &str) -> Result<usize, Error> {
    let code = code.to_ascii_uppercase();
    let mut first = None;
    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i).map_err(|_| not_a_zip())?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name();
        let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
        if base.is_empty() || !base.to_ascii_lowercase().ends_with(".txt") {
            continue;
        }
        if base.to_uppercase().starts_with(&code) {
            return Ok(i);
        }
        first.get_or_insert(i);
    }
    first.ok_or_else(|| parse_error("script master zip contains no .txt file", 200))
}

/// Copies `member` to `file`, stopping past `limit` bytes whatever the zip declared. A damaged member (bad deflate
/// data, a CRC-32 mismatch) is not a valid zip; the file's own failure is a write error.
fn copy_capped(mut member: impl Read, file: &mut File, limit: u64) -> Result<(), FillError> {
    let mut buf = vec![0u8; 1024 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = match member.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(FillError::Source(not_a_zip())),
        };
        total = total.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
        if total > limit {
            return Err(FillError::Source(unpack_error(limit)));
        }
        file.write_all(buf.get(..n).unwrap_or_default())
            .map_err(FillError::Write)?;
    }
}

/// Why filling a file failed: its source (passed through as is) or the write itself.
#[derive(Debug)]
pub(crate) enum FillError {
    /// The source failed (a damaged zip, a member over the limit).
    Source(Error),
    /// Writing the temporary file failed.
    Write(io::Error),
}

/// Writes `target` through `fill` into a new temporary file in the same folder (created when missing), sets its
/// modification time to `mtime` when given, flushes it to disk and renames it over `target`, so `target` is always
/// whole. On any failure the temporary file is removed and an existing `target` is left as it was. The cache is not
/// secret: the folder and file get the usual permissions. Returns whether `mtime` was set. `ready`, when given, is
/// checked just before the rename: its error abandons the save (the temporary file is removed).
///
/// A reader that opened `target` through [`super::parse::open_shared`] (on Windows with delete sharing) keeps its old
/// copy and does not block the replace; a program that holds it open without delete sharing still blocks it on
/// Windows, and the error then says the saved copy is unchanged.
///
/// # Errors
///
/// The source's own error; else `Error::TradeSmart` naming the file (never its contents).
pub(crate) fn write_atomic(
    target: &Path,
    fill: impl FnOnce(&mut File) -> Result<(), FillError>,
    mtime: Option<SystemTime>,
    ready: Option<&dyn Fn() -> Result<(), Error>>,
) -> Result<bool, Error> {
    let name = name_of(target);
    let cannot_save = |e: io::Error| {
        Error::tradesmart(&format!(
            "cannot save the script master file {} in {}: {e}",
            name,
            target.parent().unwrap_or(Path::new("")).display()
        ))
    };
    let dir = match target.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    if !dir.is_dir() {
        fs::create_dir_all(dir).map_err(cannot_save)?;
    }
    let (mut file, temp) = create_temp(dir, &name).map_err(cannot_save)?;
    let mut stamped = false;
    let mut result = fill(&mut file).map_err(|e| match e {
        FillError::Source(e) => e,
        FillError::Write(e) => cannot_save(e),
    });
    if result.is_ok() {
        if let Some(when) = mtime {
            stamped = file.set_modified(when).is_ok();
        }
        result = file.sync_all().map_err(cannot_save);
    }
    drop(file);
    if result.is_ok() {
        if let Some(ready) = ready {
            result = ready();
        }
    }
    if result.is_ok() {
        result = fs::rename(&temp, target).map_err(|e| {
            Error::tradesmart(&format!(
                "could not replace {name} (the saved copy is unchanged; another program may have it open): {e}"
            ))
        });
    }
    if let Err(e) = result {
        // Best effort: the first failure is the one reported.
        let _ = fs::remove_file(&temp);
        return Err(e);
    }
    Ok(stamped)
}

/// Creates a new temporary file `<name>.<16 hex digits>.tmp` in `dir`, exclusively.
fn create_temp(dir: &Path, name: &str) -> io::Result<(File, PathBuf)> {
    let random = SystemRandom::new();
    let mut last = None;
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let mut bytes = [0u8; 8];
        random
            .fill(&mut bytes)
            .map_err(|_| io::Error::other("no random bytes for the temporary file's name"))?;
        let suffix: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let temp = dir.join(format!("{name}.{suffix}.tmp"));
        match File::options().write(true).create_new(true).open(&temp) {
            Ok(file) => return Ok((file, temp)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::from(io::ErrorKind::AlreadyExists)))
}
