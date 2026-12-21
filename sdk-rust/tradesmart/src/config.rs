//! Client configuration (contract §12): [`ClientConfig`], its validation and the untyped [`ClientConfig::from_map`].

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use crate::core::redact::redact;
use crate::environments::{Environment, bad_environment};
use crate::error::Error;
use crate::log::{SafeText, ts_warn};
use crate::version::VERSION;

/// The sandbox REST address (contract §6.8). Ask for the sandbox with [`ClientConfig::environment`] rather than
/// setting the sandbox addresses by hand: a hand-set address stays in production's rules (variables, saved login).
pub const SANDBOX_BASE_URL: &str = "https://kambala-uat.tradesmartonline.in/NorenWClientAPIV2";
/// The sandbox stream address; see [`SANDBOX_BASE_URL`].
pub const SANDBOX_WS_URL: &str = "wss://kambala-uat.tradesmartonline.in/NorenWSAPIExtra/";
/// The sandbox login page address; see [`SANDBOX_BASE_URL`].
pub const SANDBOX_AUTHORIZE_URL: &str =
    "https://kambala-uat.tradesmartonline.in/OAuthlogin/authorize/oauth";
/// The sandbox's script-master base address: production's, which the sandbox shares.
pub const SANDBOX_SCRIPT_MASTER_BASE_URL: &str = "https://v2api.tradesmartonline.in";

/// What a client does when its own rate limit says "wait" (contract §3.4).
///
/// The enum is `#[non_exhaustive]`: a `match` outside this crate needs a wildcard arm.
///
/// ```compile_fail
/// use tradesmart::RateLimitMode;
///
/// fn code(mode: RateLimitMode) -> u8 {
///     match mode {
///         RateLimitMode::Wait => 0,
///         RateLimitMode::Raise => 1,
///     }
/// }
/// ```
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RateLimitMode {
    /// Sleep until the window allows the call (orders: at most `order_rate_limit_max_wait`).
    #[default]
    Wait,
    /// Return a rate-limit error at once.
    Raise,
}

/// An untyped setting value for [`ClientConfig::from_map`], as a JSON or dynamic caller can give it.
///
/// The enum is `#[non_exhaustive]`: a `match` outside this crate needs a wildcard arm.
///
/// ```compile_fail
/// use tradesmart::ConfigValue;
///
/// fn kind(value: &ConfigValue) -> u8 {
///     match value {
///         ConfigValue::Int(_) => 0,
///         ConfigValue::Float(_) => 1,
///         ConfigValue::Text(_) => 2,
///         ConfigValue::Bool(_) => 3,
///         ConfigValue::Null => 4,
///     }
/// }
/// ```
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub enum ConfigValue {
    /// An integer.
    Int(i64),
    /// A floating-point number (NaN and infinities are refused for every setting).
    Float(f64),
    /// A string.
    Text(String),
    /// A boolean.
    Bool(bool),
    /// No value (`algo_id`, `instruments_dir` and `reconnect_max_attempts` accept it).
    Null,
}

/// The settings of a client or stream (contract §12). Start from [`ClientConfig::default`] and assign fields;
/// every client constructor validates the result and refuses a bad value with `Error::Configuration`, whose
/// message names the setting and never echoes the value. Durations are [`Duration`]s of at most one day.
#[non_exhaustive]
#[derive(Clone)]
pub struct ClientConfig {
    /// REST base URL (`http://` or `https://`; a trailing `/` is stripped).
    pub base_url: String,
    /// WebSocket URL (`ws://` or `wss://`).
    pub ws_url: String,
    /// The login (authorize) URL (`http://` or `https://`).
    pub authorize_url: String,
    /// Script-master base URL (`http://` or `https://`).
    pub script_master_base_url: String,
    /// The environment: `None` (the default) is not set, so `from_env` reads `TRADESMART_ENVIRONMENT`, else production;
    /// `Some(Environment::Sandbox)` selects TradeSmart's sandbox (UAT) and replaces every address left at its
    /// production default (contract §6.8). A client or stream keeps the resolved configuration, whose `environment`
    /// is never `None`.
    pub environment: Option<Environment>,
    /// Connect timeout (positive).
    pub connect_timeout: Duration,
    /// Read timeout (positive).
    pub read_timeout: Duration,
    /// Retries of a read call after a transient failure (0 turns them off).
    pub max_retries: u32,
    /// Base of the read-retry backoff (positive).
    pub backoff_base: Duration,
    /// Cap of the read-retry backoff (positive).
    pub backoff_cap: Duration,
    /// Rate-limit behaviour.
    pub rate_limit_mode: RateLimitMode,
    /// The longest an order call waits for the client-side rate limit in `wait` mode (zero allowed).
    pub order_rate_limit_max_wait: Duration,
    /// Order calls per second (1 to 30; above 10 needs `algo_id`).
    pub order_rate_limit_per_second: u32,
    /// Order calls per rolling minute (1 to 600, at least the per-second value).
    pub order_rate_limit_per_minute: u32,
    /// Exchange-approved algo ID sent with orders; `None` for none (never blank).
    pub algo_id: Option<String>,
    /// `User-Agent` text (printable ASCII); the SDK token is always sent as well.
    pub user_agent: String,
    /// Whether payloads are logged (redacted).
    pub log_payloads: bool,
    /// Whether a token known to be expired is refused before a request.
    pub check_token_expiry: bool,
    /// Stream heartbeat interval (positive).
    pub heartbeat_interval: Duration,
    /// Stream authentication timeout (positive).
    pub ws_auth_timeout: Duration,
    /// Stream reconnect budget; `None` is unlimited.
    pub reconnect_max_attempts: Option<u32>,
    /// Base of the stream reconnect backoff (positive).
    pub reconnect_backoff_base: Duration,
    /// Cap of the stream reconnect backoff (positive).
    pub reconnect_backoff_cap: Duration,
    /// How long an idle pooled connection is kept (positive).
    pub keepalive_expiry: Duration,
    /// Most connections in the pool (at least 1).
    pub max_connections: usize,
    /// Most idle connections kept (at least 1, at most `max_connections`).
    pub max_keepalive_connections: usize,
    /// Stream backlog limit (at least 1).
    pub stream_backlog_limit: usize,
    /// Script-master refresh time, `HH:MM` 24-hour IST.
    pub script_master_refresh_time: String,
    /// Minutes between conditional re-checks of a cached script master (at least 1).
    pub script_master_recheck_minutes: u32,
    /// Folder for the cached script master; `None` is the user cache folder (never blank).
    pub instruments_dir: Option<PathBuf>,
}

