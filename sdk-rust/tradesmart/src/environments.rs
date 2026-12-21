//! The two TradeSmart environments, production and the sandbox (TradeSmart's UAT server), and the switch between
//! them (contract §6.8).
//!
//! The effective environment is decided when a client or stream is built: the configuration's
//! [`ClientConfig::environment`](crate::ClientConfig::environment) when set; else, in `from_env` only,
//! `TRADESMART_ENVIRONMENT`; else production. In the sandbox every address left at its production default is replaced
//! by the sandbox address, and the production host is refused in the three other addresses. Each environment reads
//! only its own variables and its own token and saved-keys files, so a production value never reaches the sandbox and
//! a sandbox value never reaches production.

use std::fmt;
use std::str::FromStr;

use crate::config::{ClientConfig, SANDBOX_AUTHORIZE_URL, SANDBOX_BASE_URL, SANDBOX_WS_URL};
use crate::env::{Platform, ProcessEnvironment};
use crate::error::Error;
use crate::log::{SafeText, ts_info, ts_warn};
use crate::shell::path_arg;
use crate::token::store::token_file_environment;

/// The TradeSmart environment a client or stream talks to (contract §6.8).
///
/// Ask for the sandbox with [`ClientConfig::environment`](crate::ClientConfig::environment) (or the
/// `TRADESMART_ENVIRONMENT` variable for `from_env`), never by setting the sandbox addresses by hand.
///
/// The enum is `#[non_exhaustive]`: a `match` outside this crate needs a wildcard arm.
///
/// ```compile_fail
/// use tradesmart::Environment;
///
/// fn code(environment: Environment) -> u8 {
///     match environment {
///         Environment::Production => 0,
///         Environment::Sandbox => 1,
///     }
/// }
/// ```
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Environment {
    /// The live TradeSmart service.
    Production,
    /// TradeSmart's sandbox (UAT): its own login page, addresses and user id, not your live account.
    Sandbox,
}

impl Environment {
    /// `"production"` or `"sandbox"`, the word the setting, the variable and the token file use.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Production => "production",
            Self::Sandbox => "sandbox",
        }
    }
}

impl FromStr for Environment {
    type Err = Error;

    /// The environment `text` names: exactly `production` or `sandbox` (no trimming, no case folding), as
    /// [`ClientConfig::from_map`](crate::ClientConfig::from_map) reads its `environment` value.
    ///
    /// # Errors
    ///
    /// `Error::Configuration` (`environment must be 'production' or 'sandbox'`) for any other text.
    ///
    /// ```
    /// use tradesmart::{ClientConfig, Environment};
    ///
    /// // For example from a setting of your own program.
    /// let environment: Environment = "sandbox".parse()?;
    /// let mut config = ClientConfig::default();
    /// config.environment = Some(environment);
    /// assert_eq!(config.environment, Some(Environment::Sandbox));
    ///
    /// let err = "Sandbox".parse::<Environment>().unwrap_err();
    /// assert!(err.is_configuration());
    /// assert_eq!(err.to_string(), "environment must be 'production' or 'sandbox'");
    /// # Ok::<(), tradesmart::Error>(())
    /// ```
    fn from_str(text: &str) -> Result<Self, Error> {
        parse_exact(text).ok_or_else(bad_environment)
    }
}

/// The refusal of any `environment` value but `production` or `sandbox` (exact: no trimming, no case folding).
pub(crate) fn bad_environment() -> Error {
    Error::configuration("environment must be 'production' or 'sandbox'")
}

impl fmt::Display for Environment {
    /// The lower case word: `production` or `sandbox`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The host the sandbox refuses in its REST, stream and login addresses.
const PRODUCTION_HOST: &str = "v2api.tradesmartonline.in";

/// The production REST address, as the default configuration holds it.
const PRODUCTION_BASE_URL: &str = "https://v2api.tradesmartonline.in/NorenWClientAPIv2";
/// The production stream address.
const PRODUCTION_WS_URL: &str = "wss://v2api.tradesmartonline.in/NorenWSAPI/";
/// The production login page address.
const PRODUCTION_AUTHORIZE_URL: &str =
    "https://v2api.tradesmartonline.in/OAuthlogin/authorize/oauth";

/// The variable that selects the environment for `from_env` and the login command.
pub(crate) const ENVIRONMENT_VAR: &str = "TRADESMART_ENVIRONMENT";

/// The names of the variables one environment reads (never the other's).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Variables {
    pub(crate) client_id: &'static str,
    pub(crate) access_token: &'static str,
    pub(crate) app_key: &'static str,
    pub(crate) secret_key: &'static str,
    pub(crate) token_file: &'static str,
}

