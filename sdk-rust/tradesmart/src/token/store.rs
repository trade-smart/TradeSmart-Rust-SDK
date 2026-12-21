//! Reading and writing the token file (contract §6.5): the accepted timestamp forms, the future issue-time refusal,
//! the expiry cap, the owner and mode check under Posix rules, and the atomic owner-only write. The I/O is
//! synchronous: callers run it on `spawn_blocking` or from the blocking client.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveTime, TimeDelta, TimeZone, Utc};
use ring::rand::{SecureRandom, SystemRandom};
use zeroize::Zeroizing;

use crate::auth::{is_sendable_token, next_expiry};
use crate::core::fields::py_strip;
use crate::core::json::parse_json;
use crate::env::Platform;
use crate::environments::{Environment, describe, fold_ascii, login_command, parse_exact};
use crate::error::Error;
use crate::raw::{RawObject, RawValue};
use crate::secret::Secret;
use crate::time_input::IST;
use crate::token::StoredLogin;

/// The longest token file read; a real one is under 1 KiB.
pub(crate) const MAX_PRIVATE_FILE_BYTES: u64 = 64 * 1024;

/// How far `issued_at` may lie ahead of this computer's clock, in seconds.
const ISSUE_SKEW_SECONDS: i64 = 5 * 60;

/// The largest offset read, in minutes (Python's reader accepts any offset under 24 hours).
const MAX_OFFSET_MINUTES: u32 = 24 * 60 - 1;

/// The most random names tried for a temporary file.
#[cfg_attr(
    not(any(test, feature = "cli")),
    allow(
        dead_code,
        reason = "only the login command (feature `cli`) writes the saved login"
    )
)]
const MAX_TEMP_ATTEMPTS: u32 = 100;

/// The problem of an empty file or an entry that is not a regular file (a FIFO, a device, a folder): such an entry
/// is refused before it is opened, so a read never waits on a FIFO.
const EMPTY_OR_NOT_REGULAR: &str = "is empty or not a regular file; delete it and log in again";

/// The problem of a file longer than [`MAX_PRIVATE_FILE_BYTES`].
const TOO_LARGE: &str = "is too large (over 65536 bytes); delete it and log in again";

/// The problem of a file that cannot be read (or is not UTF-8).
const CANNOT_BE_READ: &str = "cannot be read";

/// The saved login at `path`; `Ok(None)` when there is no file (or no folder).
///
/// Every field must be a non-blank string (trimmed); the timestamps must match the accepted form exactly; an
/// `issued_at` more than 5 minutes after `now` refuses the file, and `expires_at` is capped at the first 06:00 IST
/// after `issued_at`, so an edited file cannot extend the token's validity. A token that cannot be sent in a header
/// refuses the file too. Under Posix rules (on a Unix host) a file owned by another user or with any group or other
/// permission bit is refused; on Windows a file whose access list lets other users read it is read with a WARN.
///
/// # Errors
///
/// `Error::Configuration` naming the file and the problem, never its contents.
#[cfg_attr(
    not(any(test, tradesmart_livedriver)),
    allow(
        dead_code,
        reason = "the library reads through `read_login`; the tests and the live-order driver's tap read here"
    )
)]
pub(crate) fn read_token_file(
    path: &Path,
    now: DateTime<Utc>,
    platform: Platform,
    environment: Environment,
) -> Result<Option<StoredLogin>, Error> {
    read_login(path, now, platform, environment).map_err(|refusal| refusal.error)
}

/// Why a token file cannot be used: the error, and whether the file holds the other environment's login (its
/// message already names the login command of the reader's environment, so a caller adds no second login hint,
/// contract §6.8).
pub(crate) struct ReadRefusal {
    pub(crate) error: Error,
    pub(crate) other_environment: bool,
}

impl From<Error> for ReadRefusal {
    fn from(error: Error) -> Self {
        Self {
            error,
            other_environment: false,
        }
    }
}

/// [`read_token_file`], telling the other environment's login apart.
pub(crate) fn read_login(
    path: &Path,
    now: DateTime<Utc>,
    platform: Platform,
    environment: Environment,
) -> Result<Option<StoredLogin>, ReadRefusal> {
    let refuse = |problem: &str| {
        Error::configuration(&format!("the saved login at {} {problem}", path.display()))
    };
    let Some(data) = read_private_file(path, platform, &refuse)? else {
        return Ok(None);
    };
    let tree = parse_json(&data).map_err(|_| refuse("is not valid JSON"))?;
    let RawValue::Object(object) = &tree else {
        return Err(refuse("is not a JSON object").into());
    };
    // The file's environment is checked first (before the other fields, timestamps and expiry), so a login of the
    // other environment is named as such and its content is never judged or shown.
    let Some(held) = file_environment(object) else {
        return Err(refuse("has an invalid 'environment'").into());
    };
    if held != environment {
        return Err(ReadRefusal {
            error: refuse(&format!(
                "is for {}; log in with: {}",
                describe(held),
                login_command(environment)
            )),
            other_environment: true,
        });
    }
    let field = |key: &str| match object.get(key) {
        Some(RawValue::String(text)) if !py_strip(text).is_empty() => Ok(py_strip(text)),
        _ => Err(refuse(&format!("has no usable '{key}'"))),
    };
    let timestamp = |key: &str| {
        parse_token_time(field(key)?).ok_or_else(|| refuse(&format!("has an invalid '{key}'")))
    };
    let issued_at = timestamp("issued_at")?;
    let latest_issue =
        TimeDelta::try_seconds(ISSUE_SKEW_SECONDS).and_then(|skew| now.checked_add_signed(skew));
    if latest_issue.is_some_and(|latest| issued_at > latest) {
        // Otherwise the 06:00 IST cap below, anchored on issued_at, would not bound anything.
        return Err(refuse(
            "has an 'issued_at' in the future (check this computer's clock); log in again",
        )
        .into());
    }
    let mut expires_at = timestamp("expires_at")?.with_timezone(&IST);
    if let Some(limit) = next_expiry(&issued_at) {
        expires_at = expires_at.min(limit);
    }
    let token = field("access_token")?;
    if !is_sendable_token(token) {
        return Err(refuse(
            "has an 'access_token' with characters that cannot be sent (only printable ASCII is allowed); \
             log in again",
        )
        .into());
    }
    let access_token = Secret::new(token);
    let client_id = field("client_id")?.to_owned();
    Ok(Some(StoredLogin {
        client_id,
        access_token,
        issued_at,
        expires_at,
    }))
}

