//! The App Key and Secret key saved per client id by the login command (contract §6.7), shared with the other SDKs'
//! login commands: `credentials.json` in the folder of the token file, holding
//! `{"version": 1, "clients": {"<client id>": {"app_key": "...", "secret_key": "..."}}}`. An entry may hold one key
//! only; client ids match ignoring case. The file is read and written like the token file
//! ([`read_private_file`], [`write_private_file`]: folder 0700 and file 0600, atomic replace, under Posix rules a
//! file of another user or open to group or others refused; on a Windows host an owner-only access list). The text
//! written is what Python's `json.dumps(..., indent=2)` writes, keys in the order Python's dictionaries keep them, so
//! the SDKs read and rewrite one another's files byte for byte; fields this format does not know are dropped on a
//! rewrite, as Python does.
//!
//! Not encrypted: whoever can read the file can read the keys. No locking: two saves at the same moment may lose one
//! entry (the last write wins). Nothing here logs; errors name the file, never its contents, and [`SavedKeys`] never
//! shows a key. The I/O is synchronous: the login command calls it from its own thread.

#![cfg_attr(
    not(any(test, feature = "cli")),
    allow(
        dead_code,
        reason = "only the login command (feature `cli`) reads and writes the saved keys"
    )
)]

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rust_decimal::Decimal;
use zeroize::{Zeroize, Zeroizing};

use crate::core::decimal::parse_decimal_text;
use crate::core::fields::py_strip;
use crate::core::json::parse_json;
use crate::env::Platform;
use crate::environments::Environment;
use crate::raw::RawValue;
use crate::secret::Secret;
use crate::token::store::{
    AfterTemp, push_ascii_json_string, read_private_file, write_private_file,
};

/// The saved-keys file's name, beside the token file.
pub(crate) const KEY_FILE_NAME: &str = "credentials.json";

/// The name ending of another environment's saved keys (`<env>-credentials.json`).
const OTHER_ENVIRONMENT_SUFFIX: &str = "-credentials.json";

/// The most symbolic links followed to find the file a link names.
const MAX_LINK_HOPS: usize = 40;

/// The problem of a file that is not a JSON object with a `version`.
const FOREIGN: &str = "the file is not a saved-keys file of this SDK";

/// The problem of a `version` other than 1.
const UNKNOWN_VERSION: &str = "the saved keys use a format this version of the SDK does not know";

/// The problem of a `clients` value or an entry of the wrong shape.
const UNEXPECTED: &str = "the saved keys are not in the expected format";

/// The text before the entries (`json.dumps(..., indent=2)`).
const HEADER: &str = "{\n  \"version\": 1,\n  \"clients\": {\n";

/// The text after the entries.
const FOOTER: &str = "\n  }\n}";

/// An upper bound of the bytes of one entry that are not in a value: the `",\n"` before it, the indents, the quotes,
/// the separators and braces, and both field names with theirs (61 exactly).
const ENTRY_FIXED: usize = 80;

/// The keys saved for one client id; either may be `None` (not saved). `Debug` shows `***` for a saved key, never
/// the key.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct SavedKeys {
    /// The App Key.
    pub(crate) app_key: Option<String>,
    /// The Secret key.
    pub(crate) secret_key: Option<Secret>,
}

impl fmt::Debug for SavedKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SavedKeys")
            .field("app_key", &Mask(self.app_key.is_some()))
            .field("secret_key", &Mask(self.secret_key.is_some()))
            .finish()
    }
}

/// `***` for a saved key, `None` for none.
struct Mask(bool);

impl fmt::Debug for Mask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0 { "***" } else { "None" })
    }
}

/// A saved-keys file that exists but cannot be used (unreadable, corrupt, foreign, unsafe or unwritable), or keys
/// that cannot be saved. Its text, `<path>: <why>`, names the file and the problem, never the file's contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeyFileError {
    /// The file.
    pub(crate) path: PathBuf,
    /// The problem.
    pub(crate) why: String,
}