/// The variables of `environment`.
pub(crate) const fn variables_for(environment: Environment) -> Variables {
    match environment {
        Environment::Production => Variables {
            client_id: "TRADESMART_CLIENT_ID",
            access_token: "TRADESMART_ACCESS_TOKEN",
            app_key: "TRADESMART_APP_KEY",
            secret_key: "TRADESMART_SECRET_KEY",
            token_file: "TRADESMART_TOKEN_FILE",
        },
        Environment::Sandbox => Variables {
            client_id: "TRADESMART_SANDBOX_CLIENT_ID",
            access_token: "TRADESMART_SANDBOX_ACCESS_TOKEN",
            app_key: "TRADESMART_SANDBOX_APP_KEY",
            secret_key: "TRADESMART_SANDBOX_SECRET_KEY",
            token_file: "TRADESMART_SANDBOX_TOKEN_FILE",
        },
    }
}

/// This SDK's login command of `environment`, as the library's messages name it (every other SDK's login command
/// saves the same login, contract §6.5).
pub(crate) const fn login_command(environment: Environment) -> &'static str {
    match environment {
        Environment::Production => "tradesmart login",
        Environment::Sandbox => "tradesmart login --sandbox",
    }
}

/// The sandbox login hint: the same commands with `--sandbox`, never a production one.
const SANDBOX_LOGIN_HINT: &str = "log in: `cargo install tradesmart-cli`, then `tradesmart login --sandbox`, or \
     another TradeSmart SDK's login command (all save the same login), for example the Python SDK's \
     `python -m tradesmart login --sandbox`, the JavaScript SDK's `npx tradesmart login --sandbox` or the Java \
     SDK's `java -jar tradesmart-<version>.jar login --sandbox`";

/// The login commands to name in a message of `environment`.
pub(crate) const fn login_hint(environment: Environment) -> &'static str {
    match environment {
        Environment::Production => crate::env::LOGIN_HINT,
        Environment::Sandbox => SANDBOX_LOGIN_HINT,
    }
}

/// `the sandbox` or `production`, as the token file refusals name an environment.
pub(crate) const fn describe(environment: Environment) -> &'static str {
    match environment {
        Environment::Production => "production",
        Environment::Sandbox => "the sandbox",
    }
}

/// The environment `text` names exactly (lower case), if it names one.
pub(crate) fn parse_exact(text: &str) -> Option<Environment> {
    match text {
        "production" => Some(Environment::Production),
        "sandbox" => Some(Environment::Sandbox),
        _ => None,
    }
}

/// `text` with its ASCII letters lower-cased; text holding any non-ASCII character is returned as it is, so a
/// look-alike (the long s U+017F, the dotless i U+0131) is never folded into a valid word.
pub(crate) fn fold_ascii(text: &str) -> String {
    if text.is_ascii() {
        text.to_ascii_lowercase()
    } else {
        text.to_owned()
    }
}

/// `TRADESMART_ENVIRONMENT`: stripped, ASCII letter case ignored, blank is unset (`None`). Any other value, or one
/// that is not valid Unicode, is `Error::Configuration`, never a fall-back to production.
pub(crate) fn environment_from_variable(
    env: &dyn ProcessEnvironment,
) -> Result<Option<Environment>, Error> {
    let Some(value) = crate::env::tradesmart_value(env, ENVIRONMENT_VAR)? else {
        return Ok(None);
    };
    parse_exact(&fold_ascii(&value)).map(Some).ok_or_else(|| {
        Error::configuration(&format!(
            "{ENVIRONMENT_VAR} must be 'production' or 'sandbox'"
        ))
    })
}