impl Default for ClientConfig {
    /// Every contract §12 default.
    fn default() -> Self {
        Self {
            base_url: "https://v2api.tradesmartonline.in/NorenWClientAPIv2".to_owned(),
            ws_url: "wss://v2api.tradesmartonline.in/NorenWSAPI/".to_owned(),
            authorize_url: "https://v2api.tradesmartonline.in/OAuthlogin/authorize/oauth"
                .to_owned(),
            script_master_base_url: "https://v2api.tradesmartonline.in".to_owned(),
            environment: None,
            connect_timeout: Duration::from_secs(5),
            read_timeout: Duration::from_secs(10),
            max_retries: 2,
            backoff_base: Duration::from_millis(500),
            backoff_cap: Duration::from_secs(8),
            rate_limit_mode: RateLimitMode::Wait,
            order_rate_limit_max_wait: Duration::from_secs(1),
            order_rate_limit_per_second: 10,
            order_rate_limit_per_minute: 600,
            algo_id: None,
            user_agent: format!("tradesmart-rust/{VERSION}"),
            log_payloads: false,
            check_token_expiry: true,
            heartbeat_interval: Duration::from_secs(30),
            ws_auth_timeout: Duration::from_secs(10),
            reconnect_max_attempts: Some(20),
            reconnect_backoff_base: Duration::from_secs(1),
            reconnect_backoff_cap: Duration::from_secs(60),
            keepalive_expiry: Duration::from_secs(50),
            max_connections: 10,
            max_keepalive_connections: 5,
            stream_backlog_limit: 1000,
            script_master_refresh_time: "07:00".to_owned(),
            script_master_recheck_minutes: 15,
            instruments_dir: None,
        }
    }
}

impl fmt::Debug for ClientConfig {
    /// Every setting except the algo ID, which only shows whether one is set.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientConfig")
            .field("base_url", &self.base_url)
            .field("ws_url", &self.ws_url)
            .field("authorize_url", &self.authorize_url)
            .field("script_master_base_url", &self.script_master_base_url)
            .field("environment", &self.environment)
            .field("connect_timeout", &self.connect_timeout)
            .field("read_timeout", &self.read_timeout)
            .field("max_retries", &self.max_retries)
            .field("backoff_base", &self.backoff_base)
            .field("backoff_cap", &self.backoff_cap)
            .field("rate_limit_mode", &self.rate_limit_mode)
            .field("order_rate_limit_max_wait", &self.order_rate_limit_max_wait)
            .field(
                "order_rate_limit_per_second",
                &self.order_rate_limit_per_second,
            )
            .field(
                "order_rate_limit_per_minute",
                &self.order_rate_limit_per_minute,
            )
            .field("algo_id", &self.algo_id.as_ref().map(|_| "<set>"))
            .field("user_agent", &self.user_agent)
            .field("log_payloads", &self.log_payloads)
            .field("check_token_expiry", &self.check_token_expiry)
            .field("heartbeat_interval", &self.heartbeat_interval)
            .field("ws_auth_timeout", &self.ws_auth_timeout)
            .field("reconnect_max_attempts", &self.reconnect_max_attempts)
            .field("reconnect_backoff_base", &self.reconnect_backoff_base)
            .field("reconnect_backoff_cap", &self.reconnect_backoff_cap)
            .field("keepalive_expiry", &self.keepalive_expiry)
            .field("max_connections", &self.max_connections)
            .field("max_keepalive_connections", &self.max_keepalive_connections)
            .field("stream_backlog_limit", &self.stream_backlog_limit)
            .field(
                "script_master_refresh_time",
                &self.script_master_refresh_time,
            )
            .field(
                "script_master_recheck_minutes",
                &self.script_master_recheck_minutes,
            )
            .field("instruments_dir", &self.instruments_dir)
            .finish()
    }
}

