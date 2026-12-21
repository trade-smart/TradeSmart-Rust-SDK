//! The process environment as the SDK sees it ([`ProcessEnvironment`]: variables, the home folder, the platform and the
//! current folder) and the credential resolution of `from_env` (contract §6.4).
//!
//! Every lookup goes through a [`ProcessEnvironment`], so the tests inject their own (an empty temporary folder) and
//! never read or write the machine's saved login.

use std::ffi::OsString;
use std::path::PathBuf;

use chrono::{DateTime, Utc};

use crate::auth::AccessToken;
use crate::core::fields::py_strip;
use crate::environments::{
    ENVIRONMENT_VAR, Environment, Source, VARIABLE_NOTE, login_hint, variables_for,
};
use crate::error::{ApiError, Error};
use crate::secret::Secret;
use crate::token::store::{read_login, token_time_text};
use crate::token::{default_token_path, resolve_token_path};

/// The operating-system family whose file rules apply (contract §6.5). It is injected wherever a location is
/// computed or a permission is checked, so the Windows rules are tested on any host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Platform {
    /// `$XDG_CONFIG_HOME` and `$HOME`; owner-only modes (0600 files, 0700 folders).
    Posix,
    /// `%APPDATA%` and `%USERPROFILE%`; an owner-only access list instead of modes.
    Windows,
}

impl Platform {
    /// The platform of the computer the SDK runs on.
    pub(crate) fn host() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Posix
        }
    }

    /// Whether the Windows rules apply (`%APPDATA%`, an owner-only access list, letter case ignored in paths).
    #[cfg_attr(
        not(feature = "cli"),
        allow(dead_code, reason = "only the login command (feature `cli`) asks")
    )]
    pub(crate) fn windows_rules(self) -> bool {
        self == Self::Windows
    }
}

/// The process environment as the SDK sees it. The real one is [`ProcessEnv`]; the tests inject their own.
pub(crate) trait ProcessEnvironment: Send + Sync {
    /// The variable as set (not trimmed); `None` when unset.
    fn var_os(&self, name: &str) -> Option<OsString>;
    /// The variable as set (not trimmed); `None` when unset or not valid Unicode.
    fn var(&self, name: &str) -> Option<String> {
        self.var_os(name)?.into_string().ok()
    }
    /// The home folder (`USERPROFILE` on Windows, `HOME` elsewhere); `None` when unknown.
    fn home_dir(&self) -> Option<PathBuf>;
    /// Whose file rules apply.
    fn platform(&self) -> Platform;
    /// The current folder (absolute); empty when unknown.
    fn cwd(&self) -> PathBuf;
}

/// The environment of this process.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ProcessEnv;

impl ProcessEnvironment for ProcessEnv {
    /// The process's variable (on Windows the name is matched ignoring letter case).
    fn var_os(&self, name: &str) -> Option<OsString> {
        std::env::var_os(name)
    }

    /// `USERPROFILE` on Windows, `HOME` elsewhere (as the other SDKs find the home folder).
    fn home_dir(&self) -> Option<PathBuf> {
        let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }

    fn platform(&self) -> Platform {
        Platform::host()
    }

    fn cwd(&self) -> PathBuf {
        std::env::current_dir().unwrap_or_default()
    }
}

/// The variable `name` stripped of surrounding whitespace; a value that is then empty counts as unset (contract
/// §6.4).
pub(crate) fn env_value(env: &dyn ProcessEnvironment, name: &str) -> Option<String> {
    let raw = env.var(name)?;
    let value = py_strip(&raw);
    (!value.is_empty()).then(|| value.to_owned())
}

/// The stripped variable as a [`Secret`]; `None` when unset or blank.
fn optional_secret(env: &dyn ProcessEnvironment, name: &str) -> Result<Option<Secret>, Error> {
    Ok(tradesmart_value(env, name)?.map(Secret::new))
}