/// The configuration with its effective environment set and its final addresses. `variable` is the value of
/// `TRADESMART_ENVIRONMENT` when the caller read it (`from_env`; `None` for the plain constructors): it is validated
/// by the caller even when the configuration sets the environment, and a value naming the other environment is a
/// conflict. `fallback` is the environment when neither the configuration nor the variable names one. The
/// configuration is not validated here (see [`resolve_validated`]). A resolved configuration resolves to itself.
pub(crate) fn resolve_config(
    config: &ClientConfig,
    variable: Option<Environment>,
    fallback: Environment,
) -> Result<ClientConfig, Error> {
    let effective = match (config.environment, variable) {
        (None, variable) => variable.unwrap_or(fallback),
        (Some(set), Some(from_variable)) if set != from_variable => {
            return Err(Error::configuration(&format!(
                "{ENVIRONMENT_VAR}={from_variable} conflicts with the config's environment '{set}'; remove one"
            )));
        }
        (Some(set), _) => set,
    };
    let mut resolved = config.clone();
    resolved.environment = Some(effective);
    if effective != Environment::Sandbox {
        return Ok(resolved);
    }
    // An address at its production default (the stored REST address has no trailing `/`) becomes the sandbox's.
    if resolved.base_url.trim_end_matches('/') == PRODUCTION_BASE_URL {
        SANDBOX_BASE_URL.clone_into(&mut resolved.base_url);
    }
    if resolved.ws_url == PRODUCTION_WS_URL {
        SANDBOX_WS_URL.clone_into(&mut resolved.ws_url);
    }
    if resolved.authorize_url == PRODUCTION_AUTHORIZE_URL {
        SANDBOX_AUTHORIZE_URL.clone_into(&mut resolved.authorize_url);
    }
    // The script master keeps production's address, which the sandbox shares.
    let guarded = [
        ("base_url", &resolved.base_url),
        ("ws_url", &resolved.ws_url),
        ("authorize_url", &resolved.authorize_url),
    ];
    // Every field's non-ASCII test comes first: a look-alike full stop must not hide the host.
    for (name, url) in guarded {
        if raw_host(url).is_some_and(|host| !host.is_ascii()) {
            return Err(Error::configuration(&format!(
                "environment 'sandbox' cannot use a non-ASCII host in {name}"
            )));
        }
    }
    // Then every field's encoded-host test: a browser decodes `%2E` and reads `\` as `/`.
    for (name, url) in guarded {
        if has_encoded_host(url) {
            return Err(Error::configuration(&format!(
                "environment 'sandbox' cannot use an encoded host in {name}"
            )));
        }
    }
    for (name, url) in guarded {
        if is_production_host(url) {
            return Err(Error::configuration(&format!(
                "environment 'sandbox' cannot use the production host in {name}"
            )));
        }
    }
    Ok(resolved)
}

/// [`resolve_config`] of a configuration that is validated first (every client and stream constructor).
pub(crate) fn resolve_validated(
    config: &ClientConfig,
    variable: Option<Environment>,
    fallback: Environment,
) -> Result<ClientConfig, Error> {
    config.validate()?;
    resolve_config(config, variable, fallback)
}

/// Whether the authority of `url` (the raw text between the first `//` and the next `/`, `?` or `#`; the whole value
/// without `//`) holds a `%` or a `\`.
fn has_encoded_host(url: &str) -> bool {
    let authority = url.split_once("//").map_or(url, |(_, after)| after);
    let authority = authority.split(['/', '?', '#']).next().unwrap_or(authority);
    authority.contains(['%', '\\'])
}

/// The host of `url` as written: the text between `://` and the next `/`, `\`, `?` or `#`, without user
/// information, port and the brackets of an IPv6 address; not lower-cased. It reads the text, not a URL parser, which
/// refuses some hosts, so the non-ASCII test still sees them. `None` without `://` or with an empty host.
fn raw_host(url: &str) -> Option<&str> {
    let (_, rest) = url.split_once("://")?;
    let end = rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len());
    let authority = rest.get(..end)?;
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed
            .split_once(']')
            .map_or(authority, |(host, _)| host)
    } else {
        authority
            .split_once(':')
            .map_or(authority, |(host, _)| host)
    };
    (!host.is_empty()).then_some(host)
}

/// `host` lower-cased with one trailing dot removed.
fn strip_dot(host: &str) -> String {
    let lower = host.to_lowercase();
    lower.strip_suffix('.').unwrap_or(&lower).to_owned()
}

/// Whether the host of `url` is `expected` (case and one trailing dot ignored; never a host that merely contains it).
/// Also whatever the HTTP stack's own URI parser would connect to.
fn is_host(url: &str, expected: &str) -> bool {
    if raw_host(url).is_some_and(|host| strip_dot(host) == expected) {
        return true;
    }
    url.parse::<http::Uri>()
        .ok()
        .and_then(|uri| uri.host().map(strip_dot))
        .is_some_and(|host| host == expected)
}

