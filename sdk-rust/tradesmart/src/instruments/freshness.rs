//! Script-master freshness (contract §8.2; vector `script_master_freshness.json`):
//!
//! - no file, or `force`: a full download;
//! - a file modified at or after the last daily refresh (`script_master_refresh_time` IST today, or yesterday before
//!   that time): used, no request;
//! - an older file whose server check (the `.checked` sidecar) is less than `script_master_recheck_minutes` old: used,
//!   no request; a sidecar that is unreadable, not ASCII, not an ISO 8601 stamp with a zone, or in the future counts
//!   as no check;
//! - otherwise a conditional GET with `If-Modified-Since` = the file's modification time.
//!
//! Also here: the sidecar stamp and the HTTP dates. The decision reads the file system: callers run it on the
//! blocking pool.

use std::io::Read;
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, TimeZone, Utc};

use super::parse::open_shared;
use crate::config::ClientConfig;
use crate::core::fields::py_strip;
use crate::time_input::IST;

/// What a download call does with a saved file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Freshness {
    /// Download the file in full: there is none, or `force`.
    Full,
    /// Use the saved file; send nothing.
    UseCached,
    /// Ask the server whether the file changed, with this `If-Modified-Since` value (the file's modification time).
    Conditional(String),
}

/// Decides whether the script master at `target` needs a request at `now`.
pub(crate) fn freshness_decision(
    target: &Path,
    force: bool,
    config: &ClientConfig,
    now: DateTime<Utc>,
) -> Freshness {
    if force {
        return Freshness::Full;
    }
    let modified = match std::fs::metadata(target) {
        Ok(meta) if meta.is_file() => match meta.modified() {
            Ok(m) => DateTime::<Utc>::from(m),
            Err(_) => return Freshness::Full,
        },
        _ => return Freshness::Full,
    };
    if modified >= last_refresh(now, &config.script_master_refresh_time) {
        return Freshness::UseCached;
    }
    if let Some(checked) = last_checked(target) {
        let age = now - checked;
        let window = TimeDelta::minutes(i64::from(config.script_master_recheck_minutes));
        if age >= TimeDelta::zero() && age < window {
            return Freshness::UseCached;
        }
    }
    Freshness::Conditional(http_date(modified))
}

/// The most recent daily refresh (`refresh_time` `HH:MM`, IST, validated by the configuration) at or before `now`.
pub(crate) fn last_refresh(now: DateTime<Utc>, refresh_time: &str) -> DateTime<Utc> {
    let part =
        |range: std::ops::Range<usize>| refresh_time.get(range).and_then(|t| t.parse::<u32>().ok());
    let time = part(0..2)
        .zip(part(3..5))
        .and_then(|(h, m)| NaiveTime::from_hms_opt(h, m, 0))
        .unwrap_or(NaiveTime::MIN);
    let local = now.with_timezone(&IST).date_naive().and_time(time);
    let today = IST
        .from_local_datetime(&local)
        .single()
        .map_or(now, |t| t.to_utc());
    if now < today {
        today - TimeDelta::days(1)
    } else {
        today
    }
}

/// The sidecar of a script master: `<file>.checked`.
pub(crate) fn checked_path(target: &Path) -> PathBuf {
    let mut name = target.as_os_str().to_owned();
    name.push(".checked");
    PathBuf::from(name)
}

/// When the server was last checked for `target`, from its sidecar; `None` when there is none or it is unreadable.
fn last_checked(target: &Path) -> Option<DateTime<Utc>> {
    let file = open_shared(&checked_path(target)).ok()?;
    let mut data = Vec::new();
    file.take(256).read_to_end(&mut data).ok()?;
    parse_check_stamp(&data)
}