/// The `environment` field of a parsed token file: absent is production; a string is stripped and its ASCII letter case
/// ignored; anything else (another word, a non-string, `null`) is not readable (`None`).
pub(crate) fn file_environment(object: &RawObject) -> Option<Environment> {
    match object.get("environment") {
        None => Some(Environment::Production),
        Some(RawValue::String(text)) => parse_exact(&fold_ascii(py_strip(text))),
        Some(_) => None,
    }
}

/// The environment the token file at `path` holds a login of; `None` when the file is absent or unreadable, is not a
/// JSON object, or has an environment that cannot be read (nothing is judged then).
///
/// Unlike [`read_token_file`] it applies no owner or mode check: whatever its permissions, a file that holds the other
/// environment's login must not be replaced or removed (the check protects the content of a login being used, not a
/// file about to be judged). The read is bounded and never waits on a FIFO.
#[cfg_attr(
    not(any(test, feature = "cli")),
    allow(
        dead_code,
        reason = "only the login command (feature `cli`) judges a file before writing or removing it"
    )
)]
pub(crate) fn token_file_environment(path: &Path) -> Option<Environment> {
    let info = fs::metadata(path).ok()?;
    if !info.is_file() || info.len() > MAX_PRIVATE_FILE_BYTES {
        return None;
    }
    let file = open_for_read(path).ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file() || opened.len() > MAX_PRIVATE_FILE_BYTES {
        return None;
    }
    // The buffer may hold a token: reserved up front (as in `read_private_file`) so a resize leaves no copy behind.
    let mut data = Zeroizing::new(Vec::with_capacity(
        usize::try_from(opened.len().min(MAX_PRIVATE_FILE_BYTES)).unwrap_or(0) + 1,
    ));
    file.take(MAX_PRIVATE_FILE_BYTES + 1)
        .read_to_end(&mut data)
        .ok()?;
    if u64::try_from(data.len()).unwrap_or(u64::MAX) > MAX_PRIVATE_FILE_BYTES {
        return None;
    }
    match parse_json(&data).ok()? {
        RawValue::Object(object) => file_environment(&object),
        _ => None,
    }
}

/// The UTF-8 content of a private file; `Ok(None)` when the file or its folder does not exist. An entry that is
/// empty or not a regular file, or longer than [`MAX_PRIVATE_FILE_BYTES`], is refused by its path before it is
/// opened; under Posix rules the owner and mode are checked on the opened file (so the check and the read see the
/// same file) before anything is read; on Windows an access list that lets other users read the opened file is a
/// WARN (not a refusal: the other SDKs read such a file). `refuse` builds the error of a problem (shared by the token file and the
/// saved-keys file, each with its own error type).
pub(crate) fn read_private_file<E>(
    path: &Path,
    platform: Platform,
    refuse: &dyn Fn(&str) -> E,
) -> Result<Option<Zeroizing<Vec<u8>>>, E> {
    let info = match fs::metadata(path) {
        Ok(info) => info,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(refuse(CANNOT_BE_READ)),
    };
    if !info.is_file() || info.len() == 0 {
        return Err(refuse(EMPTY_OR_NOT_REGULAR));
    }
    if info.len() > MAX_PRIVATE_FILE_BYTES {
        return Err(refuse(TOO_LARGE));
    }
    let file = match open_for_read(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(refuse(CANNOT_BE_READ)),
    };
    let opened = file.metadata().map_err(|_| refuse(CANNOT_BE_READ))?;
    if !opened.is_file() {
        return Err(refuse(EMPTY_OR_NOT_REGULAR));
    }
    #[cfg(unix)]
    if platform == Platform::Posix {
        if let Some(problem) = crate::os::unix::check_owner_only(&opened) {
            return Err(refuse(problem));
        }
    }
    // Windows: the access list of a file another program wrote (or one in a shared folder) is checked, whatever rules
    // are named; a list that lets other users read it is a warning, not a refusal (the other SDKs read such a file).
    #[cfg(windows)]
    if let Some(warning) = access_warning(path, crate::os::windows::readable_by_others(&file)) {
        crate::log::ts_warn!(T_ROOT, crate::log::SafeText::owned(warning));
    }
    #[cfg(not(unix))]
    let _ = platform;
    // Never more than the limit and one byte, even if the file grew after the check above. The buffer holds the
    // token, so it is wiped when dropped; its capacity is reserved up front so no copy is left behind by a resize.
    let mut data = Zeroizing::new(Vec::with_capacity(
        usize::try_from(opened.len().min(MAX_PRIVATE_FILE_BYTES)).unwrap_or(0) + 1,
    ));
    file.take(MAX_PRIVATE_FILE_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|_| refuse(CANNOT_BE_READ))?;
    if u64::try_from(data.len()).unwrap_or(u64::MAX) > MAX_PRIVATE_FILE_BYTES {
        return Err(refuse(TOO_LARGE));
    }
    if data.is_empty() {
        return Err(refuse(EMPTY_OR_NOT_REGULAR));
    }
    if std::str::from_utf8(&data).is_err() {
        return Err(refuse(CANNOT_BE_READ));
    }
    Ok(Some(data))
}

/// Opens `path` for reading; on Unix without waiting (a FIFO swapped in after the path check does not block).
fn open_for_read(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        crate::os::unix::open_no_wait(path)
    }
    #[cfg(not(unix))]
    {
        File::open(path)
    }
}

