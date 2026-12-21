//! Where a script master is saved (contract §8.1): `<folder>/<EXCH>_symbols.txt`, the folder being
//! `dest_dir` when given, else [`ClientConfig::instruments_dir`], else the user cache folder:
//! `%LOCALAPPDATA%\tradesmart\Cache` (fallback `<home>\AppData\Local\tradesmart\Cache`) under Windows rules, and
//! `$XDG_CACHE_HOME/tradesmart` (an absolute value only; fallback `~/.cache/tradesmart`) under Posix rules, on Linux
//! **and macOS** — the folders of the JavaScript, Java, .NET and Go SDKs, so the files are shared (no `dirs` crate:
//! on macOS its cache folder is `~/Library/Caches`). A leading `~` (alone or before a separator) in `dest_dir` or
//! `instruments_dir` is the home folder; a relative folder is made absolute against the current folder and cleaned
//! lexically. Every variable and folder comes from the injected [`ProcessEnvironment`], so the rules of either platform are
//! tested on any host. Nothing here touches the file system.

use std::path::{Path, PathBuf};

use crate::config::ClientConfig;
use crate::core::fields::py_strip;
use crate::env::{Platform, ProcessEnvironment, env_value};
use crate::error::Error;
use crate::token::{clean, home_relative, local_separators};

/// The SDK's folder name inside the user cache folder.
const CACHE_DIR_NAME: &str = "tradesmart";

/// The script-master folder when no `dest_dir` is given: `config.instruments_dir` (a leading `~` expanded), else the
/// platform's user cache folder; always absolute.
///
/// # Errors
///
/// `Error::Configuration` naming the variable or setting (never its value) when a needed home or current folder is
/// unknown or a path holds a NUL character.
pub(crate) fn resolve_cache_dir(
    env: &dyn ProcessEnvironment,
    config: &ClientConfig,
) -> Result<PathBuf, Error> {
    if let Some(dir) = &config.instruments_dir {
        return expanded_folder(env, dir, "instruments_dir");
    }
    let platform = env.platform();
    let (variable, folder) = match platform {
        Platform::Windows => {
            let folder = match env_value(env, "LOCALAPPDATA") {
                Some(local) => PathBuf::from(local_separators(&local, platform)),
                None => home(env)?.join("AppData").join("Local"),
            };
            ("LOCALAPPDATA", folder.join(CACHE_DIR_NAME).join("Cache"))
        }
        Platform::Posix => {
            let folder = match env_value(env, "XDG_CACHE_HOME").filter(|v| v.starts_with('/')) {
                Some(xdg) => PathBuf::from(xdg),
                None => home(env)?.join(".cache"),
            };
            ("XDG_CACHE_HOME", folder.join(CACHE_DIR_NAME))
        }
    };
    if folder.to_string_lossy().contains('\0') {
        return Err(Error::configuration(&format!(
            "the script master's cache folder ({variable} or the home folder) is not a valid path; fix it, or set \
             instruments_dir"
        )));
    }
    absolute(env, &folder)
}

/// The file of the exchange `code`: in `dest_dir` when given (a leading `~` expanded), else in
/// [`resolve_cache_dir`]'s folder.
///
/// # Errors
///
/// As [`resolve_cache_dir`]; a `dest_dir` holding a NUL character is an `Error::Configuration`.
pub(crate) fn script_master_target(
    env: &dyn ProcessEnvironment,
    config: &ClientConfig,
    code: &str,
    dest_dir: Option<&Path>,
) -> Result<PathBuf, Error> {
    let folder = match dest_dir {
        Some(dir) => expanded_folder(env, dir, "dest_dir")?,
        None => resolve_cache_dir(env, config)?,
    };
    Ok(folder.join(format!("{code}_symbols.txt")))
}

/// `folder` (named `setting` in errors) with a leading `~` expanded, made absolute.
fn expanded_folder(
    env: &dyn ProcessEnvironment,
    folder: &Path,
    setting: &str,
) -> Result<PathBuf, Error> {
    if folder.to_string_lossy().contains('\0') {
        return Err(Error::configuration(&format!(
            "{setting} is not a valid path"
        )));
    }
    let path = match folder.to_str() {
        Some(text) => {
            let text = local_separators(text, env.platform());
            match home_relative(&text) {
                Some(rest) => home(env)?.join(rest),
                None => PathBuf::from(text),
            }
        }
        // Not Unicode: used as given.
        None => folder.to_path_buf(),
    };
    absolute(env, &path)
}

/// The home folder, or `Error::Configuration` naming its variable when it is unknown.
fn home(env: &dyn ProcessEnvironment) -> Result<PathBuf, Error> {
    let platform = env.platform();
    let home = env.home_dir().and_then(|home| match home.to_str() {
        Some(text) => {
            let text = py_strip(text);
            (!text.is_empty() && !text.contains('\0'))
                .then(|| PathBuf::from(local_separators(text, platform)))
        }
        None => Some(home),
    });
    home.ok_or_else(|| {
        let variable = match platform {
            Platform::Windows => "USERPROFILE",
            Platform::Posix => "HOME",
        };
        Error::configuration(&format!(
            "cannot find the home folder for the script master: {variable} is not set; set it, or set \
             instruments_dir"
        ))
    })
}

/// `path` made absolute against the environment's current folder and cleaned lexically.
fn absolute(env: &dyn ProcessEnvironment, path: &Path) -> Result<PathBuf, Error> {
    if path.is_absolute() {
        return Ok(clean(path));
    }
    let cwd = env.cwd();
    if cwd.as_os_str().is_empty() {
        return Err(Error::configuration(
            "cannot find the current folder to complete the script master's relative folder; set \
             instruments_dir to a full path",
        ));
    }
    Ok(clean(&cwd.join(path)))
}