/// A `TRADESMART_*` variable as [`env_value`] reads it, except that one set to text that is not valid Unicode is an
/// `Error::Configuration` naming the variable (never its value), not "unset".
pub(crate) fn tradesmart_value(
    env: &dyn ProcessEnvironment,
    name: &str,
) -> Result<Option<String>, Error> {
    let Some(raw) = env.var_os(name) else {
        return Ok(None);
    };
    let Ok(text) = raw.into_string() else {
        return Err(Error::configuration(&format!(
            "{name} is set but is not valid Unicode text; fix it or unset it"
        )));
    };
    let value = py_strip(&text);
    Ok((!value.is_empty()).then(|| value.to_owned()))
}

/// The login commands; every TradeSmart SDK's command saves the same login (contract §6.5). This SDK's own command
/// comes first; of the others only commands that work today are named: those of the released SDKs.
pub(crate) const LOGIN_HINT: &str = "log in: `cargo install tradesmart-cli`, then `tradesmart login`, or another \
     TradeSmart SDK's login command (all save the same login), for example the Python SDK's \
     `python -m tradesmart login`, the JavaScript SDK's `npx tradesmart login` or the Java SDK's \
     `java -jar tradesmart-<version>.jar login`";

/// Why a `from_env` client has no usable token (never secret), in three parts so the error of its first call keeps
/// the rules of contract §6.8: `problem`; `tail`, `"; <login hint>"` or empty when the problem already names the login
/// command; `note`, the variable note or the sandbox-login pointer (with its leading space) or empty, always last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MissingToken {
    pub(crate) problem: String,
    pub(crate) tail: String,
    pub(crate) note: String,
}

impl MissingToken {
    /// The error text of the first call of a client built without a token.
    pub(crate) fn message(&self) -> String {
        format!(
            "No access token set: {}{}, or call generate_session(){}",
            self.problem, self.tail, self.note
        )
    }
}

/// The credentials `from_env` found (contract §6.4). `Debug` never shows a token or key.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedCredentials {
    /// `TRADESMART_CLIENT_ID`, else the saved login's client id.
    pub(crate) client_id: String,
    /// `TRADESMART_ACCESS_TOKEN` (stripped); `None` when not set.
    pub(crate) env_token: Option<Secret>,
    /// The saved login's token when it is for `client_id` and usable.
    pub(crate) saved_token: Option<AccessToken>,
    /// `TRADESMART_APP_KEY`; always `None` for a stream.
    pub(crate) app_key: Option<Secret>,
    /// `TRADESMART_SECRET_KEY`; always `None` for a stream.
    pub(crate) secret_key: Option<Secret>,
    /// The token file's location; `None` when only the environment was used and the location is unknown.
    #[cfg_attr(not(test), allow(dead_code, reason = "read only by the tests"))]
    pub(crate) token_file: Option<PathBuf>,
    /// Why there is no token (the client is built with an app key and the first authenticated call reports it);
    /// `None` when there is a token.
    pub(crate) missing_token_reason: Option<MissingToken>,
}

impl ResolvedCredentials {
    /// True when a token was found.
    #[cfg(test)]
    pub(crate) fn has_token(&self) -> bool {
        self.env_token.is_some() || self.saved_token.is_some()
    }
}

/// Whose rules [`resolve_credentials_with`] applies. The default is a client's, with the token expiry checked.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ResolveOptions {
    /// A stream: the app and secret keys are ignored (a stream logs in with the token only).
    pub(crate) stream: bool,
    /// `check_token_expiry` is off, so an expired saved login is used.
    pub(crate) ignore_expiry: bool,
    /// The environment whose variables, saved login and login commands apply.
    pub(crate) environment: Environment,
    /// What decided the environment: the errors' notes depend on it (contract §6.8).
    pub(crate) source: Source,
}

impl Default for ResolveOptions {
    fn default() -> Self {
        Self {
            stream: false,
            ignore_expiry: false,
            environment: Environment::Production,
            source: Source::Default,
        }
    }
}

/// A client's credentials from `env` at `now`, with the token expiry checked.
#[cfg(test)]
pub(crate) fn resolve_credentials(
    env: &dyn ProcessEnvironment,
    now: DateTime<Utc>,
) -> Result<ResolvedCredentials, Error> {
    resolve_credentials_with(env, now, ResolveOptions::default())
}

