//! The login helpers (contract §6.1–6.3): the authorize URL, the `GenAcsTok` checksum and [`AccessToken`] with its
//! 06:00 IST expiry.

use std::fmt;

use chrono::{DateTime, FixedOffset, TimeDelta, TimeZone, Utc};
use ring::digest;

use crate::config::ClientConfig;
use crate::core::fields::{field_str, py_strip};
use crate::environments::{Environment, login_hint, resolve_config};
use crate::error::Error;
use crate::raw::{RawObject, RawValue};
use crate::secret::Secret;
use crate::time_input::IST;

/// The error text of a token that cannot be sent in a header (contract §6.3).
pub(crate) const UNSENDABLE_TOKEN: &str = "access_token must contain only printable ASCII characters (no spaces, \
     line breaks or other control characters); check how the token was copied or read";

/// The checksum of the login (contract §6.2): the lowercase hex SHA-256 of the UTF-8 bytes of
/// `app_key + secret_key + code`, plain concatenation, no separators.
///
/// # Errors
///
/// `Error::Configuration` when any part is empty; the message never shows a part.
pub fn compute_checksum(app_key: &str, secret_key: &str, code: &str) -> Result<String, Error> {
    if app_key.is_empty() || secret_key.is_empty() || code.is_empty() {
        return Err(Error::configuration(
            "app_key, secret_key and code must all be non-empty",
        ));
    }
    // Hashed part by part, so the joined secret text is never held in a buffer of its own.
    let mut context = digest::Context::new(&digest::SHA256);
    for part in [app_key, secret_key, code] {
        context.update(part.as_bytes());
    }
    let sum = context.finish();
    let mut out = String::with_capacity(64);
    for byte in sum.as_ref() {
        out.push(hex_digit(byte >> 4));
        out.push(hex_digit(byte & 0x0f));
    }
    Ok(out)
}

/// The lowercase hex digit of `nibble` (0 to 15).
fn hex_digit(nibble: u8) -> char {
    char::from(if nibble < 10 {
        b'0' + nibble
    } else {
        b'a' + (nibble - 10)
    })
}

/// The login page address the user opens in a browser (contract §6.1): `config.authorize_url` followed by
/// `?client_id=` and the app key percent-encoded (every byte other than `A-Z a-z 0-9 - . _ ~` is encoded).
///
/// The configuration's environment is resolved first, as a client does (contract §6.8): in the sandbox an
/// `authorize_url` left at its production default becomes the sandbox login page, and the production host is refused.
///
/// # Errors
///
/// `Error::Configuration` when `app_key` is empty, the sandbox is asked for with a production host in `authorize_url`
/// (or `base_url`, `ws_url`), or `config.authorize_url` does not start with `http://` or `https://`.
pub fn build_authorize_url(config: &ClientConfig, app_key: &str) -> Result<String, Error> {
    // The environment decides the address (as a client resolves it): a sandbox configuration never gets the
    // production login page, and the production host is refused in the sandbox.
    let resolved = resolve_config(config, None, Environment::Production)?;
    let base = &resolved.authorize_url;
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err(Error::configuration(
            "authorize_url must start with http:// or https://",
        ));
    }
    if app_key.is_empty() {
        return Err(Error::configuration("app_key must not be empty"));
    }
    let mut out = String::with_capacity(base.len() + 11 + app_key.len() * 3);
    out.push_str(base);
    out.push_str("?client_id=");
    for &byte in app_key.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(hex_digit(byte >> 4).to_ascii_uppercase());
            out.push(hex_digit(byte & 0x0f).to_ascii_uppercase());
        }
    }
    Ok(out)
}

/// The first 06:00 IST strictly after `issued_at`, at +05:30 (contract §6.3; IST has no daylight saving).
/// `None` only at the very end of the representable time range.
pub(crate) fn next_expiry<Tz: TimeZone>(issued_at: &DateTime<Tz>) -> Option<DateTime<FixedOffset>> {
    // Checked arithmetic only: chrono's `date_naive()` panics when the local time leaves its range.
    let local = issued_at.naive_utc().checked_add_offset(IST)?;
    let mut six = local.date().and_hms_opt(6, 0, 0)?;
    if six <= local {
        six = six.checked_add_signed(TimeDelta::try_days(1)?)?;
    }
    IST.from_local_datetime(&six).single()
}