/// The longest duration a setting takes: one day. A longer one is refused as not finite, so every deadline the SDK
/// computes from a setting (the REST total deadline is six read timeouts) fits an `Instant`.
const MAX_DURATION: Duration = Duration::from_secs(24 * 60 * 60);

/// `HH:MM`, 24-hour, ASCII digits.
fn is_hh_mm(text: &str) -> bool {
    match text.as_bytes() {
        [h1, h2, b':', m1, m2] => {
            let hour_ok = match h1 {
                b'0' | b'1' => h2.is_ascii_digit(),
                b'2' => matches!(h2, b'0'..=b'3'),
                _ => false,
            };
            hour_ok && matches!(m1, b'0'..=b'5') && m2.is_ascii_digit()
        }
        _ => false,
    }
}

/// The host of an absolute URL (`<scheme>://[user@]host[:port][/...]`), without the brackets of an IPv6 literal;
/// `None` when it has no `://`.
fn url_host(url: &str) -> Option<&str> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if let Some(literal) = host_port.strip_prefix('[') {
        return literal.split_once(']').map(|(host, _)| host);
    }
    Some(host_port.split(':').next().unwrap_or(""))
}

/// Whether `url` names a loopback host, from the text alone (no DNS): `localhost` (any case), an address in
/// `127.0.0.0/8`, or `::1` (also as an IPv4-mapped `127.x` address).
fn is_loopback_url(url: &str) -> bool {
    let Some(host) = url_host(url) else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback(),
        Ok(std::net::IpAddr::V6(ip)) => {
            ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        Err(_) => false,
    }
}

/// Whether `url` uses the plain scheme `plain` (`http://`, `ws://`; case ignored) to a host that is not loopback.
fn plaintext_remote(url: &str, plain: &str) -> bool {
    url.get(..plain.len())
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case(plain))
        && !is_loopback_url(url)
}