/// For a production `from_env` that found no saved login: a pointer to the per-user default sandbox login when that
/// file exists (existence only, never read; never a path a `TRADESMART_SANDBOX_*` variable names, which production
/// does not read), else empty. `in_config`: the configuration itself set production, where the variable would
/// conflict, so the pointer names only the configuration.
fn sandbox_login_note(env: &dyn ProcessEnvironment, in_config: bool) -> String {
    let Ok(path) = default_token_path(env, Environment::Sandbox) else {
        return String::new();
    };
    if !path.exists() {
        return String::new();
    }
    let how = if in_config {
        "in the config".to_owned()
    } else {
        format!("or {ENVIRONMENT_VAR}=sandbox")
    };
    format!(
        " (a sandbox login exists at {}; for the sandbox set environment sandbox {how})",
        path.display()
    )
}

/// The credentials of contract §6.4. Every `TRADESMART_*` value is stripped and a blank one counts as unset.
/// Client id: `TRADESMART_CLIENT_ID`, else the saved login's. Token: `TRADESMART_ACCESS_TOKEN` (only together with
/// `TRADESMART_CLIENT_ID`, else `Error::Configuration`), else the saved login when its client id matches ignoring
/// case and it has not expired. Without a token and without an app key: `Error::Configuration` naming the login
/// commands, or `Error::Authentication` when the saved login has expired; with an app key the reason is kept in
/// `missing_token_reason`. An unreadable or unsafe token file is reported as the reason, never with its contents.
///
/// The notes of contract §6.8 end every such error (and the kept reason): the variable note when
/// `TRADESMART_ENVIRONMENT` chose the sandbox; in production, when the token file does not exist and the default
/// sandbox token file does, a pointer to it. A token file holding the other environment's login already names the
/// login command, so no second login hint follows it.
pub(crate) fn resolve_credentials_with(
    env: &dyn ProcessEnvironment,
    now: DateTime<Utc>,
    opts: ResolveOptions,
) -> Result<ResolvedCredentials, Error> {
    let names = variables_for(opts.environment);
    let hint = login_hint(opts.environment);
    let mut note = if opts.source == Source::Variable && opts.environment == Environment::Sandbox {
        format!(" {VARIABLE_NOTE}")
    } else {
        String::new()
    };
    let client_id = tradesmart_value(env, names.client_id)?;
    let env_token = optional_secret(env, names.access_token)?;
    let (app_key, secret_key) = if opts.stream {
        (None, None)
    } else {
        (
            optional_secret(env, names.app_key)?,
            optional_secret(env, names.secret_key)?,
        )
    };
    // Read here even when the token comes from the environment (the file's location is then only informative), so
    // that a variable that is not Unicode is reported, never taken as unset.
    tradesmart_value(env, names.token_file)?;
    if let Some(env_token) = env_token {
        let Some(client_id) = client_id else {
            // Never pair a token from the environment with the saved login's client id.
            return Err(Error::configuration(&format!(
                "{access} is set but {client} is not; set both, or unset \
                 {access} and {hint} to use the saved login{note}",
                access = names.access_token,
                client = names.client_id,
            )));
        };
        // Everything comes from the environment: the token file is not read, so its location is only informative
        // and an unknown home folder is no error.
        return Ok(ResolvedCredentials {
            client_id,
            env_token: Some(env_token),
            saved_token: None,
            app_key,
            secret_key,
            token_file: resolve_token_path(env, opts.environment).ok(),
            missing_token_reason: None,
        });
    }

    let token_file = resolve_token_path(env, opts.environment)?;
    // "; <hint>", or nothing when the problem already names the login command.
    let mut tail = format!("; {hint}");
    let (saved, mut problem) = match read_login(&token_file, now, env.platform(), opts.environment)
    {
        Ok(saved) => {
            if saved.is_none() && opts.environment == Environment::Production {
                note = sandbox_login_note(env, opts.source == Source::Config);
            }
            (
                saved,
                format!("there is no saved login at {}", token_file.display()),
            )
        }
        // The token file's own message: it names the file and the problem, never the contents.
        Err(refusal) => {
            if refusal.other_environment {
                tail.clear();
            }
            (None, refusal.error.to_string())
        }
    };
    let client_id = match (client_id, &saved) {
        (Some(id), _) => id,
        (None, Some(saved)) => saved.client_id.clone(),
        (None, None) => {
            return Err(Error::configuration(&format!(
                "{} is not set and {problem}{tail}{note}",
                names.client_id
            )));
        }
    };

    let mut saved_token = None;
    let mut expired = false;
    if let Some(saved) = &saved {
        let token = saved.token();
        if !saved.client_id.to_lowercase().eq(&client_id.to_lowercase()) {
            problem = format!(
                "the saved login at {} is for a different client id",
                token_file.display()
            );
        } else if !opts.ignore_expiry && token.is_expired(now) {
            expired = true;
            problem = format!(
                "the saved login at {} expired at {} (tokens are valid until 06:00 IST)",
                token_file.display(),
                token_time_text(&token.expires_at())
            );
        } else {
            saved_token = Some(token);
        }
    }
    if saved_token.is_none() && app_key.is_none() {
        if expired {
            let message = format!("No usable access token: {problem}{tail}{note}");
            return Err(Error::authentication(ApiError::new(
                &message, "", None, None, None, None,
            )));
        }
        return Err(Error::configuration(&format!(
            "No access token: {} is not set and {problem}{tail}{note}",
            names.access_token
        )));
    }
    let missing_token_reason = saved_token.is_none().then_some(MissingToken {
        problem,
        tail,
        note,
    });
    Ok(ResolvedCredentials {
        client_id,
        env_token: None,
        saved_token,
        app_key,
        secret_key,
        token_file: Some(token_file),
        missing_token_reason,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use chrono::FixedOffset;

    use super::*;
    use crate::auth::next_expiry;
    use crate::testsupport::{FakeEnv, test_env};
    use crate::time_input::IST;
    use crate::token::store::write_token_file;
    use crate::token::{StoredLogin, resolve_token_path};

    const TOKEN: &str = "synthetic-token-0001";
    const CLIENT: &str = "SYNTH01";

    fn ist(text: &str) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&IST)
    }

    #[test]
    fn the_login_hint_names_the_rust_command_first() {
        let install = LOGIN_HINT.find("`cargo install tradesmart-cli`").unwrap();
        let login = LOGIN_HINT.find("`tradesmart login`").unwrap();
        let python = LOGIN_HINT.find("`python -m tradesmart login`").unwrap();
        assert!(install < login && login < python, "{LOGIN_HINT}");
    }

    #[test]
    fn the_login_hint_names_only_published_commands() {
        for command in [
            "`python -m tradesmart login`",
            "`npx tradesmart login`",
            "`java -jar tradesmart-<version>.jar login`",
        ] {
            assert!(LOGIN_HINT.contains(command), "{command}: {LOGIN_HINT}");
        }
        for unpublished in ["dnx", "TradeSmart.Tool", "go run", "Go-SDK", ".NET"] {
            assert!(
                !LOGIN_HINT.contains(unpublished),
                "{unpublished}: {LOGIN_HINT}"
            );
        }
    }

    /// The clock of the resolution tests: 10 November 2026, 10:00 IST.
    fn now() -> DateTime<Utc> {
        ist("2026-11-10T10:00:00+05:30").to_utc()
    }

    /// Still valid at [`now`].
    fn valid_issue() -> DateTime<FixedOffset> {
        ist("2026-11-10T09:15:00+05:30")
    }

    /// Expired at [`now`] (at 2026-11-10T06:00:00+05:30).
    fn expired_issue() -> DateTime<FixedOffset> {
        ist("2026-11-09T09:15:00+05:30")
    }

    fn save_login_at(env: &FakeEnv, client_id: &str, issued: DateTime<FixedOffset>) {
        let path = resolve_token_path(env, Environment::Production).unwrap();
        let login = StoredLogin {
            client_id: client_id.to_owned(),
            access_token: Secret::new(TOKEN),
            issued_at: issued,
            expires_at: next_expiry(&issued).unwrap(),
        };
        write_token_file(&path, &login, env.platform(), Environment::Production).unwrap();
    }

    fn resolve(env: &FakeEnv, opts: ResolveOptions) -> ResolvedCredentials {
        resolve_credentials_with(env, now(), opts).unwrap_or_else(|e| panic!("resolve: {e}"))
    }

    fn no_secret_in(err: &Error) {
        let out = format!("{err} {err:?} {err:#?}");
        assert!(!out.contains(TOKEN) && !out.contains("synthetic-"), "{out}");
    }

    fn token_file(env: &FakeEnv) -> String {
        env.get("TRADESMART_TOKEN_FILE").unwrap()
    }

    /// A `TRADESMART_*` variable that is set but not valid Unicode is never treated as unset: it is a configuration
    /// error naming the variable (never its value).
    #[test]
    fn a_tradesmart_variable_that_is_not_unicode_is_a_configuration_error_naming_it() {
        for name in [
            "TRADESMART_CLIENT_ID",
            "TRADESMART_ACCESS_TOKEN",
            "TRADESMART_APP_KEY",
            "TRADESMART_SECRET_KEY",
            "TRADESMART_TOKEN_FILE",
        ] {
            let mut env = test_env();
            env.set("TRADESMART_CLIENT_ID", CLIENT);
            env.set("TRADESMART_ACCESS_TOKEN", TOKEN);
            env.set_not_unicode(name);
            let err = resolve_credentials(&env, now()).unwrap_err();
            assert!(err.is_configuration(), "{name}: {err:?}");
            let text = err.to_string();
            assert_eq!(
                text,
                format!("{name} is set but is not valid Unicode text; fix it or unset it"),
                "{name}"
            );
        }
    }

    #[test]
    fn env_value_strips_and_treats_blank_as_unset() {
        let mut env = test_env();
        env.set("A", " \tvalue\r\n");
        env.set("B", " \u{1c}\n");
        env.set("C", "");
        assert_eq!(env_value(&env, "A").as_deref(), Some("value"));
        assert_eq!(env_value(&env, "B"), None);
        assert_eq!(env_value(&env, "C"), None);
        assert_eq!(env_value(&env, "UNSET"), None);
    }

    #[test]
    fn process_env_reads_this_process() {
        let env = ProcessEnv;
        assert_eq!(env.platform(), Platform::host());
        assert!(env.cwd().is_absolute(), "{:?}", env.cwd());
        assert_eq!(env.var("TRADESMART_SURELY_UNSET_VARIABLE_0001"), None);
        let home_var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        let want = std::env::var_os(home_var)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        assert_eq!(env.home_dir(), want);
    }

    #[test]
    fn token_from_the_environment_does_not_read_the_file() {
        let mut env = test_env();
        env.set("TRADESMART_CLIENT_ID", " SYNTH01 \n");
        env.set("TRADESMART_ACCESS_TOKEN", "synthetic-env-token\n");
        let path = PathBuf::from(token_file(&env));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not json").unwrap();
        let got = resolve(&env, ResolveOptions::default());
        assert_eq!(got.client_id, "SYNTH01");
        assert_eq!(
            got.env_token.as_ref().map(Secret::expose),
            Some("synthetic-env-token")
        );
        assert!(got.saved_token.is_none() && got.missing_token_reason.is_none());
        assert!(got.has_token());
        assert_eq!(got.token_file, Some(path));
    }

    #[test]
    fn environment_token_without_a_known_home() {
        let mut env = test_env();
        env.set("TRADESMART_CLIENT_ID", CLIENT);
        env.set("TRADESMART_ACCESS_TOKEN", "synthetic-env-token");
        for name in [
            "TRADESMART_TOKEN_FILE",
            "XDG_CONFIG_HOME",
            "APPDATA",
            "HOME",
            "USERPROFILE",
        ] {
            env.remove(name);
        }
        let got = resolve(&env, ResolveOptions::default());
        assert_eq!(got.token_file, None);
        assert_eq!(
            got.env_token.as_ref().map(Secret::expose),
            Some("synthetic-env-token")
        );
    }

    #[test]
    fn environment_token_needs_the_client_id() {
        let mut env = test_env();
        save_login_at(&env, CLIENT, valid_issue());
        env.set("TRADESMART_ACCESS_TOKEN", "synthetic-env-token");
        env.set("TRADESMART_CLIENT_ID", "  ");
        let err = resolve_credentials_with(&env, now(), ResolveOptions::default()).unwrap_err();
        assert!(err.is_configuration(), "{err:?}");
        assert!(
            err.to_string()
                .contains("TRADESMART_ACCESS_TOKEN is set but TRADESMART_CLIENT_ID is not"),
            "{err}"
        );
        no_secret_in(&err);
    }

    #[test]
    fn saved_login() {
        let env = test_env();
        save_login_at(&env, CLIENT, valid_issue());
        let got = resolve(&env, ResolveOptions::default());
        assert_eq!(got.client_id, CLIENT);
        assert!(got.env_token.is_none() && got.missing_token_reason.is_none());
        let saved = got.saved_token.unwrap();
        assert_eq!(saved.value().expose(), TOKEN);
        assert_eq!(saved.issued_at(), valid_issue());
        assert_eq!(saved.expires_at(), next_expiry(&valid_issue()).unwrap());
    }

    #[test]
    fn saved_login_matches_the_client_id_ignoring_case() {
        let mut env = test_env();
        save_login_at(&env, "synth01", valid_issue());
        env.set("TRADESMART_CLIENT_ID", "SYNTH01 ");
        let got = resolve(&env, ResolveOptions::default());
        assert_eq!(got.client_id, "SYNTH01");
        assert!(got.saved_token.is_some());
    }

    #[test]
    fn saved_login_of_another_client() {
        let mut env = test_env();
        save_login_at(&env, "OTHER01", valid_issue());
        env.set("TRADESMART_CLIENT_ID", CLIENT);
        let err = resolve_credentials_with(&env, now(), ResolveOptions::default()).unwrap_err();
        assert!(err.is_configuration(), "{err:?}");
        let text = err.to_string();
        assert!(text.contains("is for a different client id"), "{text}");
        assert!(
            text.contains("TRADESMART_ACCESS_TOKEN is not set"),
            "{text}"
        );
        no_secret_in(&err);

        env.set("TRADESMART_APP_KEY", "synthetic-app-key");
        let got = resolve(&env, ResolveOptions::default());
        assert!(!got.has_token());
        assert!(
            got.missing_token_reason
                .as_ref()
                .map(crate::env::MissingToken::message)
                .as_deref()
                .unwrap()
                .contains("is for a different client id")
        );
    }

    #[test]
    fn no_client_id() {
        let env = test_env();
        let err = resolve_credentials_with(&env, now(), ResolveOptions::default()).unwrap_err();
        assert!(err.is_configuration(), "{err:?}");
        let want = format!(
            "TRADESMART_CLIENT_ID is not set and there is no saved login at {}; {LOGIN_HINT}",
            token_file(&env)
        );
        assert_eq!(err.to_string(), want);

        let path = PathBuf::from(token_file(&env));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        write_private_test_file(&path, "[]");
        let err = resolve_credentials_with(&env, now(), ResolveOptions::default()).unwrap_err();
        assert!(err.is_configuration(), "{err:?}");
        assert!(err.to_string().contains("is not a JSON object"), "{err}");
    }

    #[test]
    fn no_token() {
        let mut env = test_env();
        env.set("TRADESMART_CLIENT_ID", CLIENT);
        let err = resolve_credentials_with(&env, now(), ResolveOptions::default()).unwrap_err();
        assert!(err.is_configuration(), "{err:?}");
        let want = format!(
            "No access token: TRADESMART_ACCESS_TOKEN is not set and there is no saved login at {}; {LOGIN_HINT}",
            token_file(&env)
        );
        assert_eq!(err.to_string(), want);
    }

    #[test]
    fn expired_saved_login() {
        let mut env = test_env();
        save_login_at(&env, CLIENT, expired_issue());
        let err = resolve_credentials_with(&env, now(), ResolveOptions::default()).unwrap_err();
        assert!(err.is_authentication(), "{err:?}");
        let text = err.to_string();
        assert!(text.starts_with("No usable access token: "), "{text}");
        assert!(
            text.contains("expired at 2026-11-10T06:00:00+05:30"),
            "{text}"
        );
        no_secret_in(&err);

        let got = resolve(
            &env,
            ResolveOptions {
                ignore_expiry: true,
                ..ResolveOptions::default()
            },
        );
        assert!(got.saved_token.is_some());
        assert_eq!(got.client_id, CLIENT);

        env.set("TRADESMART_APP_KEY", "synthetic-app-key");
        let got = resolve(&env, ResolveOptions::default());
        assert!(!got.has_token());
        assert!(
            got.missing_token_reason
                .as_ref()
                .map(crate::env::MissingToken::message)
                .as_deref()
                .unwrap()
                .contains("expired at")
        );
    }

    #[test]
    fn app_and_secret_keys() {
        let mut env = test_env();
        env.set("TRADESMART_CLIENT_ID", CLIENT);
        env.set("TRADESMART_APP_KEY", " synthetic-app-key\n");
        env.set("TRADESMART_SECRET_KEY", "\tsynthetic-secret-key ");
        let got = resolve(&env, ResolveOptions::default());
        assert_eq!(
            got.app_key.as_ref().map(Secret::expose),
            Some("synthetic-app-key")
        );
        assert_eq!(
            got.secret_key.as_ref().map(Secret::expose),
            Some("synthetic-secret-key")
        );
        assert!(!got.has_token());
        assert!(
            got.missing_token_reason
                .as_ref()
                .map(crate::env::MissingToken::message)
                .as_deref()
                .unwrap()
                .contains("there is no saved login at")
        );
        let out = format!("{got:?} {got:#?}");
        assert!(!out.contains("synthetic-"), "{out}");

        env.set("TRADESMART_APP_KEY", " ");
        let err = resolve_credentials_with(&env, now(), ResolveOptions::default()).unwrap_err();
        assert!(
            err.is_configuration(),
            "a blank app key counts as set: {err:?}"
        );
    }

    #[test]
    fn a_stream_ignores_the_keys() {
        let mut env = test_env();
        env.set("TRADESMART_CLIENT_ID", CLIENT);
        env.set("TRADESMART_APP_KEY", "synthetic-app-key");
        env.set("TRADESMART_SECRET_KEY", "synthetic-secret-key");
        let stream = ResolveOptions {
            stream: true,
            ..ResolveOptions::default()
        };
        let err = resolve_credentials_with(&env, now(), stream).unwrap_err();
        assert!(err.is_configuration(), "{err:?}");
        save_login_at(&env, CLIENT, valid_issue());
        let got = resolve(&env, stream);
        assert!(got.app_key.is_none() && got.secret_key.is_none());
        assert!(got.saved_token.is_some());
    }

    #[test]
    fn resolve_credentials_is_the_client_rule() {
        let mut env = test_env();
        save_login_at(&env, CLIENT, expired_issue());
        let err = resolve_credentials(&env, now()).unwrap_err();
        assert!(err.is_authentication(), "{err:?}");
        env.set("TRADESMART_APP_KEY", "synthetic-app-key");
        let got = resolve_credentials(&env, now()).unwrap();
        assert_eq!(
            got.app_key.as_ref().map(Secret::expose),
            Some("synthetic-app-key")
        );
    }

    #[test]
    fn uses_the_default_token_file() {
        let mut env = test_env();
        env.set_platform(Platform::Posix);
        env.remove("TRADESMART_TOKEN_FILE");
        env.remove("XDG_CONFIG_HOME");
        save_login_at(&env, CLIENT, valid_issue());
        let got = resolve(&env, ResolveOptions::default());
        assert!(got.saved_token.is_some());
        assert!(
            got.token_file.as_ref().unwrap().starts_with(env.home()),
            "{:?}",
            got.token_file
        );
    }

    #[test]
    fn an_unusable_token_file_is_the_reason_without_its_contents() {
        let mut env = test_env();
        env.set("TRADESMART_CLIENT_ID", CLIENT);
        env.set("TRADESMART_APP_KEY", "synthetic-app-key");
        let path = PathBuf::from(token_file(&env));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        write_private_test_file(&path, &format!("{{\"access_token\": \"{TOKEN}\""));
        let got = resolve(&env, ResolveOptions::default());
        let reason = got.missing_token_reason.unwrap().message();
        assert!(reason.contains("is not valid JSON"), "{reason}");
        assert!(!reason.contains(TOKEN), "{reason}");
    }

    /// Writes `text` to `path` with mode 0600 (on Unix), as a token file must have.
    fn write_private_test_file(path: &std::path::Path, text: &str) {
        std::fs::write(path, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
}