/// `token` stripped of surrounding whitespace (the line break of a token read from a file), or
/// `Error::Configuration` when it is then empty or holds anything but visible ASCII (U+0021 to U+007E), so it can
/// always be sent in a header. The error never shows the token.
pub(crate) fn check_token_text(token: &str) -> Result<&str, Error> {
    let text = py_strip(token);
    if text.is_empty() {
        return Err(Error::configuration("access_token must not be empty"));
    }
    if !is_sendable_token(text) {
        return Err(Error::configuration(UNSENDABLE_TOKEN));
    }
    Ok(text)
}

/// True when every byte of `token` is visible ASCII (U+0021 to U+007E).
pub(crate) fn is_sendable_token(token: &str) -> bool {
    token.bytes().all(|b| matches!(b, b'!'..=b'~'))
}

/// `t` as the token file writes it, at +05:30 (the `Debug` of [`AccessToken`]).
fn ist_text<Tz: TimeZone>(t: &DateTime<Tz>) -> String {
    t.with_timezone(&IST)
        .format("%Y-%m-%dT%H:%M:%S%:z")
        .to_string()
}

/// An access token with its issue time and its expiry, the first 06:00 IST strictly after the issue time (contract
/// §6.3), and the other fields of the `GenAcsTok` reply when it came from
/// [`AsyncTradeSmart::generate_session`](crate::AsyncTradeSmart::generate_session). `Debug` shows the times and the
/// plain fields, and `***` for the token, `susertoken` and `refresh_token`.
#[derive(Clone, PartialEq, Eq)]
pub struct AccessToken {
    token: Secret,
    issued_at: DateTime<Utc>,
    expires_at: DateTime<FixedOffset>,
    susertoken: Option<Secret>,
    refresh_token: Option<Secret>,
    expires_in: Option<String>,
    user_id: Option<String>,
    account_id: Option<String>,
    uname: Option<String>,
}