impl KeyFileError {
    fn new(path: &Path, why: &str) -> Self {
        Self {
            path: path.to_path_buf(),
            why: why.to_owned(),
        }
    }
}

impl fmt::Display for KeyFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.why)
    }
}

impl std::error::Error for KeyFileError {}

/// One client id's saved keys, trimmed; at least one is set.
struct KeyEntry {
    /// The client id, trimmed.
    id: String,
    /// The App Key.
    app: Option<String>,
    /// The Secret key.
    secret: Option<Secret>,
    /// The entry lists `secret_key` before `app_key` (Python's `dict.update` appended the app key to an entry that
    /// held only a secret key). A read entry lists the app key first, as Python builds it.
    secret_first: bool,
}

impl KeyEntry {
    /// Adds the keys given, as Python's `dict.update` with the app key first: a key already held is replaced in its
    /// place, a new one is appended.
    fn update(&mut self, app: Option<String>, secret: Option<Secret>) {
        if let Some(app) = app {
            if self.app.is_none() && self.secret.is_some() {
                self.secret_first = true;
            }
            self.app = Some(app);
        }
        if let Some(secret) = secret {
            self.secret = Some(secret);
        }
    }
}

/// The sandbox's saved-keys file name, never `credentials.json`.
pub(crate) const SANDBOX_KEY_FILE_NAME: &str = "sandbox-credentials.json";

/// The saved-keys file name of `environment`.
pub(crate) const fn key_file_name(environment: Environment) -> &'static str {
    match environment {
        Environment::Production => KEY_FILE_NAME,
        Environment::Sandbox => SANDBOX_KEY_FILE_NAME,
    }
}

/// The environment whose saved-keys file `path` is, by its own name: `sandbox-credentials.json` (letter case ignored)
/// is the sandbox's, every other name the production's.
fn key_file_environment(path: &Path) -> Environment {
    if path.file_name().is_some_and(|name| {
        name.to_string_lossy()
            .eq_ignore_ascii_case(SANDBOX_KEY_FILE_NAME)
    }) {
        Environment::Sandbox
    } else {
        Environment::Production
    }
}

/// The saved-keys file of `environment` in the folder of `token_file`: `credentials.json` in production,
/// `sandbox-credentials.json` in the sandbox.
pub(crate) fn key_file_path(token_file: &Path, environment: Environment) -> PathBuf {
    let name = key_file_name(environment);
    token_file
        .parent()
        .map_or_else(|| PathBuf::from(name), |dir| dir.join(name))
}

/// The keys saved for `client_id` (case ignored; the first match in file order); `Ok(None)` when there is no file
/// or no entry.
///
/// # Errors
///
/// [`KeyFileError`] for an unusable file.
pub(crate) fn read_saved_keys(
    path: &Path,
    client_id: &str,
    platform: Platform,
) -> Result<Option<SavedKeys>, KeyFileError> {
    let entries = load_key_file(path, platform)?;
    Ok(entries
        .into_iter()
        .find(|e| same_client_id(&e.id, client_id))
        .map(|e| SavedKeys {
            app_key: e.app,
            secret_key: e.secret,
        }))
}

/// The client ids with saved keys, sorted by code point (Python's `sorted`); none when there is no file.
///
/// # Errors
///
/// [`KeyFileError`] for an unusable file.
pub(crate) fn saved_client_ids(
    path: &Path,
    platform: Platform,
) -> Result<Vec<String>, KeyFileError> {
    let mut ids: Vec<String> = load_key_file(path, platform)?
        .into_iter()
        .map(|e| e.id)
        .collect();
    // The byte order of UTF-8 is the code-point order.
    ids.sort_unstable();
    Ok(ids)
}