/// Writes `login` to `path` atomically and owner-only (see [`write_private_file`]). The host's rules always apply
/// (modes on Unix, the owner-only access list on Windows), whatever `platform` the caller names.
///
/// # Errors
///
/// `Error::TradeSmart` naming the file when it cannot be written; no partial or temporary file is left and an
/// existing file is kept as it was.
#[cfg_attr(
    not(any(test, feature = "cli")),
    allow(
        dead_code,
        reason = "only the login command (feature `cli`) writes the saved login"
    )
)]
pub(crate) fn write_token_file(
    path: &Path,
    login: &StoredLogin,
    _platform: Platform,
    environment: Environment,
) -> Result<(), Error> {
    let payload = encode_token_file(login, environment);
    write_private_file(path, payload.as_bytes(), None).map_err(|e| {
        Error::tradesmart(&format!("cannot save the login at {}: {e}", path.display()))
    })
}

/// The file's JSON as Python's `json.dumps` writes it (`", "` and `": "` separators, ASCII only, every other
/// character escaped as `\uXXXX`), with the timestamps at seconds precision and their own offset. The buffer is
/// made once at an upper bound of the size, so it never grows (which would leave a copy of the token in freed
/// memory), and it is wiped when dropped.
#[cfg_attr(
    not(any(test, feature = "cli")),
    allow(
        dead_code,
        reason = "only the login command (feature `cli`) writes the saved login"
    )
)]
pub(crate) fn encode_token_file(
    login: &StoredLogin,
    environment: Environment,
) -> Zeroizing<String> {
    let issued_at = token_time_text(&login.issued_at);
    let expires_at = token_time_text(&login.expires_at);
    let mut out = Zeroizing::new(String::with_capacity(token_file_capacity(
        login,
        environment,
    )));
    out.push('{');
    for (i, (key, value)) in [
        ("client_id", login.client_id.as_str()),
        ("access_token", login.access_token.expose()),
        ("issued_at", issued_at.as_str()),
        ("expires_at", expires_at.as_str()),
    ]
    .into_iter()
    .enumerate()
    {
        if i > 0 {
            out.push_str(", ");
        }
        push_ascii_json_string(&mut out, key);
        out.push_str(": ");
        push_ascii_json_string(&mut out, value);
    }
    if environment == Environment::Sandbox {
        // A sandbox login names itself, last; a production login has no environment field (today's form).
        out.push_str(", ");
        push_ascii_json_string(&mut out, "environment");
        out.push_str(": ");
        push_ascii_json_string(&mut out, environment.as_str());
    }
    out.push('}');
    out
}

/// The bytes of the token file that are not in a value: the braces, the four quoted keys, the four `": "` and three
/// `", "` separators and the values' quotes.
#[cfg_attr(
    not(any(test, feature = "cli")),
    allow(
        dead_code,
        reason = "only the login command (feature `cli`) writes the saved login"
    )
)]
const TOKEN_FILE_FIXED: usize = 2 + 48 + 8 + 6 + 8;

/// The bytes the sandbox's member adds: `, "environment": "sandbox"`.
const SANDBOX_MEMBER: usize = 2 + 13 + 2 + 9;

/// An upper bound of the token file's size: the fixed part and at most 6 bytes per byte of a value (`\u0001` for a
/// control character; a 2- or 4-byte character escapes to at most 3 bytes per byte, a 3-byte one to 2).
#[cfg_attr(
    not(any(test, feature = "cli")),
    allow(
        dead_code,
        reason = "only the login command (feature `cli`) writes the saved login"
    )
)]
fn token_file_capacity(login: &StoredLogin, environment: Environment) -> usize {
    let fixed = match environment {
        Environment::Sandbox => TOKEN_FILE_FIXED + SANDBOX_MEMBER,
        _ => TOKEN_FILE_FIXED,
    };
    let values = [
        login.client_id.len(),
        login.access_token.expose().len(),
        token_time_text(&login.issued_at).len(),
        token_time_text(&login.expires_at).len(),
    ];
    values.iter().fold(fixed, |total, len| {
        total.saturating_add(len.saturating_mul(6))
    })
}

/// Appends `text` as a JSON string holding ASCII only, as Python's `json.dumps` writes it (shared by the token file and
/// the saved-keys file).
#[cfg_attr(
    not(any(test, feature = "cli")),
    allow(
        dead_code,
        reason = "only the login command (feature `cli`) writes the saved login"
    )
)]
pub(crate) fn push_ascii_json_string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units).iter() {
                    // Writing to a String cannot fail.
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
}

/// `t` as the token file writes it: `YYYY-MM-DDTHH:MM:SS±HH:MM` at its own offset, never `Z`.
pub(crate) fn token_time_text<Tz: TimeZone>(t: &DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    t.format("%Y-%m-%dT%H:%M:%S%:z").to_string()
}

/// Reads a token-file timestamp (already trimmed) in the one accepted form: `YYYY-MM-DDTHH:MM:SS`, optionally `.`
/// and 1 to 9 fraction digits (more than 6 truncated to microseconds), then `Z`, `z` or `±HH:MM`. A date or time
/// that does not exist, or an offset of 24 hours or more, is refused.
pub(crate) fn parse_token_time(text: &str) -> Option<DateTime<FixedOffset>> {
    let bytes = text.as_bytes();
    let head = bytes.get(..19)?;
    let mut rest = bytes.get(19..)?;
    let number = |part: &[u8]| -> Option<u32> {
        part.iter().try_fold(0u32, |acc, &c| {
            c.is_ascii_digit().then(|| acc * 10 + u32::from(c - b'0'))
        })
    };
    let [
        y1,
        y2,
        y3,
        y4,
        b'-',
        mo1,
        mo2,
        b'-',
        d1,
        d2,
        b'T',
        h1,
        h2,
        b':',
        mi1,
        mi2,
        b':',
        s1,
        s2,
    ] = *head
    else {
        return None;
    };
    let year = number(&[y1, y2, y3, y4])?;
    let month = number(&[mo1, mo2])?;
    let day = number(&[d1, d2])?;
    let hour = number(&[h1, h2])?;
    let minute = number(&[mi1, mi2])?;
    let second = number(&[s1, s2])?;
    let mut micros = 0u32;
    if let [b'.', after @ ..] = rest {
        let count = after.iter().take_while(|c| c.is_ascii_digit()).count();
        if count == 0 || count > 9 {
            return None;
        }
        let fraction = after.get(..count)?;
        for i in 0..6 {
            micros = micros * 10 + fraction.get(i).map_or(0, |&c| u32::from(c - b'0'));
        }
        rest = after.get(count..)?;
    }
    let offset_seconds = match *rest {
        [b'Z' | b'z'] => 0,
        [sign @ (b'+' | b'-'), oh1, oh2, b':', om1, om2] => {
            let minutes = number(&[oh1, oh2])? * 60 + number(&[om1, om2])?;
            if minutes > MAX_OFFSET_MINUTES {
                return None;
            }
            let seconds = i32::try_from(minutes * 60).ok()?;
            if sign == b'-' { -seconds } else { seconds }
        }
        _ => return None,
    };
    if year == 0 {
        return None;
    }
    let date = NaiveDate::from_ymd_opt(i32::try_from(year).ok()?, month, day)?;
    let time = NaiveTime::from_hms_micro_opt(hour, minute, second, micros)?;
    let offset = FixedOffset::east_opt(offset_seconds)?;
    offset.from_local_datetime(&date.and_time(time)).single()
}

