//! The per-user token file shared by every TradeSmart SDK (contract §6.5 and §13), so a login made with any SDK's
//! login command serves all of them: its location ([`resolve_token_path`]), its content ([`StoredLogin`]) and, in
//! [`store`], reading and writing it. Messages name the file, never its contents.

pub(crate) mod keys;
pub(crate) mod store;

use std::path::{Component, MAIN_SEPARATOR, MAIN_SEPARATOR_STR, Path, PathBuf};

use chrono::{DateTime, FixedOffset};

use crate::auth::AccessToken;
use crate::core::fields::py_strip;
use crate::env::{Platform, ProcessEnvironment, env_value, tradesmart_value};
use crate::environments::{Environment, variables_for};
use crate::error::Error;
use crate::secret::Secret;
use crate::time_input::IST;

/// The variable that overrides the token file's location.
#[cfg(any(test, tradesmart_livedriver))]
pub(crate) const TOKEN_FILE_VAR: &str = "TRADESMART_TOKEN_FILE";

/// The content of the token file. `Debug` shows `***` for the token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredLogin {
    /// The client id the login is for.
    pub(crate) client_id: String,
    /// The access token.
    pub(crate) access_token: Secret,
    /// When the token was issued, at the offset it was written with.
    pub(crate) issued_at: DateTime<FixedOffset>,
    /// When the token expires (read: capped at the first 06:00 IST after `issued_at`, at +05:30).
    pub(crate) expires_at: DateTime<FixedOffset>,
}

impl StoredLogin {
    /// The login's token, with the stored (already capped) expiry.
    pub(crate) fn token(&self) -> AccessToken {
        AccessToken::until(
            self.access_token.clone(),
            self.issued_at.to_utc(),
            self.expires_at.with_timezone(&IST),
        )
    }
}

/// Where the token file lives (absolute). `TRADESMART_TOKEN_FILE` is stripped (blank counts as unset), a leading `~`
/// (alone or followed by a separator) is the home folder, and a relative path is made absolute against
/// [`ProcessEnvironment::cwd`] and cleaned lexically (a symbolic link is not resolved: its own path is used). Otherwise
/// `%APPDATA%\tradesmart\token.json` under Windows rules (fallback `<home>\AppData\Roaming`) and
/// `$XDG_CONFIG_HOME/tradesmart/token.json` elsewhere (fallback `~/.config`). Under Windows rules a backslash is a
/// separator on any host.
///
/// # Errors
///
/// `Error::Configuration` naming the variable (never its value) when a needed home or current folder is unknown or
/// the path holds a NUL character.
pub(crate) fn resolve_token_path(
    env: &dyn ProcessEnvironment,
    environment: Environment,
) -> Result<PathBuf, Error> {
    let token_file_var = variables_for(environment).token_file;
    let platform = env.platform();
    if let Some(value) = tradesmart_value(env, token_file_var)? {
        if value.contains('\0') {
            return Err(Error::configuration(&format!(
                "{token_file_var} is not a valid path; set it to the token file's path"
            )));
        }
        let text = local_separators(&value, platform);
        let path = match home_relative(&text) {
            Some(rest) => home_folder(env, token_file_var)?.join(rest),
            None => PathBuf::from(text),
        };
        return absolute_path(env, &path, token_file_var);
    }
    default_token_path(env, environment)
}

/// The per-user default token file of `environment`, whatever its token file variable says: `token.json`, or
/// `sandbox-token.json`, in the per-user folder of [`resolve_token_path`].
///
/// # Errors
///
/// As [`resolve_token_path`] for the folder.
pub(crate) fn default_token_path(
    env: &dyn ProcessEnvironment,
    environment: Environment,
) -> Result<PathBuf, Error> {
    let token_file_var = variables_for(environment).token_file;
    let platform = env.platform();
    let variable = match platform {
        Platform::Windows => "APPDATA",
        Platform::Posix => "XDG_CONFIG_HOME",
    };
    let folder = match env_value(env, variable) {
        Some(folder) => PathBuf::from(local_separators(&folder, platform)),
        None => {
            let home = home_folder(env, token_file_var)?;
            match platform {
                Platform::Windows => home.join("AppData").join("Roaming"),
                Platform::Posix => home.join(".config"),
            }
        }
    };
    if folder.to_string_lossy().contains('\0') {
        return Err(Error::configuration(&format!(
            "the token file's folder ({variable} or the home folder) is not a valid path; fix it, or set \
             {token_file_var} to the token file's full path"
        )));
    }
    absolute_path(
        env,
        &folder
            .join("tradesmart")
            .join(default_token_file_name(environment)),
        token_file_var,
    )
}