/// Saves the keys given for `client_id`; other client ids' entries and a key not given are kept. Every entry spelt
/// differently (letter case) is merged into one under `client_id`'s spelling, added last, as Python does. The client
/// id and the keys are trimmed; a blank key counts as not given. The file is always written with this host's rules
/// (on Windows the owner-only access list), whatever `platform` is: `platform` only chooses the rules the existing
/// file is read with.
///
/// # Errors
///
/// [`KeyFileError`] when there is nothing to save or the client id is blank (nothing is written), for an unusable
/// existing file (it is never overwritten) and when the file cannot be written (an existing file is kept as it was).
pub(crate) fn save_keys(
    path: &Path,
    client_id: &str,
    keys: &SavedKeys,
    platform: Platform,
) -> Result<(), KeyFileError> {
    let given_app = keys
        .app_key
        .as_deref()
        .map(py_strip)
        .filter(|text| !text.is_empty());
    let given_secret = keys
        .secret_key
        .as_ref()
        .map(|secret| py_strip(secret.expose()))
        .filter(|text| !text.is_empty());
    if given_app.is_none() && given_secret.is_none() {
        return Err(KeyFileError::new(
            path,
            "nothing to save: give an app key and/or a secret key",
        ));
    }
    let id = py_strip(client_id);
    if id.is_empty() {
        return Err(KeyFileError::new(
            path,
            "nothing to save: the client id is blank",
        ));
    }
    let entries = load_key_file(path, platform)?;
    let mut merged = KeyEntry {
        id: id.to_owned(),
        app: None,
        secret: None,
        secret_first: false,
    };
    let mut kept = Vec::with_capacity(entries.len() + 1);
    for entry in entries {
        if same_client_id(&entry.id, id) {
            merged.update(entry.app, entry.secret);
        } else {
            kept.push(entry);
        }
    }
    merged.update(given_app.map(str::to_owned), given_secret.map(Secret::new));
    kept.push(merged);
    write_key_file(path, &kept, None)
}

/// Removes the keys of `client_id` (every entry matching it ignoring case); `false` when none were saved. The file
/// is deleted when no entry is left.
///
/// # Errors
///
/// [`KeyFileError`] for an unusable file (it is not changed) and when the file cannot be written or deleted.
pub(crate) fn forget_keys(
    path: &Path,
    client_id: &str,
    platform: Platform,
) -> Result<bool, KeyFileError> {
    let mut entries = load_key_file(path, platform)?;
    let before = entries.len();
    entries.retain(|e| !same_client_id(&e.id, client_id));
    if entries.len() == before {
        return Ok(false);
    }
    if entries.is_empty() {
        return match fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(e) => Err(KeyFileError::new(
                path,
                &format!("the saved keys cannot be deleted: {e}"),
            )),
        };
    }
    write_key_file(path, &entries, None).map(|()| true)
}

/// Removes the whole file, whatever it holds (a link is removed, not its target); `false` when there was none.
///
/// # Errors
///
/// [`KeyFileError`] for a folder at `path` (it is not removed) and when the file cannot be deleted.
pub(crate) fn delete_key_file(path: &Path) -> Result<bool, KeyFileError> {
    let cannot =
        |e: io::Error| KeyFileError::new(path, &format!("the saved keys cannot be deleted: {e}"));
    let info = match fs::symlink_metadata(path) {
        Ok(info) => info,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(cannot(e)),
    };
    if info.is_dir() {
        return Err(KeyFileError::new(
            path,
            "the saved keys are a folder, not a file",
        ));
    }
    fs::remove_file(path).map_err(cannot)?;
    Ok(true)
}

// ---- read ----

/// Every entry in file order (none when there is no file), each with one or both keys, trimmed. Two ids equal once
/// trimmed: the later entry wins at the first one's place, as in a Python dictionary.
fn load_key_file(path: &Path, platform: Platform) -> Result<Vec<KeyEntry>, KeyFileError> {
    let refuse = |why: &str| KeyFileError::new(path, why);
    if let Some(err) = other_environment_link(path, key_file_environment(path)) {
        return Err(err);
    }
    let Some(data) = read_private_file(path, platform, &|problem: &str| {
        refuse(&format!("the file {problem}"))
    })?
    else {
        return Ok(Vec::new());
    };
    let mut tree = parse_json(&data).map_err(|_| refuse("the saved keys are not valid JSON"))?;
    let entries = entries_of(&tree).map_err(refuse);
    wipe_strings(&mut tree);
    entries
}