/// The warning to log when the private file at `path` is read, given the outcome of the Windows access-list check
/// (`readable_by_others`), or `None`. Never the file's content, never the error's text.
#[cfg(any(windows, test))]
fn access_warning(path: &Path, readable_by_others: io::Result<bool>) -> Option<String> {
    match readable_by_others {
        Ok(true) => Some(format!(
            "the file {} is not private: other users of this computer can read it (its access list lets Everyone, \
             Users or Authenticated Users read it); restrict it to your user, or delete it and log in again",
            path.display()
        )),
        Ok(false) => None,
        Err(_) => Some(format!(
            "cannot check who can read the file {} (its access list could not be read); make sure only your user \
             can read it",
            path.display()
        )),
    }
}

/// The warning to give before a private file is saved at `path` when its folder exists and group or others can write
/// to it (Unix): they could replace the saved files (the owner check then refuses a planted file, so a login is
/// denied, never swapped). The folder is never changed: it may be shared on purpose, or not the user's (`/tmp` when
/// run as root). `None` when the folder is private, missing (it is created 0700) or on Windows (the files carry their
/// own access list).
#[cfg_attr(
    not(any(test, feature = "cli")),
    allow(
        dead_code,
        reason = "only the login command (feature `cli`) writes the saved login"
    )
)]
pub(crate) fn folder_warning(path: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        let info = fs::metadata(dir).ok().filter(fs::Metadata::is_dir)?;
        (info.permissions().mode() & 0o022 != 0).then(|| {
            format!(
                "Warning: group or others can write to the folder {}: other users of this computer could replace \
                 the saved files; restrict it with chmod 700.",
                dir.display()
            )
        })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// A test seam called with the temporary file's path before the rename.
#[cfg_attr(
    not(any(test, feature = "cli")),
    allow(
        dead_code,
        reason = "only the login command (feature `cli`) writes the saved login"
    )
)]
pub(crate) type AfterTemp<'a> = &'a dyn Fn(&Path) -> io::Result<()>;

/// Writes a private file atomically: a missing folder is created (mode 0700 on Unix), a temporary file
/// `.<name>.<random>.tmp` is created exclusively in that folder (mode 0600 on Unix; on Windows with an owner-only
/// access list given in the create call), written, flushed to disk and renamed over `path`. On failure the temporary
/// file is removed and an existing file is left as it was.
#[cfg_attr(
    not(any(test, feature = "cli")),
    allow(
        dead_code,
        reason = "only the login command (feature `cli`) writes the saved login"
    )
)]
pub(crate) fn write_private_file(
    path: &Path,
    payload: &[u8],
    after_temp: Option<AfterTemp<'_>>,
) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the path names no file"))?;
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    match fs::metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => create_private_dir(dir)?,
        _ => {}
    }
    let (mut file, temp) = create_temp(dir, name)?;
    let mut result = write_temp(&mut file, payload);
    drop(file);
    if result.is_ok() {
        if let Some(hook) = after_temp {
            result = hook(&temp);
        }
    }
    if result.is_ok() {
        result = fs::rename(&temp, path);
    }
    if result.is_err() {
        // Best effort: the original failure is the one reported.
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Creates `dir` and its missing parents; on Unix the folder itself gets mode 0700 whatever the umask.
#[cfg_attr(
    not(any(test, feature = "cli")),
    allow(
        dead_code,
        reason = "only the login command (feature `cli`) writes the saved login"
    )
)]
fn create_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

/// Creates a new temporary file `.<name>.<16 hex digits>.tmp` in `dir`, exclusively: mode 0600 on Unix, the
/// owner-only access list on Windows.
#[cfg_attr(
    not(any(test, feature = "cli")),
    allow(
        dead_code,
        reason = "only the login command (feature `cli`) writes the saved login"
    )
)]
fn create_temp(dir: &Path, name: &std::ffi::OsStr) -> io::Result<(File, PathBuf)> {
    let random = SystemRandom::new();
    let mut last = None;
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let mut bytes = [0u8; 8];
        random
            .fill(&mut bytes)
            .map_err(|_| io::Error::other("no random bytes for the temporary file's name"))?;
        let mut file_name = OsString::from(".");
        file_name.push(name);
        let mut suffix = String::from(".");
        for b in bytes {
            let _ = write!(suffix, "{b:02x}");
        }
        suffix.push_str(".tmp");
        file_name.push(suffix);
        let temp = dir.join(file_name);
        match create_new_private(&temp) {
            Ok(file) => return Ok((file, temp)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::from(io::ErrorKind::AlreadyExists)))
}

/// Creates `path` exclusively, owner-only from its creation. On Windows the access list is read back: a file that is
/// not owner-only (a drive without access lists) is removed and the create fails, naming the folder.
#[cfg_attr(
    not(any(test, feature = "cli")),
    allow(
        dead_code,
        reason = "only the login command (feature `cli`) writes the saved login"
    )
)]
fn create_new_private(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    }
    #[cfg(windows)]
    {
        let file = crate::os::windows::create_owner_only(path)?;
        // A drive without access lists (FAT32, exFAT) creates the file readable by anyone, without an error.
        if let Err(e) = crate::os::windows::verify_owner_only(&file, path) {
            drop(file);
            // Best effort: the refusal is the error reported.
            let _ = fs::remove_file(path);
            return Err(e);
        }
        Ok(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    }
}