/// Reads a sidecar's text: an ISO 8601 date-time with a zone (`YYYY-MM-DD`, `T` or a space, `HH:MM`, optional seconds
/// and a 1-9 digit fraction, `Z` or `±HH[[:]MM]`), surrounding whitespace ignored; `None` for anything else (not
/// ASCII, no zone, a day, time or offset out of range).
pub(crate) fn parse_check_stamp(data: &[u8]) -> Option<DateTime<Utc>> {
    if !data.is_ascii() {
        return None;
    }
    let text = py_strip(std::str::from_utf8(data).ok()?);
    let mut s = Cursor(text.as_bytes());
    let year = s.digits(4)?;
    s.byte(b'-')?;
    let month = s.digits(2)?;
    s.byte(b'-')?;
    let day = s.digits(2)?;
    if !matches!(s.next()?, b'T' | b' ') {
        return None;
    }
    let hour = s.digits(2)?;
    s.byte(b':')?;
    let minute = s.digits(2)?;
    let (mut second, mut nanos) = (0, 0);
    if s.peek() == Some(b':') {
        s.byte(b':')?;
        second = s.digits(2)?;
        if s.peek() == Some(b'.') {
            s.byte(b'.')?;
            let mut count = 0;
            while let Some(d) = s.peek().filter(u8::is_ascii_digit) {
                s.next()?;
                count += 1;
                if count > 9 {
                    return None;
                }
                nanos = nanos * 10 + u32::from(d - b'0');
            }
            if count == 0 {
                return None;
            }
            nanos *= 10u32.pow(9 - count);
        }
    }
    let offset_seconds = match s.next()? {
        b'Z' | b'z' => 0,
        sign @ (b'+' | b'-') => {
            let hours = s.digits(2)?;
            let mut minutes = 0;
            if !s.is_empty() {
                if s.peek() == Some(b':') {
                    s.byte(b':')?;
                }
                minutes = s.digits(2)?;
            }
            if hours > 23 || minutes > 59 {
                return None;
            }
            let total = i64::from(hours * 3600 + minutes * 60);
            if sign == b'-' { -total } else { total }
        }
        _ => return None,
    };
    if !s.is_empty() {
        return None;
    }
    let date = NaiveDate::from_ymd_opt(i32::try_from(year).ok()?, month, day)?;
    let time = NaiveTime::from_hms_nano_opt(hour, minute, second, nanos)?;
    let local = NaiveDateTime::new(date, time);
    Some(Utc.from_utc_datetime(&local) - TimeDelta::seconds(offset_seconds))
}

/// A byte cursor for [`parse_check_stamp`].
struct Cursor<'a>(&'a [u8]);

impl Cursor<'_> {
    fn peek(&self) -> Option<u8> {
        self.0.first().copied()
    }
    fn next(&mut self) -> Option<u8> {
        let (&b, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(b)
    }
    fn byte(&mut self, want: u8) -> Option<()> {
        (self.next()? == want).then_some(())
    }
    fn digits(&mut self, n: usize) -> Option<u32> {
        let mut value = 0;
        for _ in 0..n {
            let d = self.next().filter(u8::is_ascii_digit)?;
            value = value * 10 + u32::from(d - b'0');
        }
        Some(value)
    }
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// `now` as the sidecar holds it: UTC ISO 8601 with a `+00:00` zone and six fraction digits only when there is a
/// fraction (Python's `isoformat()`; finer digits are dropped).
pub(crate) fn check_stamp_text(now: DateTime<Utc>) -> String {
    let mut text = now.format("%Y-%m-%dT%H:%M:%S").to_string();
    let micros = now.timestamp_subsec_micros();
    if micros != 0 {
        text.push_str(&format!(".{micros:06}"));
    }
    text.push_str("+00:00");
    text
}

/// `t` as an HTTP date (`If-Modified-Since`), whole seconds.
pub(crate) fn http_date(t: DateTime<Utc>) -> String {
    t.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

/// A `Last-Modified` value (RFC 1123, RFC 850 or asctime, as HTTP allows; a zone in the first form), or `None`.
pub(crate) fn parse_http_date(text: &str) -> Option<DateTime<Utc>> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(t) = DateTime::parse_from_rfc2822(text) {
        return Some(t.to_utc());
    }
    ["%A, %d-%b-%y %H:%M:%S GMT", "%a %b %e %H:%M:%S %Y"]
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(text, format).ok())
        .map(|naive| Utc.from_utc_datetime(&naive))
}