/// Whether the host of `url` is the production host.
fn is_production_host(url: &str) -> bool {
    is_host(url, PRODUCTION_HOST)
}

/// The sandbox host: the host of [`SANDBOX_BASE_URL`] (never written on its own, contract §6.8).
fn sandbox_host() -> String {
    raw_host(SANDBOX_BASE_URL).unwrap_or("").to_lowercase()
}

/// The three addresses the environment rules judge, by setting name, in the contract's order.
fn judged(config: &ClientConfig) -> [(&'static str, &str); 3] {
    [
        ("base_url", &config.base_url),
        ("ws_url", &config.ws_url),
        ("authorize_url", &config.authorize_url),
    ]
}

/// Logs what a client or stream built from the resolved `config` says once (contract §6.8). In the sandbox one INFO
/// line (`sandbox environment: REST host <host>`, the hostname of the resolved REST address in lower case, without
/// port or user part). In production one WARNING per address on the sandbox host: a sandbox client's configuration
/// reused for production keeps the sandbox addresses.
pub(crate) fn announce(config: &ClientConfig) {
    if config.environment == Some(Environment::Sandbox) {
        let host = raw_host(&config.base_url).unwrap_or("").to_lowercase();
        ts_info!(
            T_ROOT,
            SafeText::owned(format!("sandbox environment: REST host {host}"))
        );
        return;
    }
    let sandbox = sandbox_host();
    for (name, url) in judged(config) {
        if is_host(url, &sandbox) {
            ts_warn!(
                T_ROOT,
                SafeText::owned(format!(
                    "environment 'production' uses the sandbox host in {name}; for the sandbox set environment \
                     sandbox; for production build the client from a default config, not from a sandbox client's \
                     config"
                ))
            );
        }
    }
}

/// The host of `url` as the authentication note names it (contract §4.2): lower case, without scheme, user
/// information, path, query or fragment; `:<port>` only when the URL names a port other than its scheme's default
/// (443 for `https` and `wss`, 80 for `http` and `ws`); an IPv6 address in brackets.
pub(crate) fn display_host(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return String::new();
    };
    let end = rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len());
    let authority = rest.get(..end).unwrap_or(rest);
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let (host, port) = match authority.strip_prefix('[') {
        Some(bracketed) => match bracketed.split_once(']') {
            Some((host, after)) => (
                format!("[{}]", host.to_lowercase()),
                after.strip_prefix(':'),
            ),
            None => (authority.to_lowercase(), None),
        },
        None => match authority.rsplit_once(':') {
            Some((host, port)) => (host.to_lowercase(), Some(port)),
            None => (authority.to_lowercase(), None),
        },
    };
    let default = match scheme.to_ascii_lowercase().as_str() {
        "https" | "wss" => Some(443),
        "http" | "ws" => Some(80),
        _ => None,
    };
    match port.filter(|port| !port.is_empty()) {
        None => host,
        Some(port) => match port.parse::<u16>() {
            Ok(number) if Some(number) == default => host,
            Ok(number) => format!("{host}:{number}"),
            Err(_) => authority.to_lowercase(),
        },
    }
}

/// Which side an authentication note names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
    /// A client: the host of its `base_url`.
    Client,
    /// A stream: the host of its `ws_url`.
    Stream,
}

/// ` (this client: <environment>, <REST host>)` or ` (this stream: <environment>, <WebSocket host>)`: added to an
/// authentication refusal the server sent (contract §4.2), for the resolved `config`.
pub(crate) fn auth_note(config: &ClientConfig, side: Side) -> String {
    let environment = config.environment.unwrap_or(Environment::Production);
    let (word, url) = match side {
        Side::Client => ("client", &config.base_url),
        Side::Stream => ("stream", &config.ws_url),
    };
    format!(" (this {word}: {environment}, {})", display_host(url))
}

/// What decided the environment of a `from_env` (the notes of contract §6.8 depend on it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Source {
    /// The configuration's `environment`.
    Config,
    /// `TRADESMART_ENVIRONMENT` (the configuration left `environment` unset).
    Variable,
    /// Neither: production by default.
    #[default]
    Default,
}