impl ClientConfig {
    /// The REST settings (`base_url`, `authorize_url`, `script_master_base_url`, in that order) whose URL is plain
    /// `http://` to a host that is not loopback.
    pub(crate) fn plaintext_rest_settings(&self) -> Vec<&'static str> {
        [
            ("base_url", &self.base_url),
            ("authorize_url", &self.authorize_url),
            ("script_master_base_url", &self.script_master_base_url),
        ]
        .into_iter()
        .filter(|(_, url)| plaintext_remote(url, "http://"))
        .map(|(name, _)| name)
        .collect()
    }

    /// One WARNING on `tradesmart.transport` per REST setting whose URL is plain `http://` to a host that is not
    /// loopback (a client is being built), naming the setting, never the URL.
    pub(crate) fn warn_plaintext_rest(&self) {
        for name in self.plaintext_rest_settings() {
            ts_warn!(
                T_TRANSPORT,
                SafeText::owned(format!(
                    "{name} uses plain http:// to a host that is not loopback: the access token and every request \
                     travel unencrypted, and HTTPS_PROXY is not used"
                ))
            );
        }
    }

    /// One WARNING on `tradesmart.stream` when `ws_url` is plain `ws://` to a host that is not loopback (a stream is
    /// being built), naming the setting, never the URL.
    pub(crate) fn warn_plaintext_ws(&self) {
        if plaintext_remote(&self.ws_url, "ws://") {
            ts_warn!(
                T_STREAM,
                SafeText::new(
                    "ws_url uses plain ws:// to a host that is not loopback: the access token and every message \
                     travel unencrypted, and HTTPS_PROXY is not used"
                )
            );
        }
    }

    /// Checks every setting in the contract's order. The message names the setting and never echoes its value.
    pub(crate) fn validate(&self) -> Result<(), Error> {
        for (name, url) in [
            ("base_url", &self.base_url),
            ("authorize_url", &self.authorize_url),
            ("script_master_base_url", &self.script_master_base_url),
        ] {
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return Err(Error::configuration(&format!(
                    "{name} must start with http:// or https://"
                )));
            }
        }
        if !(self.ws_url.starts_with("ws://") || self.ws_url.starts_with("wss://")) {
            return Err(Error::configuration(
                "ws_url must start with ws:// or wss://",
            ));
        }
        for (name, value) in [
            ("connect_timeout", self.connect_timeout),
            ("read_timeout", self.read_timeout),
            ("backoff_base", self.backoff_base),
            ("backoff_cap", self.backoff_cap),
            ("heartbeat_interval", self.heartbeat_interval),
            ("ws_auth_timeout", self.ws_auth_timeout),
            ("reconnect_backoff_base", self.reconnect_backoff_base),
            ("reconnect_backoff_cap", self.reconnect_backoff_cap),
            ("keepalive_expiry", self.keepalive_expiry),
        ] {
            if value.is_zero() || value > MAX_DURATION {
                return Err(Error::configuration(&format!(
                    "{name} must be a finite positive number"
                )));
            }
        }
        if self.order_rate_limit_max_wait > MAX_DURATION {
            return Err(Error::configuration(
                "order_rate_limit_max_wait must be a finite number >= 0",
            ));
        }
        for (name, value) in [
            ("max_connections", self.max_connections),
            ("max_keepalive_connections", self.max_keepalive_connections),
            ("stream_backlog_limit", self.stream_backlog_limit),
        ] {
            if value < 1 {
                return Err(Error::configuration(&format!(
                    "{name} must be an integer >= 1"
                )));
            }
        }
        if self.script_master_recheck_minutes < 1 {
            return Err(Error::configuration(
                "script_master_recheck_minutes must be an integer >= 1",
            ));
        }
        if self.max_keepalive_connections > self.max_connections {
            return Err(Error::configuration(
                "max_keepalive_connections must be <= max_connections",
            ));
        }
        if !self.user_agent.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
            return Err(Error::configuration(
                "user_agent must contain only printable ASCII characters (no control characters)",
            ));
        }
        if !is_hh_mm(&self.script_master_refresh_time) {
            return Err(Error::configuration(
                "script_master_refresh_time must be HH:MM (24-hour, IST)",
            ));
        }
        let per_second = self.order_rate_limit_per_second;
        if !(1..=30).contains(&per_second) {
            return Err(Error::configuration(
                "order_rate_limit_per_second must be an integer from 1 to 30",
            ));
        }
        let per_minute = self.order_rate_limit_per_minute;
        if !(1..=600).contains(&per_minute) {
            return Err(Error::configuration(
                "order_rate_limit_per_minute must be an integer from 1 to 600",
            ));
        }
        if per_minute < per_second {
            return Err(Error::configuration(
                "order_rate_limit_per_minute must be at least order_rate_limit_per_second",
            ));
        }
        if self.algo_id.as_deref().is_some_and(|a| a.trim().is_empty()) {
            return Err(Error::configuration(
                "algo_id must be a non-blank string or None",
            ));
        }
        if per_second > 10 && self.algo_id.is_none() {
            return Err(Error::configuration(
                "order_rate_limit_per_second above 10 needs algo_id (TradeSmart requires an algo ID for more than 10 orders per second)",
            ));
        }
        if self.instruments_dir.as_deref().is_some_and(|d| {
            d.to_str()
                .map_or(d.as_os_str().is_empty(), |t| t.trim().is_empty())
        }) {
            return Err(Error::configuration(
                "instruments_dir must be a non-empty path or None",
            ));
        }
        Ok(())
    }

    /// Builds a configuration from untyped values on top of the defaults, validating them as the contract does:
    /// a number is an integer or a float (never a boolean or a string) and finite, an integer setting refuses
    /// every float (also `2.0`), the text settings need text and the flags booleans. A trailing `/` of `base_url`
    /// is stripped. An unknown name is refused with `unknown setting <name>` (the name redacted, never a value);
    /// a repeated name takes its last value.
    ///
    /// # Errors
    /// `Error::Configuration`: the first unknown name in `values`; else the wrong type of the setting that comes
    /// first in the contract's table (§12), whatever the order of `values`; else the first bad value as
    /// validation checks them.
    pub fn from_map(values: &[(&str, ConfigValue)]) -> Result<ClientConfig, Error> {
        let mut cfg = ClientConfig::default();
        let mut type_failures: [Option<Error>; SETTINGS.len()] = std::array::from_fn(|_| None);
        for (name, value) in values {
            let Some(slot) = SETTINGS
                .iter()
                .position(|setting| setting == name)
                .and_then(|index| type_failures.get_mut(index))
            else {
                return Err(unknown_setting(name));
            };
            *slot = cfg.assign(name, value).err();
        }
        if let Some(first) = type_failures.into_iter().flatten().next() {
            return Err(first);
        }
        cfg.validate()?;
        let trimmed = cfg.base_url.trim_end_matches('/').len();
        cfg.base_url.truncate(trimmed);
        Ok(cfg)
    }

    fn assign(&mut self, name: &str, value: &ConfigValue) -> Result<(), Error> {
        match name {
            "base_url" => self.base_url = text(name, value)?,
            "ws_url" => self.ws_url = text(name, value)?,
            "authorize_url" => self.authorize_url = text(name, value)?,
            "script_master_base_url" => self.script_master_base_url = text(name, value)?,
            "environment" => {
                self.environment = match value {
                    ConfigValue::Null => None,
                    ConfigValue::Text(t) => Some(t.parse::<Environment>()?),
                    _ => return Err(bad_environment()),
                };
            }
            "user_agent" => self.user_agent = text(name, value)?,
            "script_master_refresh_time" => self.script_master_refresh_time = text(name, value)?,
            "connect_timeout" => self.connect_timeout = duration(name, value, false)?,
            "read_timeout" => self.read_timeout = duration(name, value, false)?,
            "backoff_base" => self.backoff_base = duration(name, value, false)?,
            "backoff_cap" => self.backoff_cap = duration(name, value, false)?,
            "heartbeat_interval" => self.heartbeat_interval = duration(name, value, false)?,
            "ws_auth_timeout" => self.ws_auth_timeout = duration(name, value, false)?,
            "reconnect_backoff_base" => {
                self.reconnect_backoff_base = duration(name, value, false)?;
            }
            "reconnect_backoff_cap" => self.reconnect_backoff_cap = duration(name, value, false)?,
            "keepalive_expiry" => self.keepalive_expiry = duration(name, value, false)?,
            "order_rate_limit_max_wait" => {
                self.order_rate_limit_max_wait = duration(name, value, true)?;
            }
            "max_retries" => self.max_retries = int_from(name, value, 0)?,
            "script_master_recheck_minutes" => {
                self.script_master_recheck_minutes = int_from(name, value, 1)?;
            }
            "max_connections" => self.max_connections = int_from(name, value, 1)?,
            "max_keepalive_connections" => {
                self.max_keepalive_connections = int_from(name, value, 1)?;
            }
            "stream_backlog_limit" => self.stream_backlog_limit = int_from(name, value, 1)?,
            "reconnect_max_attempts" => {
                self.reconnect_max_attempts = match value {
                    ConfigValue::Null => None,
                    ConfigValue::Int(n) => Some(u32::try_from(*n).map_err(|_| {
                        Error::configuration(
                            "reconnect_max_attempts must be an integer >= 0 or None",
                        )
                    })?),
                    _ => {
                        return Err(Error::configuration(
                            "reconnect_max_attempts must be an integer >= 0 or None",
                        ));
                    }
                };
            }
            "order_rate_limit_per_second" => {
                self.order_rate_limit_per_second = ranged(
                    value,
                    "order_rate_limit_per_second must be an integer from 1 to 30",
                )?;
            }
            "order_rate_limit_per_minute" => {
                self.order_rate_limit_per_minute = ranged(
                    value,
                    "order_rate_limit_per_minute must be an integer from 1 to 600",
                )?;
            }
            "rate_limit_mode" => {
                self.rate_limit_mode = match value {
                    ConfigValue::Text(t) if t == "wait" => RateLimitMode::Wait,
                    ConfigValue::Text(t) if t == "raise" => RateLimitMode::Raise,
                    _ => {
                        return Err(Error::configuration(
                            "rate_limit_mode must be 'wait' or 'raise'",
                        ));
                    }
                };
            }
            "log_payloads" => self.log_payloads = flag(name, value)?,
            "check_token_expiry" => self.check_token_expiry = flag(name, value)?,
            "algo_id" => {
                self.algo_id = optional_text(value, "algo_id must be a non-blank string or None")?;
            }
            "instruments_dir" => {
                self.instruments_dir =
                    optional_text(value, "instruments_dir must be a non-empty path or None")?
                        .map(PathBuf::from);
            }
            // `from_map` refuses a name outside `SETTINGS` before it gets here.
            _ => return Err(unknown_setting(name)),
        }
        Ok(())
    }
}