/// Sets mode 0600 on the open temporary file on Unix (whatever the umask), then writes `payload` and flushes it to
/// disk.
#[cfg_attr(
    not(any(test, feature = "cli")),
    allow(
        dead_code,
        reason = "only the login command (feature `cli`) writes the saved login"
    )
)]
fn write_temp(file: &mut File, payload: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(payload)?;
    file.sync_all()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use std::path::PathBuf;

    use chrono::{Duration, TimeDelta};

    use super::*;
    use crate::auth::next_expiry;
    use crate::secret::Secret;
    use crate::time_input::IST;

    const TOKEN: &str = "synthetic-token-0001";
    const CLIENT: &str = "SYNTH01";

    fn host() -> Platform {
        Platform::host()
    }

    /// This computer's clock (chrono's `clock` feature is off).
    fn utc_now() -> DateTime<Utc> {
        std::time::SystemTime::now().into()
    }

    fn ist(text: &str) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&IST)
    }

    fn login(token: &str, issued: DateTime<FixedOffset>) -> StoredLogin {
        StoredLogin {
            client_id: CLIENT.to_owned(),
            access_token: Secret::new(token),
            issued_at: issued,
            expires_at: next_expiry(&issued).unwrap(),
        }
    }

    /// A login issued a minute ago (whole seconds), written to `path`.
    fn save_login(path: &Path, token: &str) -> StoredLogin {
        let issued = utc_now() - Duration::minutes(1);
        let issued = DateTime::from_timestamp(issued.timestamp(), 0)
            .unwrap()
            .with_timezone(&IST);
        let l = login(token, issued);
        write_token_file(path, &l, host(), Environment::Production).unwrap();
        l
    }

    /// Writes `content` with mode 0600 (on Unix), as another SDK would.
    fn write_raw(path: &Path, content: &[u8]) {
        std::fs::write(path, content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    fn write_fields(path: &Path, fields: &serde_json::Value) {
        write_raw(path, fields.to_string().as_bytes());
    }

    fn now_text() -> String {
        utc_now()
            .with_timezone(&IST)
            .format("%Y-%m-%dT%H:%M:%S%:z")
            .to_string()
    }

    /// Fails unless `dir` holds exactly `names`.
    fn assert_only_files(dir: &Path, names: &[&str]) {
        let mut got: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        got.sort();
        assert_eq!(got, names, "{}", dir.display());
    }

    fn refused(result: Result<Option<StoredLogin>, Error>) -> Error {
        match result {
            Err(e) => {
                assert!(e.is_configuration(), "{e:?}");
                e
            }
            Ok(login) => panic!("accepted: {login:?}"),
        }
    }

    // ---- read ----

    #[test]
    fn a_missing_file_or_folder_is_no_login() {
        let dir = tempfile::tempdir().unwrap();
        for path in [
            dir.path().join("token.json"),
            dir.path().join("no").join("such").join("token.json"),
        ] {
            assert_eq!(
                read_token_file(&path, utc_now(), host(), Environment::Production).unwrap(),
                None
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn group_or_other_access_is_refused_under_posix_rules() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        save_login(&path, TOKEN);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = refused(read_token_file(
            &path,
            utc_now(),
            Platform::Posix,
            Environment::Production,
        ));
        assert!(err.to_string().contains("unsafe permissions"), "{err}");
        assert!(err.to_string().contains("chmod 600"), "{err}");
        // Under Windows rules the mode bits are not checked.
        assert!(
            read_token_file(&path, utc_now(), Platform::Windows, Environment::Production)
                .unwrap()
                .is_some()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_of_another_user_is_refused() {
        use std::os::unix::fs::chown;
        if crate::os::unix::effective_uid() != 0 {
            return crate::testsupport::cannot_run(
                "only root can give a file away (the Docker gate runs as root)",
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        save_login(&path, TOKEN);
        chown(&path, Some(4242), None).unwrap();
        let err = refused(read_token_file(
            &path,
            utc_now(),
            Platform::Posix,
            Environment::Production,
        ));
        assert!(
            err.to_string().contains("is owned by another user"),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_is_refused_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        let status = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        let err = refused(read_token_file(
            &path,
            utc_now(),
            Platform::Posix,
            Environment::Production,
        ));
        assert!(
            err.to_string().contains("is empty or not a regular file"),
            "{err}"
        );
    }

    /// The judge of a file about to be replaced or removed never waits on a FIFO and reads nothing it cannot bound: a
    /// FIFO, a folder and a file over the size cap are "not judged" (`None`), and the login command refuses nothing.
    #[cfg(unix)]
    #[test]
    fn the_environment_judge_skips_a_fifo_a_folder_and_a_file_over_the_cap() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let production = Environment::Production;

        // The control: a small sandbox file is judged, so the `None`s below are the safeguards' doing.
        let judged = dir.path().join("judged.json");
        write_raw(&judged, br#"{"environment": "sandbox"}"#);
        assert_eq!(token_file_environment(&judged), Some(Environment::Sandbox));

        // A FIFO: the by-path metadata pre-check (not a regular file) stops it before any open, so it returns at
        // once; the non-blocking open behind it is a second guard. A hang is released by opening a writer, then
        // fails the test.
        let fifo = dir.path().join("fifo.json");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        let (sender, receiver) = mpsc::channel();
        let probe = fifo.clone();
        let worker = std::thread::spawn(move || {
            let judged = token_file_environment(&probe);
            let refusal = crate::environments::refuse_save(
                &probe,
                Environment::Production,
                Platform::Posix,
                false,
            );
            let _ = sender.send((judged, refusal));
        });
        match receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(answer) => {
                worker.join().unwrap();
                assert_eq!(answer, (None, None));
            }
            Err(_) => {
                // The escape: a writer lets a blocked reader finish, so the thread ends.
                let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
                let _ = worker.join();
                panic!("the judge waited on a FIFO");
            }
        }

        // A folder at the path.
        let folder = dir.path().join("folder.json");
        std::fs::create_dir(&folder).unwrap();
        assert_eq!(token_file_environment(&folder), None);
        assert_eq!(
            crate::environments::refuse_save(&folder, production, Platform::Posix, false),
            None
        );

        // A file over the cap that would otherwise be judged (a sandbox login padded past the limit).
        let big = dir.path().join("big.json");
        let padding = "x".repeat(usize::try_from(MAX_PRIVATE_FILE_BYTES).unwrap());
        write_raw(
            &big,
            format!(r#"{{"environment": "sandbox", "pad": "{padding}"}}"#).as_bytes(),
        );
        assert!(std::fs::metadata(&big).unwrap().len() > MAX_PRIVATE_FILE_BYTES);
        assert_eq!(token_file_environment(&big), None);
        assert_eq!(
            crate::environments::refuse_save(&big, production, Platform::Posix, false),
            None
        );
        assert_eq!(
            crate::environments::refuse_logout(&big, production, Platform::Posix, false),
            None
        );
    }

    #[test]
    fn the_fields_are_trimmed_and_a_crlf_is_read_fine() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        write_fields(
            &path,
            &serde_json::json!({"client_id": format!(" {CLIENT}\n"), "access_token": format!("{TOKEN}\r\n"),
                "issued_at": now_text(), "expires_at": "2099-01-01T06:00:00+05:30"}),
        );
        let got = read_token_file(&path, utc_now(), host(), Environment::Production)
            .unwrap()
            .unwrap();
        assert_eq!(got.access_token.expose(), TOKEN);
        assert_eq!(got.client_id, CLIENT);
        // A file ending in a line break (CR LF) reads the same.
        let mut text = std::fs::read(&path).unwrap();
        text.extend_from_slice(b"\r\n");
        write_raw(&path, &text);
        assert!(
            read_token_file(&path, utc_now(), host(), Environment::Production)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn an_unsendable_token_is_refused_without_showing_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        for token in [
            "synthetic-tökén-0001",
            "synthetic token-0001",
            "synthetic\ttoken-0001",
        ] {
            write_fields(
                &path,
                &serde_json::json!({"client_id": CLIENT, "access_token": token,
                    "issued_at": now_text(), "expires_at": "2099-01-01T06:00:00+05:30"}),
            );
            let err = refused(read_token_file(
                &path,
                utc_now(),
                host(),
                Environment::Production,
            ));
            let out = format!("{err} {err:?} {err:#?}");
            assert!(!out.contains("-0001"), "{token:?}: {out}");
            assert!(out.contains(path.to_str().unwrap()), "{out}");
            assert!(out.contains("printable ASCII"), "{out}");
        }
    }

    #[test]
    fn unusable_files_are_refused_naming_the_problem() {
        let good = || {
            serde_json::json!({"client_id": CLIENT, "access_token": TOKEN, "issued_at": now_text(),
                "expires_at": "2099-01-01T06:00:00+05:30"})
        };
        let with = |key: &str, value: serde_json::Value| {
            let mut f = good();
            f[key] = value;
            f
        };
        let without = |key: &str| {
            let mut f = good();
            f.as_object_mut().unwrap().remove(key);
            f
        };
        let future = (utc_now() + Duration::minutes(6))
            .format("%Y-%m-%dT%H:%M:%S%:z")
            .to_string();
        let cases: Vec<(&str, Vec<u8>, &str)> = vec![
            ("empty", Vec::new(), "is empty or not a regular file"),
            (
                "not JSON",
                format!("{{{TOKEN}").into_bytes(),
                "is not valid JSON",
            ),
            (
                "not an object",
                format!("[\"{TOKEN}\"]").into_bytes(),
                "is not a JSON object",
            ),
            (
                "invalid UTF-8",
                b"{\"client_id\": \"\xff\"}".to_vec(),
                "cannot be read",
            ),
            (
                "too large",
                format!("{{\"x\": \"{}\"}}", "a".repeat(70_000)).into_bytes(),
                "is too large",
            ),
            (
                "no client id",
                without("client_id").to_string().into_bytes(),
                "has no usable 'client_id'",
            ),
            (
                "blank client id",
                with("client_id", " ".into()).to_string().into_bytes(),
                "has no usable 'client_id'",
            ),
            (
                "numeric token",
                with("access_token", 12.into()).to_string().into_bytes(),
                "has no usable 'access_token'",
            ),
            (
                "no expiry",
                without("expires_at").to_string().into_bytes(),
                "has no usable 'expires_at'",
            ),
            (
                "month 13",
                with("expires_at", "2099-13-01T06:00:00+05:30".into())
                    .to_string()
                    .into_bytes(),
                "has an invalid 'expires_at'",
            ),
            (
                "30 February",
                with("expires_at", "2099-02-30T06:00:00+05:30".into())
                    .to_string()
                    .into_bytes(),
                "has an invalid 'expires_at'",
            ),
            (
                "hour 24",
                with("expires_at", "2099-01-01T24:00:00+05:30".into())
                    .to_string()
                    .into_bytes(),
                "has an invalid 'expires_at'",
            ),
            (
                "second 60",
                with("expires_at", "2099-01-01T06:00:60+05:30".into())
                    .to_string()
                    .into_bytes(),
                "has an invalid 'expires_at'",
            ),
            (
                "year 0",
                with("expires_at", "0000-01-01T06:00:00+05:30".into())
                    .to_string()
                    .into_bytes(),
                "has an invalid 'expires_at'",
            ),
            (
                "offset of 24h",
                with("expires_at", "2099-01-01T06:00:00+24:00".into())
                    .to_string()
                    .into_bytes(),
                "has an invalid 'expires_at'",
            ),
            (
                "non-ASCII digits",
                with("expires_at", "2099-01-01T06:00:0\u{661}+05:30".into())
                    .to_string()
                    .into_bytes(),
                "has an invalid 'expires_at'",
            ),
            (
                "issued in the future",
                with("issued_at", future.into()).to_string().into_bytes(),
                "has an 'issued_at' in the future",
            ),
        ];
        for (name, content, problem) in cases {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("token.json");
            write_raw(&path, &content);
            let err = refused(read_token_file(
                &path,
                utc_now(),
                host(),
                Environment::Production,
            ));
            let want = format!("the saved login at {} {problem}", path.display());
            assert!(
                err.to_string().starts_with(&want),
                "{name}: {err}\nwant {want}"
            );
            let out = format!("{err} {err:?}");
            assert!(!out.contains(TOKEN), "{name}: {out}");
        }
    }

    #[test]
    fn an_issue_time_up_to_five_minutes_ahead_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        write_fields(
            &path,
            &serde_json::json!({"client_id": CLIENT, "access_token": TOKEN,
                "issued_at": "2026-11-10T09:05:00+05:30", "expires_at": "2026-11-11T06:00:00+05:30"}),
        );
        let now = ist("2026-11-10T09:00:00+05:30").to_utc();
        assert!(
            read_token_file(&path, now, host(), Environment::Production)
                .unwrap()
                .is_some()
        );
        let err = refused(read_token_file(
            &path,
            now - TimeDelta::seconds(1),
            host(),
            Environment::Production,
        ));
        assert!(err.to_string().contains("in the future"), "{err}");
    }

    #[test]
    fn a_folder_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        std::fs::create_dir(&path).unwrap();
        let err = refused(read_token_file(
            &path,
            utc_now(),
            host(),
            Environment::Production,
        ));
        assert!(
            err.to_string().contains("is empty or not a regular file"),
            "{err}"
        );
    }

    // ---- write ----

    #[test]
    fn round_trip_with_owner_only_modes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new").join("tradesmart").join("token.json");
        let written = save_login(&path, TOKEN);
        let got = read_token_file(&path, utc_now(), host(), Environment::Production)
            .unwrap()
            .unwrap();
        assert_eq!(got, written);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for (p, want) in [(path.as_path(), 0o600), (path.parent().unwrap(), 0o700)] {
                let mode = std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, want, "{}: mode {mode:o}", p.display());
            }
        }
        assert_only_files(path.parent().unwrap(), &["token.json"]);
    }

    /// An existing folder that group or others can write to (they could replace the saved files) is named, with how
    /// to fix it; read and search bits alone are not. The folder is never changed.
    #[cfg(unix)]
    #[test]
    fn a_folder_others_can_write_to_is_named() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("tradesmart");
        std::fs::create_dir(&folder).unwrap();
        let path = folder.join("token.json");
        for (mode, warned) in [
            (0o700, false),
            (0o755, false),
            (0o750, false),
            (0o770, true),
            (0o702, true),
            (0o777, true),
            (0o1777, true),
        ] {
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
            let got = folder_warning(&path);
            assert_eq!(got.is_some(), warned, "{mode:o}: {got:?}");
            if let Some(text) = got {
                assert_eq!(
                    text,
                    format!(
                        "Warning: group or others can write to the folder {}: other users of this computer could \
                         replace the saved files; restrict it with chmod 700.",
                        folder.display()
                    )
                );
            }
            let now = std::fs::metadata(&folder).unwrap().permissions().mode() & 0o7777;
            assert_eq!(now, mode, "the folder was changed");
        }
        // A folder still to be made is created 0700: nothing to say.
        assert_eq!(
            folder_warning(&dir.path().join("new").join("token.json")),
            None
        );
    }

    /// The read-time warning (Windows): one when others can read the file, one naming the path (never any content
    /// or the error's own text) when the access list cannot be checked, none for a private file.
    #[test]
    fn a_file_whose_access_list_cannot_be_checked_is_warned_about() {
        let path = Path::new("C:/Users/someone/.tradesmart/token.json");
        assert_eq!(access_warning(path, Ok(false)), None);
        let readable = access_warning(path, Ok(true)).unwrap();
        assert!(
            readable.contains("other users of this computer can read it"),
            "{readable}"
        );
        let failed = access_warning(path, Err(io::Error::other("synthetic-detail"))).unwrap();
        assert!(failed.contains(&path.display().to_string()), "{failed}");
        assert!(failed.contains("cannot check who can read"), "{failed}");
        assert!(!failed.contains("synthetic-detail"), "{failed}");
    }

    #[test]
    fn a_missing_folder_needs_no_warning() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            folder_warning(&dir.path().join("a").join("token.json")),
            None
        );
        assert_eq!(folder_warning(&dir.path().join("token.json")), None);
    }

    #[test]
    fn a_write_replaces_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        save_login(&path, "synthetic-old-token");
        save_login(&path, TOKEN);
        let got = read_token_file(&path, utc_now(), host(), Environment::Production)
            .unwrap()
            .unwrap();
        assert_eq!(got.access_token.expose(), TOKEN);
        assert_only_files(dir.path(), &["token.json"]);
    }

    #[test]
    fn the_written_format() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        let issued = ist("2026-11-10T09:15:30.999999+05:30");
        let mut l = login(TOKEN, issued);
        l.client_id = "SYNTHé\"\\".to_owned();
        write_token_file(&path, &l, host(), Environment::Production).unwrap();
        let data = std::fs::read_to_string(&path).unwrap();
        let want = format!(
            "{{\"client_id\": \"SYNTH\\u00e9\\\"\\\\\", \"access_token\": \"{TOKEN}\", \
             \"issued_at\": \"2026-11-10T09:15:30+05:30\", \"expires_at\": \"2026-11-11T06:00:00+05:30\"}}"
        );
        assert_eq!(data, want);
    }

    #[test]
    fn the_writer_escapes_as_python_does() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        let issued = ist("2026-11-10T09:15:30+05:30");
        let mut l = login(TOKEN, issued);
        l.client_id = "S\u{8}\u{c}\u{1}\u{7f}\n\r\t\u{1F600}".to_owned();
        let data = encode_token_file(&l, Environment::Production);
        // U+1F600 as its UTF-16 surrogate pair escapes (built in parts, so the source holds no escape sequence of it).
        let want = [
            r#"{"client_id": "S\b\f\u0001\u007f\n\r\t"#,
            "\\u",
            "d83d",
            "\\u",
            "de00",
            "\", ",
        ]
        .concat();
        assert!(data.starts_with(&want), "{}\nwant prefix {want}", *data);
        write_token_file(&path, &l, host(), Environment::Production).unwrap();
        let got = read_token_file(&path, issued.to_utc(), host(), Environment::Production)
            .unwrap()
            .unwrap();
        assert_eq!(got.client_id, "S\u{8}\u{c}\u{1}\u{7f}\n\r\t\u{1F600}");
    }

    #[test]
    fn the_encoder_never_grows_its_buffer_with_the_token_inside() {
        // A buffer grows (and leaves a copy of the token behind) only when the text outgrows the size it was made
        // with; the worst cases escape every character of the client id (6 bytes for a control character, 12 for
        // one outside the BMP) or of the token (`"` and `\` are visible ASCII).
        let issued = ist("2026-11-10T09:15:30+05:30");
        for (client_id, token) in [
            ("\u{1}".repeat(300), TOKEN.to_owned()),
            ("\u{1F600}".repeat(100), TOKEN.to_owned()),
            ("\u{e9}".repeat(200), TOKEN.to_owned()),
            (String::new(), "\"\\".repeat(500)),
            (CLIENT.to_owned(), TOKEN.to_owned()),
        ] {
            let mut l = login(&token, issued);
            l.client_id = client_id;
            let data = encode_token_file(&l, Environment::Production);
            assert!(
                data.len() <= token_file_capacity(&l, Environment::Production),
                "{} bytes in a buffer of {}",
                data.len(),
                token_file_capacity(&l, Environment::Production)
            );
        }
        // Without escapes the file is the fixed part plus the values, exactly.
        let l = login(TOKEN, issued);
        let values = CLIENT.len() + TOKEN.len() + 2 * "2026-11-10T09:15:30+05:30".len();
        assert_eq!(
            encode_token_file(&l, Environment::Production).len(),
            TOKEN_FILE_FIXED + values
        );
    }

    #[test]
    fn timestamps_are_written_at_their_own_offset() {
        assert_eq!(
            token_time_text(&DateTime::parse_from_rfc3339("2026-11-10T03:45:30.5Z").unwrap()),
            "2026-11-10T03:45:30+00:00"
        );
        assert_eq!(
            token_time_text(&DateTime::parse_from_rfc3339("2026-11-09T22:15:30-05:00").unwrap()),
            "2026-11-09T22:15:30-05:00"
        );
    }

    #[test]
    fn a_failure_after_the_temp_file_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        let seen = std::cell::RefCell::new(PathBuf::new());
        let hook = |temp: &Path| -> io::Result<()> {
            *seen.borrow_mut() = temp.to_path_buf();
            let meta = std::fs::metadata(temp).unwrap();
            assert!(meta.is_file());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(meta.permissions().mode() & 0o777, 0o600);
            }
            Err(io::Error::other("injected failure"))
        };
        let payload = encode_token_file(
            &login(TOKEN, ist("2026-11-10T09:15:30+05:30")),
            Environment::Production,
        );
        let err = write_private_file(&path, payload.as_bytes(), Some(&hook)).unwrap_err();
        assert_eq!(err.to_string(), "injected failure");
        let temp = seen.into_inner();
        assert_eq!(temp.parent(), Some(dir.path()));
        let name = temp.file_name().unwrap().to_str().unwrap();
        let random = name
            .strip_prefix(".token.json.")
            .and_then(|r| r.strip_suffix(".tmp"))
            .unwrap_or_else(|| panic!("temp file {name}"));
        assert!(
            random.len() == 16 && random.bytes().all(|b| b.is_ascii_hexdigit()),
            "{name}"
        );
        assert_only_files(dir.path(), &[]);
    }

    #[test]
    fn a_failure_keeps_the_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        save_login(&path, "synthetic-old-token");
        let hook = |_: &Path| -> io::Result<()> { Err(io::Error::other("injected")) };
        assert!(write_private_file(&path, b"{}", Some(&hook)).is_err());
        let got = read_token_file(&path, utc_now(), host(), Environment::Production)
            .unwrap()
            .unwrap();
        assert_eq!(got.access_token.expose(), "synthetic-old-token");
        assert_only_files(dir.path(), &["token.json"]);
    }

    #[test]
    fn a_rename_failure_removes_the_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("keep"), b"").unwrap();
        let l = login(TOKEN, ist("2026-11-10T09:15:30+05:30"));
        let err = write_token_file(&path, &l, host(), Environment::Production).unwrap_err();
        let out = format!("{err} {err:?}");
        assert!(!out.contains(TOKEN), "{out}");
        assert!(out.contains("cannot save the login at"), "{out}");
        assert_only_files(dir.path(), &["token.json"]);
    }

    #[test]
    fn parse_token_time_accepts_exactly_the_contract_forms() {
        for (text, want) in [
            ("2026-11-10T09:15:30+05:30", "2026-11-10T09:15:30+05:30"),
            ("2026-11-10T03:45:30Z", "2026-11-10T03:45:30+00:00"),
            ("2026-11-10T03:45:30z", "2026-11-10T03:45:30+00:00"),
            ("2026-11-10T03:45:30.1Z", "2026-11-10T03:45:30.100+00:00"),
            (
                "2026-11-10T03:45:30.123456789-05:00",
                "2026-11-10T03:45:30.123456-05:00",
            ),
            ("2026-11-10T03:45:30+23:59", "2026-11-10T03:45:30+23:59"),
        ] {
            let got = parse_token_time(text).unwrap_or_else(|| panic!("{text} refused"));
            assert_eq!(got.to_rfc3339(), want, "{text}");
        }
        for bad in [
            "2026-11-10T09:15:30",
            "2026-11-10",
            "2026-11-10T09:15:30+0530",
            "20261110T091530+05:30",
            "2026-11-10 09:15:30+05:30",
            "2026-11-10t09:15:30+05:30",
            "2026-11-10T09:15+05:30",
            "2026-11-10T03:45:30.1234567890Z",
            "2026-11-10T03:45:30.Z",
            "2026-11-10T03:45:30Z ",
            "+2026-11-10T03:45:30Z",
            "2026-11-10T03:45:30+05:30:00",
            "2026-11-10T03:45:30+24:00",
            "",
        ] {
            assert_eq!(parse_token_time(bad), None, "{bad:?} accepted");
        }
    }
}