impl Source {
    /// What decided: the configuration's `environment` when set, else the variable's value when set, else neither.
    pub(crate) fn of(config: &ClientConfig, variable: Option<Environment>) -> Self {
        if config.environment.is_some() {
            Self::Config
        } else if variable.is_some() {
            Self::Variable
        } else {
            Self::Default
        }
    }
}

/// Added to a sandbox `from_env` error, and printed by the login command, when `TRADESMART_ENVIRONMENT` chose the
/// sandbox (neither the configuration nor `--sandbox`) (contract §6.6, §6.8).
pub(crate) const VARIABLE_NOTE: &str = "(selected by TRADESMART_ENVIRONMENT=sandbox; unset it, or set it to production, for your live account)";

/// Added to the save and logout refusals when `TRADESMART_ENVIRONMENT` is set: the command they name is the other
/// environment's and cannot run while it is set (contract §6.8).
#[cfg_attr(
    not(any(test, feature = "cli")),
    allow(
        dead_code,
        reason = "only the login command (feature `cli`) judges a file before writing or removing it"
    )
)]
const UNSET_VARIABLE_FIRST: &str = " (unset TRADESMART_ENVIRONMENT first)";

/// This SDK's logout command of `environment` (`tradesmart logout`, with ` --sandbox` for the sandbox).
pub(crate) const fn logout_command(environment: Environment) -> &'static str {
    match environment {
        Environment::Production => "tradesmart logout",
        Environment::Sandbox => "tradesmart logout --sandbox",
    }
}

/// Why the login command does not save over `path`, a login of `held`. `path_arg` is `path` as one command-line
/// argument (its ` (PowerShell)` mark included); `variable_set`: `TRADESMART_ENVIRONMENT` is set (not blank).
#[cfg_attr(
    not(any(test, feature = "cli")),
    allow(
        dead_code,
        reason = "only the login command (feature `cli`) judges a file before writing or removing it"
    )
)]
pub(crate) fn save_refusal(
    path: &str,
    held: Environment,
    path_arg: &str,
    variable_set: bool,
) -> String {
    let suffix = if variable_set {
        UNSET_VARIABLE_FIRST
    } else {
        ""
    };
    format!(
        "{path} holds a {held} login; use another --token-file, or remove it with: {} --token-file {path_arg}{suffix}",
        logout_command(held)
    )
}

/// Why `logout` does not remove `path`, a login of `held` (arguments as for [`save_refusal`]).
#[cfg_attr(
    not(any(test, feature = "cli")),
    allow(
        dead_code,
        reason = "only the login command (feature `cli`) judges a file before writing or removing it"
    )
)]
pub(crate) fn logout_refusal(
    path: &str,
    held: Environment,
    path_arg: &str,
    variable_set: bool,
) -> String {
    let suffix = if variable_set {
        UNSET_VARIABLE_FIRST
    } else {
        ""
    };
    format!(
        "{path} holds a {held} login; not removed; remove it with: {} --token-file {path_arg}{suffix}",
        logout_command(held)
    )
}

/// The reason a login of `environment` must not be saved over the token file at `path`, or `None`. Only a file whose
/// environment can be read is judged. `platform` quotes the path in the removal command the refusal names;
/// `variable_set`: `TRADESMART_ENVIRONMENT` is set (not blank).
#[cfg_attr(
    not(any(test, feature = "cli")),
    allow(
        dead_code,
        reason = "only the login command (feature `cli`) judges a file before writing or removing it"
    )
)]
pub(crate) fn refuse_save(
    path: &std::path::Path,
    environment: Environment,
    platform: Platform,
    variable_set: bool,
) -> Option<String> {
    token_file_environment(path)
        .filter(|held| *held != environment)
        .map(|held| {
            let shown = path.display().to_string();
            save_refusal(&shown, held, &path_arg(&shown, platform), variable_set)
        })
}

/// The reason a logout in `environment` must not remove the token file at `path`, or `None` (arguments as for
/// [`refuse_save`]).
#[cfg_attr(
    not(any(test, feature = "cli")),
    allow(
        dead_code,
        reason = "only the login command (feature `cli`) judges a file before writing or removing it"
    )
)]
pub(crate) fn refuse_logout(
    path: &std::path::Path,
    environment: Environment,
    platform: Platform,
    variable_set: bool,
) -> Option<String> {
    token_file_environment(path)
        .filter(|held| *held != environment)
        .map(|held| {
            let shown = path.display().to_string();
            logout_refusal(&shown, held, &path_arg(&shown, platform), variable_set)
        })
}