/// The setting names of contract §12, in its table's order (the order `from_map` reports wrong types in).
const SETTINGS: [&str; 30] = [
    "base_url",
    "ws_url",
    "authorize_url",
    "script_master_base_url",
    "environment",
    "connect_timeout",
    "read_timeout",
    "max_retries",
    "backoff_base",
    "backoff_cap",
    "rate_limit_mode",
    "order_rate_limit_max_wait",
    "order_rate_limit_per_second",
    "order_rate_limit_per_minute",
    "algo_id",
    "user_agent",
    "log_payloads",
    "check_token_expiry",
    "heartbeat_interval",
    "ws_auth_timeout",
    "reconnect_max_attempts",
    "reconnect_backoff_base",
    "reconnect_backoff_cap",
    "keepalive_expiry",
    "max_connections",
    "max_keepalive_connections",
    "stream_backlog_limit",
    "script_master_refresh_time",
    "script_master_recheck_minutes",
    "instruments_dir",
];

/// `unknown setting <name>`, the name redacted (it is the caller's own key, never a setting's value).
fn unknown_setting(name: &str) -> Error {
    Error::configuration(&format!("unknown setting {}", redact(name)))
}

fn text(name: &str, value: &ConfigValue) -> Result<String, Error> {
    match value {
        ConfigValue::Text(t) => Ok(t.clone()),
        _ => Err(Error::configuration(&format!("{name} must be a string"))),
    }
}

fn optional_text(value: &ConfigValue, message: &str) -> Result<Option<String>, Error> {
    match value {
        ConfigValue::Null => Ok(None),
        ConfigValue::Text(t) => Ok(Some(t.clone())),
        _ => Err(Error::configuration(message)),
    }
}

fn flag(name: &str, value: &ConfigValue) -> Result<bool, Error> {
    match value {
        ConfigValue::Bool(b) => Ok(*b),
        _ => Err(Error::configuration(&format!(
            "{name} must be True or False"
        ))),
    }
}