/// The entries of a parsed file, or the problem.
fn entries_of(tree: &RawValue) -> Result<Vec<KeyEntry>, &'static str> {
    let RawValue::Object(document) = tree else {
        return Err(FOREIGN);
    };
    let version = document.get("version").ok_or(FOREIGN)?;
    if !is_version_one(version) {
        return Err(UNKNOWN_VERSION);
    }
    let Some(RawValue::Object(clients)) = document.get("clients") else {
        return Err(UNEXPECTED);
    };
    let mut entries: Vec<KeyEntry> = Vec::with_capacity(clients.len());
    for (raw_id, value) in clients.iter() {
        let id = py_strip(raw_id);
        let RawValue::Object(fields) = value else {
            return Err(UNEXPECTED);
        };
        if id.is_empty() {
            return Err(UNEXPECTED);
        }
        let field = |name: &str| match fields.get(name) {
            None | Some(RawValue::Null) => Ok(None),
            Some(RawValue::String(text)) if !py_strip(text).is_empty() => Ok(Some(py_strip(text))),
            Some(_) => Err(UNEXPECTED),
        };
        let app = field("app_key")?;
        let secret = field("secret_key")?;
        if app.is_none() && secret.is_none() {
            return Err(UNEXPECTED);
        }
        let entry = KeyEntry {
            id: id.to_owned(),
            app: app.map(str::to_owned),
            secret: secret.map(Secret::new),
            secret_first: false,
        };
        match entries.iter_mut().find(|e| e.id == entry.id) {
            Some(slot) => *slot = entry,
            None => entries.push(entry),
        }
    }
    Ok(entries)
}

/// Whether a JSON value is a number equal to 1 (`1`, `1.0`, `1e0`), as the other SDKs compare it; a boolean or a
/// string is not.
fn is_version_one(value: &RawValue) -> bool {
    matches!(value, RawValue::Number(number) if parse_decimal_text(number.as_str()) == Some(Decimal::ONE))
}

/// Overwrites every string value of the parsed file (the keys among them) before it is dropped.
fn wipe_strings(value: &mut RawValue) {
    match value {
        RawValue::String(text) => text.zeroize(),
        RawValue::Array(items) => items.iter_mut().for_each(wipe_strings),
        RawValue::Object(object) => object.iter_mut().for_each(|(_, v)| wipe_strings(v)),
        RawValue::Null | RawValue::Bool(_) | RawValue::Number(_) => {}
    }
}

/// Why the saved-keys file at `path`, the file of `environment`, must not be used: it is a symbolic link that leads,
/// through any chain of links (a
/// dangling one too), to another environment's saved keys: `credentials.json` (from the sandbox) or a `*-credentials.json`
/// that is not `environment`'s own name (any letter case);
/// `None` otherwise, a link to any other name included (it is followed). Every read and write checks it first; the
/// login command also runs it on its own, before anything else. Nothing is read or written.
pub(crate) fn other_environment_link(
    path: &Path,
    environment: Environment,
) -> Option<KeyFileError> {
    let name = linked_file_name(path)?;
    let name = name.to_string_lossy();
    let folded = name.to_lowercase();
    let own = key_file_name(environment);
    (folded != own && (folded == KEY_FILE_NAME || folded.ends_with(OTHER_ENVIRONMENT_SUFFIX))).then(|| {
        KeyFileError::new(
            path,
            &format!(
                "the file is a link to another environment's saved keys ({name}); remove the link (each \
                 environment keeps its own keys)"
            ),
        )
    })
}