/// A secret field of the `GenAcsTok` reply: a string, kept as it is; absent or `null` → `None`; any other type fails.
fn secret_field(o: &RawObject, key: &'static str) -> Result<Option<Secret>, &'static str> {
    match o.get(key) {
        None | Some(RawValue::Null) => Ok(None),
        Some(RawValue::String(s)) => Ok(Some(Secret::new(s.as_str()))),
        Some(_) => Err(key),
    }
}

/// A text field of the `GenAcsTok` reply (contract §7.1 text: a string as it is, a number as its exact text, `null`
/// → `None`); a bool, an array or an object fails.
fn text_field(o: &RawObject, key: &'static str) -> Result<Option<String>, &'static str> {
    match o.get(key) {
        None => Ok(None),
        Some(v) => field_str(v).map_err(|_| key),
    }
}

impl AccessToken {
    /// The token issued at `issued_at`, expiring at the first 06:00 IST strictly after it. The token is stripped of
    /// surrounding whitespace and must then be non-empty visible ASCII (U+0021 to U+007E).
    ///
    /// # Errors
    ///
    /// `Error::Configuration` for an empty or unsendable token (the message never shows it), or an `issued_at` so
    /// late that no expiry can be represented.
    pub fn new(token: impl Into<String>, issued_at: DateTime<Utc>) -> Result<Self, Error> {
        // Held as a Secret at once, so the caller's text is wiped with it.
        let given = Secret::new(token);
        let text = check_token_text(given.expose())?;
        let token = if text.len() == given.expose().len() {
            given.clone()
        } else {
            Secret::new(text)
        };
        let expires_at = next_expiry(&issued_at).ok_or_else(|| {
            Error::configuration("issued_at is too late: its expiry cannot be represented")
        })?;
        Ok(Self::until(token, issued_at, expires_at))
    }

    /// A token with the given issue and expiry instants, unchecked (the saved login, whose expiry is the stored one
    /// capped at the 06:00 IST rule).
    pub(crate) fn until(
        token: Secret,
        issued_at: DateTime<Utc>,
        expires_at: DateTime<FixedOffset>,
    ) -> Self {
        Self {
            token,
            issued_at,
            expires_at,
            susertoken: None,
            refresh_token: None,
            expires_in: None,
            user_id: None,
            account_id: None,
            uname: None,
        }
    }

    /// The token of a `GenAcsTok` success `reply` received at `issued_at` (contract §6.3): `access_token` as
    /// [`AccessToken::new`] takes it, `susertoken` and `refresh_token` as secrets, `expires_in`, `uid`, `actid` and
    /// `uname` as text; `expires_in` does not change the expiry. The error is the wire key of the first field that
    /// cannot be read (never its value).
    pub(crate) fn from_response(
        reply: &RawObject,
        issued_at: DateTime<Utc>,
    ) -> Result<Self, &'static str> {
        const ACCESS_TOKEN: &str = "access_token";
        let token = match reply.get(ACCESS_TOKEN) {
            Some(RawValue::String(t)) => check_token_text(t)
                .map(Secret::new)
                .map_err(|_| ACCESS_TOKEN)?,
            _ => return Err(ACCESS_TOKEN),
        };
        let expires_at = next_expiry(&issued_at).ok_or("issued_at")?;
        Ok(Self {
            susertoken: secret_field(reply, "susertoken")?,
            refresh_token: secret_field(reply, "refresh_token")?,
            expires_in: text_field(reply, "expires_in")?,
            user_id: text_field(reply, "uid")?,
            account_id: text_field(reply, "actid")?,
            uname: text_field(reply, "uname")?,
            ..Self::until(token, issued_at, expires_at)
        })
    }

    /// The token. Never log [`Secret::expose`] of it.
    pub fn value(&self) -> &Secret {
        &self.token
    }

    /// The reply's `susertoken`, a secret: never log [`Secret::expose`] of it. `None` unless the token came from
    /// `generate_session` and the reply had one.
    pub fn susertoken(&self) -> Option<&Secret> {
        self.susertoken.as_ref()
    }

    /// The reply's `refresh_token`, a secret: never log [`Secret::expose`] of it. There is no refresh endpoint
    /// (contract §6.3); it is kept as the server sent it.
    pub fn refresh_token(&self) -> Option<&Secret> {
        self.refresh_token.as_ref()
    }

    /// The reply's `expires_in`, as text. It does not decide the expiry: [`AccessToken::expires_at`] does.
    pub fn expires_in(&self) -> Option<&str> {
        self.expires_in.as_deref()
    }

    /// The reply's user id (wire `uid`).
    pub fn user_id(&self) -> Option<&str> {
        self.user_id.as_deref()
    }

    /// The reply's account id (wire `actid`).
    pub fn account_id(&self) -> Option<&str> {
        self.account_id.as_deref()
    }

    /// The reply's user name (wire `uname`).
    pub fn uname(&self) -> Option<&str> {
        self.uname.as_deref()
    }

    /// When the token was issued, in UTC: an instant, as the clock that stamped it gives it.
    pub fn issued_at(&self) -> DateTime<Utc> {
        self.issued_at
    }

    /// When the token expires, at +05:30 (IST): the first 06:00 IST strictly after [`AccessToken::issued_at`]. It
    /// keeps the IST offset because the cap is an IST wall-clock time (06:00 every day); compare it with any
    /// `DateTime`, whose comparison is by instant.
    pub fn expires_at(&self) -> DateTime<FixedOffset> {
        self.expires_at
    }

    /// True once `now` has reached the expiry: `now >= expires_at`, so a token is already expired at the exact
    /// instant of its expiry.
    pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
        now >= self.expires_at
    }
}

/// The one token-expiry check of the SDK (contract §6.3, §9.1): with `check` (`check_token_expiry`) on, a `token`
/// expired at `now` is `Error::Authentication` for `endpoint` (no HTTP status), naming the expiry and the login command;
/// the REST calls (before each call) and the streams (before each connect and reconnect) both use it.
pub(crate) fn check_expiry(
    token: &AccessToken,
    check: bool,
    now: DateTime<Utc>,
    endpoint: &str,
    environment: Environment,
) -> Result<(), Error> {
    if !check || !token.is_expired(now) {
        return Ok(());
    }
    let message = format!(
        "Access token expired at {} (tokens are valid until 06:00 IST); log in again: {}",
        crate::token::store::token_time_text(&token.expires_at()),
        login_hint(environment)
    );
    Err(Error::authentication(crate::error::ApiError::new(
        &message, endpoint, None, None, None, None,
    )))
}