/// A number of seconds (an integer or a finite float, never a boolean or a string); positive unless `allow_zero`.
fn duration(name: &str, value: &ConfigValue, allow_zero: bool) -> Result<Duration, Error> {
    let parsed = match value {
        ConfigValue::Int(n) => u64::try_from(*n).ok().map(Duration::from_secs),
        ConfigValue::Float(f) => Duration::try_from_secs_f64(*f).ok(),
        _ => None,
    };
    match parsed {
        Some(d) if d <= MAX_DURATION && (allow_zero || !d.is_zero()) => Ok(d),
        _ if allow_zero => Err(Error::configuration(&format!(
            "{name} must be a finite number >= 0"
        ))),
        _ => Err(Error::configuration(&format!(
            "{name} must be a finite positive number"
        ))),
    }
}

/// An integer (never a float or a boolean) of at least `minimum`.
fn int_from<T: TryFrom<i64>>(name: &str, value: &ConfigValue, minimum: i64) -> Result<T, Error> {
    let ConfigValue::Int(n) = value else {
        return Err(int_message(name, minimum));
    };
    if *n < minimum {
        return Err(int_message(name, minimum));
    }
    T::try_from(*n).map_err(|_| int_message(name, minimum))
}

fn int_message(name: &str, minimum: i64) -> Error {
    Error::configuration(&format!("{name} must be an integer >= {minimum}"))
}

/// An integer that fits `u32`; the range itself is checked by `validate` (with the same `message`).
fn ranged(value: &ConfigValue, message: &str) -> Result<u32, Error> {
    match value {
        ConfigValue::Int(n) => u32::try_from(*n).map_err(|_| Error::configuration(message)),
        _ => Err(Error::configuration(message)),
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::field_reassign_with_default
)]
mod tests {
    use std::time::Duration;

    use super::{ClientConfig, ConfigValue, RateLimitMode};
    use crate::error::Error;

    fn message(err: Error) -> String {
        assert!(err.is_configuration(), "{err:?}");
        err.to_string()
    }