/// The default file name of `environment`'s saved login: `token.json`, or `sandbox-token.json` (in the folder of
/// the production default, whatever `TRADESMART_TOKEN_FILE` says).
pub(crate) const fn default_token_file_name(environment: Environment) -> &'static str {
    match environment {
        Environment::Production => "token.json",
        Environment::Sandbox => "sandbox-token.json",
    }
}

/// The rest of `text` after a leading `~` that stands alone or is followed by a separator (`/`, or this host's
/// separator), without its leading separators; `None` when `text` does not start so (`~user` is a plain name).
pub(crate) fn home_relative(text: &str) -> Option<&str> {
    let rest = text.strip_prefix('~')?;
    let is_separator = |c: char| c == '/' || c == MAIN_SEPARATOR;
    if rest.is_empty() || rest.starts_with(is_separator) {
        Some(rest.trim_start_matches(is_separator))
    } else {
        None
    }
}

/// The home folder, or `Error::Configuration` naming its variable when it is unknown.
fn home_folder(env: &dyn ProcessEnvironment, token_file_var: &str) -> Result<PathBuf, Error> {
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
            "cannot find the home folder: {variable} is not set; set it, or set {token_file_var} to the token \
             file's path"
        ))
    })
}

/// A Windows path with this host's separator, so the Windows rules also run (in tests) on a host whose separator is
/// `/`. It changes nothing on Windows itself or under Posix rules.
pub(crate) fn local_separators(text: &str, platform: Platform) -> String {
    if platform == Platform::Windows && MAIN_SEPARATOR != '\\' {
        text.replace('\\', MAIN_SEPARATOR_STR)
    } else {
        text.to_owned()
    }
}

/// `path` made absolute against the environment's current folder and cleaned lexically (a symbolic link is never
/// resolved). A path rooted without a drive takes the current folder's drive on Windows.
fn absolute_path(
    env: &dyn ProcessEnvironment,
    path: &Path,
    token_file_var: &str,
) -> Result<PathBuf, Error> {
    if path.is_absolute() {
        return Ok(clean(path));
    }
    let cwd = env.cwd();
    if cwd.as_os_str().is_empty() {
        return Err(Error::configuration(&format!(
            "cannot find the current folder to complete the token file's relative path; set {token_file_var} \
             to the token file's full path"
        )));
    }
    Ok(clean(&cwd.join(path)))
}