/// The name of the file `path` finally names when `path` is a symbolic link, following links (a dangling one too) as
/// far as they go; `None` when `path` is not a link.
fn linked_file_name(path: &Path) -> Option<OsString> {
    let mut current = path.to_path_buf();
    let mut linked = false;
    for _ in 0..MAX_LINK_HOPS {
        let is_link =
            fs::symlink_metadata(&current).is_ok_and(|info| info.file_type().is_symlink());
        if !is_link {
            break;
        }
        let Ok(target) = fs::read_link(&current) else {
            break;
        };
        current = match current.parent() {
            Some(dir) if !target.is_absolute() => dir.join(target),
            _ => target,
        };
        linked = true;
    }
    if linked {
        current.file_name().map(ToOwned::to_owned)
    } else {
        None
    }
}

/// Whether two client ids are equal once trimmed, ignoring letter case (close to Python's `casefold`; both agree on
/// ASCII ids, TradeSmart's).
fn same_client_id(a: &str, b: &str) -> bool {
    fold_client_id(a) == fold_client_id(b)
}

fn fold_client_id(id: &str) -> String {
    py_strip(id).to_uppercase().to_lowercase()
}

// ---- write ----

/// Writes the entries atomically with this host's rules (see [`save_keys`]). `after_temp` is the test seam of
/// [`write_private_file`]; `None` in the SDK.
fn write_key_file(
    path: &Path,
    entries: &[KeyEntry],
    after_temp: Option<AfterTemp<'_>>,
) -> Result<(), KeyFileError> {
    let payload = encode_key_file(entries);
    write_private_file(path, payload.as_bytes(), after_temp)
        .map_err(|e| KeyFileError::new(path, &format!("the saved keys cannot be written: {e}")))
}

/// The file in the layout of Python's `json.dumps({"version": 1, "clients": ...}, indent=2)`: a 2-space indent,
/// `": "` and `","` separators, entries in their order, ASCII only (other characters escaped as `\uXXXX`), no
/// trailing newline. There is always at least one entry (a file left without one is deleted). The buffer is made
/// once at an upper bound of the size, so it never grows (which would leave a copy of a key in freed memory), and it
/// is wiped when dropped.
fn encode_key_file(entries: &[KeyEntry]) -> Zeroizing<String> {
    let mut out = Zeroizing::new(String::with_capacity(key_file_capacity(entries)));
    out.push_str(HEADER);
    for (i, entry) in entries.iter().enumerate() {
        if i > 0 {
            out.push_str(",\n");
        }
        out.push_str("    ");
        push_ascii_json_string(&mut out, &entry.id);
        out.push_str(": {\n");
        let app = ("app_key", entry.app.as_deref());
        let secret = ("secret_key", entry.secret.as_ref().map(Secret::expose));
        let fields = if entry.secret_first {
            [secret, app]
        } else {
            [app, secret]
        };
        let mut first = true;
        for (name, value) in fields {
            let Some(value) = value else {
                continue;
            };
            if !first {
                out.push_str(",\n");
            }
            first = false;
            out.push_str("      ");
            push_ascii_json_string(&mut out, name);
            out.push_str(": ");
            push_ascii_json_string(&mut out, value);
        }
        out.push_str("\n    }");
    }
    out.push_str(FOOTER);
    out
}

/// An upper bound of the file's size: the fixed parts and at most 6 bytes per byte of a value (`\u0001` for a
/// control character; a 2- or 4-byte character escapes to at most 3 bytes per byte, a 3-byte one to 2).
fn key_file_capacity(entries: &[KeyEntry]) -> usize {
    entries
        .iter()
        .fold(HEADER.len() + FOOTER.len(), |total, entry| {
            let values = entry.id.len()
                + entry.app.as_ref().map_or(0, String::len)
                + entry.secret.as_ref().map_or(0, |s| s.expose().len());
            total
                .saturating_add(ENTRY_FIXED)
                .saturating_add(values.saturating_mul(6))
        })
}

#[cfg(test)]
#[path = "keys_tests.rs"]
mod tests;