    #[test]
    fn default_is_valid_with_the_contract_defaults() {
        let cfg = ClientConfig::default();
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.user_agent, "tradesmart-rust/2.4.0");
        assert_eq!(cfg.connect_timeout, Duration::from_secs(5));
        assert_eq!(cfg.backoff_base, Duration::from_millis(500));
        assert_eq!(cfg.reconnect_max_attempts, Some(20));
        assert_eq!(cfg.rate_limit_mode, RateLimitMode::Wait);
        assert_eq!(cfg.order_rate_limit_per_minute, 600);
    }

    #[test]
    fn zero_max_connections_is_refused() {
        let cfg = ClientConfig {
            max_connections: 0,
            ..ClientConfig::default()
        };
        assert_eq!(
            message(cfg.validate().unwrap_err()),
            "max_connections must be an integer >= 1"
        );
    }

    #[test]
    fn zero_duration_is_refused_but_zero_max_wait_is_allowed() {
        let mut cfg = ClientConfig::default();
        cfg.read_timeout = Duration::ZERO;
        assert_eq!(
            message(cfg.validate().unwrap_err()),
            "read_timeout must be a finite positive number"
        );
        let mut cfg = ClientConfig::default();
        cfg.order_rate_limit_max_wait = Duration::ZERO;
        assert!(cfg.validate().is_ok());
    }

    /// Every duration setting, with a setter, for the bound tests.
    #[allow(clippy::type_complexity)]
    const DURATIONS: [(&str, fn(&mut ClientConfig, Duration)); 10] = [
        ("connect_timeout", |c, d| c.connect_timeout = d),
        ("read_timeout", |c, d| c.read_timeout = d),
        ("backoff_base", |c, d| c.backoff_base = d),
        ("backoff_cap", |c, d| c.backoff_cap = d),
        ("order_rate_limit_max_wait", |c, d| {
            c.order_rate_limit_max_wait = d;
        }),
        ("heartbeat_interval", |c, d| c.heartbeat_interval = d),
        ("ws_auth_timeout", |c, d| c.ws_auth_timeout = d),
        ("reconnect_backoff_base", |c, d| {
            c.reconnect_backoff_base = d
        }),
        ("reconnect_backoff_cap", |c, d| c.reconnect_backoff_cap = d),
        ("keepalive_expiry", |c, d| c.keepalive_expiry = d),
    ];

    fn bound_message(name: &str) -> String {
        if name == "order_rate_limit_max_wait" {
            format!("{name} must be a finite number >= 0")
        } else {
            format!("{name} must be a finite positive number")
        }
    }

    #[test]
    fn a_duration_above_one_day_is_refused_and_one_day_is_allowed() {
        for (name, set) in DURATIONS {
            for huge in [
                Duration::MAX,
                Duration::from_secs(86_400) + Duration::from_nanos(1),
            ] {
                let mut cfg = ClientConfig::default();
                set(&mut cfg, huge);
                assert_eq!(
                    message(cfg.validate().unwrap_err()),
                    bound_message(name),
                    "{name}"
                );
            }
            let mut cfg = ClientConfig::default();
            set(&mut cfg, Duration::from_secs(86_400));
            assert!(cfg.validate().is_ok(), "{name}");
        }
    }

    #[test]
    fn from_map_refuses_a_huge_duration() {
        for (name, _) in DURATIONS {
            for huge in [
                ConfigValue::Float(1e300),
                ConfigValue::Float(86_400.5),
                ConfigValue::Int(i64::MAX),
                ConfigValue::Int(86_401),
            ] {
                let err = ClientConfig::from_map(&[(name, huge.clone())]).unwrap_err();
                assert_eq!(message(err), bound_message(name), "{name} {huge:?}");
            }
            assert!(ClientConfig::from_map(&[(name, ConfigValue::Int(86_400))]).is_ok());
        }
    }

    #[test]
    fn per_second_above_ten_needs_an_algo_id() {
        let mut cfg = ClientConfig::default();
        cfg.order_rate_limit_per_second = 11;
        assert_eq!(
            message(cfg.validate().unwrap_err()),
            "order_rate_limit_per_second above 10 needs algo_id (TradeSmart requires an algo ID for more than 10 orders per second)"
        );
        cfg.algo_id = Some("153763".to_owned());
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn per_minute_never_below_per_second() {
        let mut cfg = ClientConfig::default();
        cfg.order_rate_limit_per_minute = 5;
        assert_eq!(
            message(cfg.validate().unwrap_err()),
            "order_rate_limit_per_minute must be at least order_rate_limit_per_second"
        );
    }

    #[test]
    fn from_map_strips_the_trailing_slash() {
        let cfg = ClientConfig::from_map(&[(
            "base_url",
            ConfigValue::Text("https://x.example/api//".to_owned()),
        )])
        .unwrap();
        assert_eq!(cfg.base_url, "https://x.example/api");
    }

    #[test]
    fn from_map_refuses_an_unknown_setting_without_echoing_a_value() {
        let err = ClientConfig::from_map(&[("nope", ConfigValue::Text("secret-value".to_owned()))])
            .unwrap_err();
        let text = message(err);
        assert!(!text.contains("secret-value"), "{text}");
    }

    #[test]
    fn from_map_names_the_unknown_setting_redacted() {
        let err = ClientConfig::from_map(&[("nope", ConfigValue::Int(1))]).unwrap_err();
        assert_eq!(message(err), "unknown setting nope");
        let err = ClientConfig::from_map(&[("secret_key=abc", ConfigValue::Int(1))]).unwrap_err();
        assert_eq!(message(err), "unknown setting secret_key=***");
    }

    #[test]
    fn the_contract_order_lists_every_setting_once() {
        let mut names = super::SETTINGS.to_vec();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), super::SETTINGS.len());
        // Every listed name is a setting: none is refused as unknown.
        for name in super::SETTINGS {
            let mut cfg = ClientConfig::default();
            if let Err(err) = cfg.assign(name, &ConfigValue::Float(f64::NAN)) {
                assert!(message(err).starts_with(name), "{name}");
            }
        }
    }

    #[test]
    fn from_map_reports_the_first_type_failure_in_contract_order() {
        // connect_timeout comes before max_connections and log_payloads in contract §12, whatever the map's order.
        let bad = [
            ("log_payloads", ConfigValue::Int(1)),
            ("max_connections", ConfigValue::Text("x".to_owned())),
            ("connect_timeout", ConfigValue::Text("x".to_owned())),
        ];
        let mut reversed = bad.clone();
        reversed.reverse();
        for values in [&bad[..], &reversed[..]] {
            assert_eq!(
                message(ClientConfig::from_map(values).unwrap_err()),
                "connect_timeout must be a finite positive number"
            );
        }
        // A type failure comes before a bad value of a setting earlier in the contract.
        let err = ClientConfig::from_map(&[
            ("base_url", ConfigValue::Text("ftp://x".to_owned())),
            ("stream_backlog_limit", ConfigValue::Bool(true)),
        ])
        .unwrap_err();
        assert_eq!(message(err), "stream_backlog_limit must be an integer >= 1");
        // A repeated name takes its last value: a later good value clears an earlier bad one.
        let cfg = ClientConfig::from_map(&[
            ("max_retries", ConfigValue::Text("x".to_owned())),
            ("max_retries", ConfigValue::Int(3)),
        ])
        .unwrap();
        assert_eq!(cfg.max_retries, 3);
    }

    #[test]
    fn from_map_huge_or_negative_integers_are_refused() {
        for v in [i64::MAX, -1] {
            let err = ClientConfig::from_map(&[("max_retries", ConfigValue::Int(v))]).unwrap_err();
            assert_eq!(message(err), "max_retries must be an integer >= 0");
        }
    }

    #[test]
    fn debug_hides_the_algo_id() {
        let cfg = ClientConfig {
            algo_id: Some("153763".to_owned()),
            ..ClientConfig::default()
        };
        let text = format!("{cfg:?}");
        assert!(!text.contains("153763"), "{text}");
        assert!(text.contains("algo_id"), "{text}");
    }

    #[test]
    fn validation_message_never_echoes_the_value() {
        let cfg = ClientConfig {
            user_agent: "bad\r\nX-Evil: 1".to_owned(),
            ..ClientConfig::default()
        };
        let text = message(cfg.validate().unwrap_err());
        assert!(!text.contains("X-Evil"), "{text}");
    }

    #[test]
    fn refresh_time_checks_hh_mm() {
        for good in ["00:00", "07:00", "23:59"] {
            let cfg = ClientConfig {
                script_master_refresh_time: good.to_owned(),
                ..ClientConfig::default()
            };
            assert!(cfg.validate().is_ok(), "{good}");
        }
        for bad in [
            "7:00", "24:00", "12:60", "12:5", "ab:cd", "", "07:000", "07-00",
        ] {
            let cfg = ClientConfig {
                script_master_refresh_time: bad.to_owned(),
                ..ClientConfig::default()
            };
            assert_eq!(
                message(cfg.validate().unwrap_err()),
                "script_master_refresh_time must be HH:MM (24-hour, IST)",
                "{bad}"
            );
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod plaintext_tests {
    use std::sync::Arc;

    use super::{ClientConfig, is_loopback_url, url_host};
    use crate::client::{AsyncTradeSmart, ClientOptions};
    use crate::stream::{AsyncTradeSmartStream, StreamOptions};
    use crate::testsupport::memory_transport::MemoryTransport;
    use crate::testsupport::{capture_logs, logged, test_env};

    #[test]
    fn loopback_is_read_from_the_url_alone() {
        for url in [
            "http://localhost/x",
            "http://LOCALHOST:8080",
            "http://127.0.0.1:1/api",
            "ws://127.9.8.7:9/NorenWSAPI/",
            "http://[::1]:8080/x",
            "http://[::ffff:127.0.0.1]/",
            "http://user@127.0.0.1:1/x",
        ] {
            assert!(is_loopback_url(url), "{url}");
        }
        for url in [
            "http://example.test/x",
            "http://localhost.example.test",
            "http://128.0.0.1",
            "http://[::2]/",
            "http://127.0.0.1.example.test/",
            "http://127.0.0.1@example.test/",
            "no scheme",
        ] {
            assert!(!is_loopback_url(url), "{url}");
        }
        assert_eq!(url_host("http://a.test:1/b?c#d"), Some("a.test"));
        assert_eq!(url_host("http://[::1]:8080"), Some("::1"));
    }

    fn remote_config() -> ClientConfig {
        ClientConfig {
            base_url: "http://api.example.test/NorenWClientAPI".to_owned(),
            authorize_url: "https://login.example.test/authorize".to_owned(),
            script_master_base_url: "http://files.example.test".to_owned(),
            ws_url: "ws://stream.example.test/NorenWSAPI/".to_owned(),
            ..ClientConfig::default()
        }
    }

    fn client(config: ClientConfig) {
        let env = Arc::new(test_env());
        let options = ClientOptions::default().config(config);
        AsyncTradeSmart::with_deps("TEST123", options, MemoryTransport::new(), env).unwrap();
    }

    #[test]
    fn a_client_warns_once_per_plain_http_setting_to_a_remote_host_naming_it_never_the_url() {
        let (logs, _guard) = capture_logs();
        client(remote_config());
        let text = logs.text();
        let tail =
            ": the access token and every request travel unencrypted, and HTTPS_PROXY is not used";
        assert_eq!(
            logged(&text, "WARN", "tradesmart.transport"),
            [
                format!("base_url uses plain http:// to a host that is not loopback{tail}"),
                format!(
                    "script_master_base_url uses plain http:// to a host that is not loopback{tail}"
                ),
            ],
            "{text}"
        );
        assert!(!text.contains("example.test"), "{text}");
    }

    #[test]
    fn https_and_loopback_urls_are_silent() {
        let (logs, _guard) = capture_logs();
        client(ClientConfig::default());
        client(ClientConfig {
            base_url: "http://127.0.0.1:1/api".to_owned(),
            authorize_url: "http://localhost:8080/authorize".to_owned(),
            script_master_base_url: "http://[::1]:9".to_owned(),
            ..ClientConfig::default()
        });
        assert!(logs.text().is_empty(), "{}", logs.text());
    }

    #[tokio::test]
    async fn a_stream_warns_for_a_plain_ws_url_to_a_remote_host() {
        let (logs, _guard) = capture_logs();
        let options = StreamOptions::default()
            .access_token("synthetic-stream-token")
            .config(remote_config());
        let stream = AsyncTradeSmartStream::new("TEST123", options).unwrap();
        stream.close().await;
        let quiet = StreamOptions::default()
            .access_token("synthetic-stream-token")
            .config(ClientConfig {
                ws_url: "ws://127.0.0.1:9/NorenWSAPI/".to_owned(),
                ..ClientConfig::default()
            });
        AsyncTradeSmartStream::new("TEST123", quiet)
            .unwrap()
            .close()
            .await;
        let text = logs.text();
        assert_eq!(
            logged(&text, "WARN", "tradesmart.stream"),
            [
                "ws_url uses plain ws:// to a host that is not loopback: the access token and every message \
                 travel unencrypted, and HTTPS_PROXY is not used"
            ],
            "{text}"
        );
        assert!(!text.contains("example.test"), "{text}");
    }
}