impl fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccessToken")
            .field("issued_at", &format_args!("{}", ist_text(&self.issued_at)))
            .field(
                "expires_at",
                &format_args!("{}", ist_text(&self.expires_at)),
            )
            .field("access_token", &self.token)
            .field("susertoken", &self.susertoken)
            .field("refresh_token", &self.refresh_token)
            .field("expires_in", &self.expires_in)
            .field("user_id", &self.user_id)
            .field("account_id", &self.account_id)
            .field("uname", &self.uname)
            .finish()
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::field_reassign_with_default
)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeDelta};

    const TOKEN: &str = "synthetic-token-0001";

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text).unwrap().to_utc()
    }

    #[test]
    fn the_one_expiry_check_names_the_expiry_the_endpoint_and_the_login() {
        let tok = AccessToken::new(TOKEN, at("2026-11-10T10:00:00+05:30")).unwrap();
        let after = at("2026-11-11T06:00:00+05:30");
        assert!(
            check_expiry(
                &tok,
                true,
                after - TimeDelta::seconds(1),
                "Limits",
                Environment::Production
            )
            .is_ok()
        );
        assert!(check_expiry(&tok, false, after, "Limits", Environment::Production).is_ok());
        let err = check_expiry(&tok, true, after, "Limits", Environment::Production).unwrap_err();
        assert!(err.is_authentication(), "{err}");
        let api = err.as_api().unwrap();
        assert_eq!(api.endpoint, "Limits");
        assert_eq!(api.http_status, None);
        assert_eq!(
            err.to_string(),
            format!(
                "Access token expired at 2026-11-11T06:00:00+05:30 (tokens are valid until 06:00 IST); log in \
                 again: {}",
                crate::env::LOGIN_HINT
            )
        );
        let err = check_expiry(&tok, true, after, "", Environment::Production).unwrap_err();
        assert_eq!(err.as_api().unwrap().endpoint, "");
    }

    #[test]
    fn authorize_url_of_the_default_config() {
        let url = build_authorize_url(&ClientConfig::default(), "ABC").unwrap();
        assert_eq!(
            url,
            "https://v2api.tradesmartonline.in/OAuthlogin/authorize/oauth?client_id=ABC"
        );
    }

    #[test]
    fn authorize_url_encodes_every_reserved_character() {
        let url = build_authorize_url(&ClientConfig::default(), "a b&c=d/é?#%+~-._Z9").unwrap();
        assert!(
            url.ends_with("?client_id=a%20b%26c%3Dd%2F%C3%A9%3F%23%25%2B~-._Z9"),
            "{url}"
        );
    }

    #[test]
    fn authorize_url_keeps_the_configured_address() {
        let mut config = ClientConfig::default();
        config.authorize_url = "http://127.0.0.1:9/auth".to_owned();
        assert_eq!(
            build_authorize_url(&config, "K").unwrap(),
            "http://127.0.0.1:9/auth?client_id=K"
        );
    }

    #[test]
    fn authorize_url_of_a_sandbox_config_is_the_sandbox_login_page() {
        // The free function follows the configuration's environment, as a client does.
        let config = ClientConfig {
            environment: Some(Environment::Sandbox),
            ..ClientConfig::default()
        };
        let url = build_authorize_url(&config, "K").unwrap();
        assert!(
            url.starts_with(crate::config::SANDBOX_AUTHORIZE_URL),
            "{url}"
        );
        assert!(url.ends_with("?client_id=K"), "{url}");
        let production = ClientConfig {
            environment: Some(Environment::Sandbox),
            authorize_url: "https://v2api.tradesmartonline.in/OAuthlogin/x".to_owned(),
            ..ClientConfig::default()
        };
        let err = build_authorize_url(&production, "K").unwrap_err();
        assert_eq!(
            err.to_string(),
            "environment 'sandbox' cannot use the production host in authorize_url"
        );
    }

    #[test]
    fn authorize_url_refusals() {
        let err = build_authorize_url(&ClientConfig::default(), "").unwrap_err();
        assert!(err.is_configuration(), "{err:?}");
        assert!(
            err.to_string().contains("app_key must not be empty"),
            "{err}"
        );
        let mut config = ClientConfig::default();
        config.authorize_url = "ftp://127.0.0.1/auth".to_owned();
        let err = build_authorize_url(&config, "K").unwrap_err();
        assert!(err.is_configuration(), "{err:?}");
        assert!(
            err.to_string()
                .contains("authorize_url must start with http:// or https://"),
            "{err}"
        );
    }

    #[test]
    fn checksum_refuses_each_empty_part_without_showing_the_others() {
        for (a, s, c) in [
            ("", "synthetic-secret-key", "synthetic-code"),
            ("synthetic-app-key", "", "synthetic-code"),
            ("synthetic-app-key", "synthetic-secret-key", ""),
        ] {
            let err = compute_checksum(a, s, c).unwrap_err();
            assert!(err.is_configuration(), "{err:?}");
            let out = format!("{err} {err:?}");
            assert!(!out.contains("synthetic-"), "{out}");
            assert!(out.contains("must all be non-empty"), "{out}");
        }
    }

    #[test]
    fn checksum_is_lowercase_hex_of_64_digits() {
        let sum = compute_checksum("A", "B", "C").unwrap();
        assert_eq!(sum.len(), 64);
        assert!(
            sum.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "{sum}"
        );
    }

    #[test]
    fn new_token_expires_at_the_next_06_00_ist() {
        let issued = at("2026-11-10T09:15:00+05:30");
        let tok = AccessToken::new(TOKEN, issued).unwrap();
        assert_eq!(tok.value().expose(), TOKEN);
        assert_eq!(tok.issued_at(), issued);
        assert_eq!(tok.expires_at().to_rfc3339(), "2026-11-11T06:00:00+05:30");
        let expiry = tok.expires_at().to_utc();
        assert!(!tok.is_expired(expiry - TimeDelta::microseconds(1)));
        assert!(tok.is_expired(expiry));
        assert!(tok.is_expired(expiry + Duration::hours(1)));
    }

    #[test]
    fn new_token_is_stripped() {
        let tok = AccessToken::new(format!(" \t{TOKEN}\r\n"), at("2026-11-10T09:15:00Z")).unwrap();
        assert_eq!(tok.value().expose(), TOKEN);
    }

    #[test]
    fn new_token_refuses_bad_tokens_without_showing_them() {
        let issued = at("2026-11-10T09:15:00+05:30");
        for (name, token) in [
            ("empty", ""),
            ("blank", " \n"),
            ("inner space", "synthetic token"),
            ("control", "synthetic\u{1}token"),
            ("non-ASCII", "synthetic-tökén"),
            ("inner newline", "synthetic\ntoken"),
            ("DEL", "synthetic\u{7f}token"),
        ] {
            let err = AccessToken::new(token, issued).unwrap_err();
            assert!(err.is_configuration(), "{name}: {err:?}");
            let out = format!("{err} {err:?} {err:#?}");
            let shown = token.trim();
            assert!(shown.is_empty() || !out.contains(shown), "{name}: {out}");
            if name == "empty" || name == "blank" {
                assert!(
                    out.contains("access_token must not be empty"),
                    "{name}: {out}"
                );
            } else {
                assert!(out.contains("printable ASCII"), "{name}: {out}");
            }
        }
    }

    #[test]
    fn new_token_at_the_end_of_time_is_an_error_not_a_panic() {
        assert_eq!(next_expiry(&DateTime::<Utc>::MAX_UTC), None);
        let err = AccessToken::new(TOKEN, DateTime::<Utc>::MAX_UTC).unwrap_err();
        assert!(err.is_configuration(), "{err:?}");
    }

    #[test]
    fn debug_shows_the_times_and_hides_the_token() {
        let tok = AccessToken::new(TOKEN, at("2026-11-10T03:45:00Z")).unwrap();
        let out = format!("{tok:?} {tok:#?} {:?}", Some(&tok));
        assert!(!out.contains(TOKEN), "{out}");
        assert!(out.contains("2026-11-10T09:15:00+05:30"), "{out}");
        assert!(out.contains("2026-11-11T06:00:00+05:30"), "{out}");
        assert!(out.contains("***"), "{out}");
    }

    fn reply(json: &str) -> RawObject {
        match crate::core::json::parse_json(json.as_bytes()).unwrap() {
            RawValue::Object(o) => o,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn from_response_reads_every_field_python_carries() {
        let fixture = std::fs::read_to_string(crate::testsupport::spec_path(
            "test-fixtures/gen_acs_tok_success.json",
        ))
        .unwrap();
        let issued = at("2026-11-07T09:00:00+05:30");
        let tok = AccessToken::from_response(&reply(&fixture), issued).unwrap();
        assert_eq!(tok.value().expose(), "test-access-token");
        assert_eq!(tok.susertoken().unwrap().expose(), "test-access-token");
        assert_eq!(tok.refresh_token().unwrap().expose(), "test-refresh-token");
        assert_eq!(tok.expires_in(), Some("1789723906"));
        assert_eq!(tok.user_id(), Some("TEST123"));
        assert_eq!(tok.account_id(), Some("TEST123"));
        assert_eq!(tok.uname(), Some("Test User"));
        assert_eq!(tok.issued_at(), issued);
        // `expires_in` is ignored: the 06:00 IST rule decides.
        assert_eq!(tok.expires_at().to_rfc3339(), "2026-11-08T06:00:00+05:30");
        let out = format!("{tok:?} {tok:#?}");
        assert!(!out.contains("test-access-token"), "{out}");
        assert!(!out.contains("test-refresh-token"), "{out}");
        assert!(
            out.contains("Test User") && out.contains("1789723906"),
            "{out}"
        );
    }

    #[test]
    fn from_response_optional_fields_absent_null_or_numbers() {
        let issued = at("2026-11-07T09:00:00Z");
        let tok = AccessToken::from_response(&reply(r#"{"access_token":"t"}"#), issued).unwrap();
        assert!(tok.susertoken().is_none() && tok.refresh_token().is_none());
        assert_eq!(
            (
                tok.expires_in(),
                tok.user_id(),
                tok.account_id(),
                tok.uname()
            ),
            (None, None, None, None)
        );
        let tok = AccessToken::from_response(
            &reply(
                r#"{"access_token":"t","susertoken":null,"refresh_token":null,"expires_in":86400,"uid":12,"actid":null,"uname":""}"#,
            ),
            issued,
        )
        .unwrap();
        assert!(tok.susertoken().is_none() && tok.refresh_token().is_none());
        // A number is kept as its exact text (Python's lenient text); a blank text stays as it is.
        assert_eq!(tok.expires_in(), Some("86400"));
        assert_eq!(tok.user_id(), Some("12"));
        assert_eq!(tok.account_id(), None);
        assert_eq!(tok.uname(), Some(""));
        // `AccessToken::new` carries none of them.
        let plain = AccessToken::new(TOKEN, issued).unwrap();
        assert!(plain.susertoken().is_none() && plain.uname().is_none());
    }

    #[test]
    fn from_response_names_the_unreadable_field_never_its_value() {
        let issued = at("2026-11-07T09:00:00Z");
        for (json, field) in [
            (r#"{"refresh_token":"secret-refresh"}"#, "access_token"),
            (r#"{"access_token":" "}"#, "access_token"),
            (r#"{"access_token":"a b"}"#, "access_token"),
            (r#"{"access_token":5}"#, "access_token"),
            (r#"{"access_token":"t","susertoken":5}"#, "susertoken"),
            (
                r#"{"access_token":"t","refresh_token":true}"#,
                "refresh_token",
            ),
            (r#"{"access_token":"t","expires_in":false}"#, "expires_in"),
            (r#"{"access_token":"t","uid":{}}"#, "uid"),
            (r#"{"access_token":"t","actid":[]}"#, "actid"),
            (r#"{"access_token":"t","uname":true}"#, "uname"),
        ] {
            assert_eq!(
                AccessToken::from_response(&reply(json), issued).unwrap_err(),
                field,
                "{json}"
            );
        }
    }

    #[test]
    fn sendable_tokens_are_visible_ascii_only() {
        assert!(is_sendable_token("!~azAZ09-._"));
        for bad in ["a b", "a\tb", "é", "a\u{7f}", "a\u{0}"] {
            assert!(!is_sendable_token(bad), "{bad:?}");
        }
        assert_eq!(check_token_text("\u{1c} tok \u{1f}").unwrap(), "tok");
    }
}