/// `path` without `.` parts and with each `..` removing the part before it (lexically, as Python's `abspath` and
/// Go's `filepath.Clean` do); a `..` at the root is dropped.
pub(crate) fn clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(".."),
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::env::Platform;
    use crate::testsupport::{FakeEnv, test_env};

    fn path_of(env: &FakeEnv) -> PathBuf {
        resolve_token_path(env, Environment::Production)
            .unwrap_or_else(|e| panic!("resolve_token_path: {e}"))
    }

    fn text(p: &Path) -> String {
        p.to_str().unwrap().to_owned()
    }

    #[test]
    fn from_the_variable() {
        let mut env = test_env();
        let root = env.root().to_path_buf();
        let home = env.home();
        let cwd = env.cwd();
        let sep = std::path::MAIN_SEPARATOR;
        for (name, value, want) in [
            (
                "absolute",
                text(&root.join("a").join("tok.json")),
                root.join("a").join("tok.json"),
            ),
            (
                "stripped",
                format!(" \t{}\n", text(&root.join("tok.json"))),
                root.join("tok.json"),
            ),
            ("home", format!("~{sep}tok.json"), home.join("tok.json")),
            (
                "home with a slash",
                "~/tok.json".to_owned(),
                home.join("tok.json"),
            ),
            ("home alone", "~".to_owned(), home.clone()),
            (
                "relative",
                text(&Path::new("sub").join("tok.json")),
                cwd.join("sub").join("tok.json"),
            ),
            (
                "relative with dots",
                text(&Path::new("sub").join("..").join(".").join("tok.json")),
                cwd.join("tok.json"),
            ),
            (
                "tilde in the middle",
                text(&Path::new("a~").join("tok.json")),
                cwd.join("a~").join("tok.json"),
            ),
            ("tilde of a user", "~user".to_owned(), cwd.join("~user")),
        ] {
            env.set(TOKEN_FILE_VAR, &value);
            assert_eq!(path_of(&env), want, "{name}");
        }
    }

    #[test]
    fn posix_defaults() {
        let mut env = test_env();
        env.set_platform(Platform::Posix);
        env.remove(TOKEN_FILE_VAR);
        let xdg = env.root().join("config");
        assert_eq!(path_of(&env), xdg.join("tradesmart").join("token.json"));
        env.set(TOKEN_FILE_VAR, "  ");
        env.set("XDG_CONFIG_HOME", " \t");
        assert_eq!(
            path_of(&env),
            env.home()
                .join(".config")
                .join("tradesmart")
                .join("token.json"),
            "blank variables count as unset"
        );
        env.remove("XDG_CONFIG_HOME");
        assert_eq!(
            path_of(&env),
            env.home()
                .join(".config")
                .join("tradesmart")
                .join("token.json")
        );
    }

    #[test]
    fn windows_defaults() {
        let mut env = test_env();
        env.set_platform(Platform::Windows);
        env.remove(TOKEN_FILE_VAR);
        assert_eq!(
            path_of(&env),
            env.root()
                .join("appdata")
                .join("tradesmart")
                .join("token.json")
        );
        env.remove("APPDATA");
        // <home>\AppData\Roaming\tradesmart\token.json, with this host's separator.
        assert_eq!(
            path_of(&env),
            env.home()
                .join("AppData")
                .join("Roaming")
                .join("tradesmart")
                .join("token.json")
        );
        env.set(TOKEN_FILE_VAR, r"~\sub\tok.json");
        assert_eq!(path_of(&env), env.home().join("sub").join("tok.json"));
    }

    #[test]
    fn needs_the_home_folder() {
        for (platform, value, variable) in [
            (Platform::Posix, "", "HOME"),
            (Platform::Windows, "", "USERPROFILE"),
            (Platform::Posix, "~/tok.json", "HOME"),
        ] {
            let mut env = test_env();
            env.set_platform(platform);
            env.set("HOME", " ");
            env.set("USERPROFILE", " ");
            env.remove("XDG_CONFIG_HOME");
            env.remove("APPDATA");
            env.set(TOKEN_FILE_VAR, value);
            let err = resolve_token_path(&env, Environment::Production).unwrap_err();
            assert!(err.is_configuration(), "{err:?}");
            assert!(
                err.to_string().contains(&format!("{variable} is not set")),
                "{platform:?} {value:?}: {err}"
            );
        }
    }

    #[test]
    fn refuses_a_nul_character_without_showing_the_value() {
        let mut env = test_env();
        env.set(TOKEN_FILE_VAR, "tok\0secret-part.json");
        let err = resolve_token_path(&env, Environment::Production).unwrap_err();
        assert!(err.is_configuration(), "{err:?}");
        let out = format!("{err} {err:?}");
        assert!(!out.contains("secret-part"), "{out}");
        assert!(out.contains(TOKEN_FILE_VAR), "{out}");

        env.remove(TOKEN_FILE_VAR);
        env.set_platform(Platform::Posix);
        env.set("XDG_CONFIG_HOME", "conf\0secret-part");
        let err = resolve_token_path(&env, Environment::Production).unwrap_err();
        assert!(err.is_configuration(), "{err:?}");
        assert!(!format!("{err} {err:?}").contains("secret-part"));
    }

    #[test]
    fn a_relative_path_needs_the_current_folder() {
        let mut env = test_env();
        env.set_cwd(PathBuf::new());
        env.set(TOKEN_FILE_VAR, "tok.json");
        let err = resolve_token_path(&env, Environment::Production).unwrap_err();
        assert!(err.is_configuration(), "{err:?}");
        assert!(
            err.to_string().contains("cannot find the current folder"),
            "{err}"
        );
    }

    #[test]
    fn a_symbolic_link_is_not_resolved() {
        let mut env = test_env();
        let link = env.root().join("link").join("..").join("tok.json");
        env.set(TOKEN_FILE_VAR, &text(&link));
        // Lexical cleaning only: `link` need not exist, and is never followed.
        assert_eq!(path_of(&env), env.root().join("tok.json"));
    }

    #[test]
    fn the_stored_login_token_keeps_the_stored_expiry() {
        let issued = DateTime::parse_from_rfc3339("2026-11-10T03:45:30+00:00").unwrap();
        let expires = DateTime::parse_from_rfc3339("2026-11-10T20:00:00+05:30").unwrap();
        let login = StoredLogin {
            client_id: "SYNTH01".to_owned(),
            access_token: Secret::new("synthetic-token-0001"),
            issued_at: issued,
            expires_at: expires,
        };
        let token = login.token();
        assert_eq!(token.value().expose(), "synthetic-token-0001");
        assert_eq!(token.issued_at(), issued);
        assert_eq!(token.expires_at(), expires);
        assert!(!format!("{login:?}").contains("synthetic-token"));
    }
}
