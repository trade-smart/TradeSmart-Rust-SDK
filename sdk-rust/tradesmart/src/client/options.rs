//! The options of the client's constructors and of `request()`.

use std::fmt;

use crate::auth::AccessToken;
use crate::config::ClientConfig;
use crate::secret::Secret;

/// The optional settings of [`AsyncTradeSmart::new`](crate::AsyncTradeSmart::new): the access token (as text or as an
/// [`AccessToken`] with its issue time, not both), the app and secret keys of the login, and the configuration.
///
/// ```
/// use tradesmart::{ClientConfig, ClientOptions};
///
/// let options = ClientOptions::default()
///     .access_token("the-token")
///     .config(ClientConfig::default());
/// # let _ = options;
/// ```
///
/// `Debug` never shows the token or a key.
#[non_exhaustive]
#[derive(Clone, Default)]
pub struct ClientOptions {
    pub(crate) access_token: Option<Secret>,
    pub(crate) token: Option<AccessToken>,
    pub(crate) app_key: Option<Secret>,
    pub(crate) secret_key: Option<Secret>,
    pub(crate) config: Option<ClientConfig>,
}

impl ClientOptions {
    /// The access token as text. It is stripped of surrounding whitespace; a blank one means no token. A plain text
    /// token's expiry is not checked (use [`ClientOptions::token`] for that).
    #[must_use]
    pub fn access_token(mut self, token: impl Into<String>) -> Self {
        self.access_token = Some(Secret::new(token));
        self
    }

    /// The access token with its issue time: before every call it is checked for expiry (06:00 IST) while
    /// [`ClientConfig::check_token_expiry`] is on.
    #[must_use]
    pub fn token(mut self, token: AccessToken) -> Self {
        self.token = Some(token);
        self
    }

    /// The app key (the API Dashboard's App ID), needed by `login_url` and `generate_session`.
    #[must_use]
    pub fn app_key(mut self, app_key: impl Into<String>) -> Self {
        self.app_key = Some(Secret::new(app_key));
        self
    }

    /// The secret key, needed by `generate_session`.
    #[must_use]
    pub fn secret_key(mut self, secret_key: Secret) -> Self {
        self.secret_key = Some(secret_key);
        self
    }

    /// The configuration (default: [`ClientConfig::default`]).
    #[must_use]
    pub fn config(mut self, config: ClientConfig) -> Self {
        self.config = Some(config);
        self
    }
}

impl fmt::Debug for ClientOptions {
    /// Whether each setting is present, never a token or key.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let set = |present: bool| if present { "<set>" } else { "<unset>" };
        f.debug_struct("ClientOptions")
            .field(
                "access_token",
                &set(self.access_token.is_some() || self.token.is_some()),
            )
            .field("app_key", &set(self.app_key.is_some()))
            .field("secret_key", &set(self.secret_key.is_some()))
            .field("config", &self.config)
            .finish()
    }
}

/// The optional settings of [`AsyncTradeSmart::from_env_with`](crate::AsyncTradeSmart::from_env_with).
#[non_exhaustive]
#[derive(Debug, Clone, Default)]
pub struct FromEnvOptions {
    pub(crate) config: Option<ClientConfig>,
}

impl FromEnvOptions {
    /// The configuration (default: [`ClientConfig::default`]).
    #[must_use]
    pub fn config(mut self, config: ClientConfig) -> Self {
        self.config = Some(config);
        self
    }
}

/// The options of [`AsyncTradeSmart::request`](crate::AsyncTradeSmart::request) (contract §2.5).
///
/// It is `Clone`, not `Copy`, so that a later option need not be `Copy` either:
///
/// ```compile_fail
/// use tradesmart::RequestOptions;
///
/// let options = RequestOptions::read();
/// let copied = options;
/// let again = options;
/// ```
///
/// It has no `Default`: every call says whether it is a read or a write.
///
/// ```compile_fail
/// use tradesmart::RequestOptions;
///
/// let options = RequestOptions::default();
/// ```
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestOptions {
    /// `true` marks the call state-changing: sent at most once, never retried, an ambiguous answer is
    /// `Error::OrderStatusUnknown`. `false` leaves it to the name: the order, GTT, OCO and iceberg writes and
    /// `GenAcsTok` are always state-changing, whatever this says; any other name is a read, retried on a timeout, a
    /// reset connection or a 5xx answer. Set by [`RequestOptions::read`], [`RequestOptions::write`] or
    /// [`RequestOptions::new`]; there is no default, so every call makes the choice.
    pub state_changing: bool,
    /// The success is a JSON list (the books) instead of an object.
    pub expect_list: bool,
}

impl RequestOptions {
    /// The options of a call that changes something on the account when `state_changing` is `true` (contract §2.5's
    /// required `state_changing`); [`RequestOptions::read`] or [`RequestOptions::write`] say the same by name.
    #[must_use]
    pub fn new(state_changing: bool) -> Self {
        Self {
            state_changing,
            expect_list: false,
        }
    }

    /// A read: retried like the SDK's own reads unless the name is one of the writes the SDK knows.
    #[must_use]
    pub fn read() -> Self {
        Self::new(false)
    }

    /// A write: sent at most once and never retried; an ambiguous answer is `Error::OrderStatusUnknown`. Use it for
    /// every endpoint that changes something, above all one the SDK does not know by name.
    #[must_use]
    pub fn write() -> Self {
        Self::new(true)
    }

    /// Sets [`RequestOptions::expect_list`].
    #[must_use]
    pub fn expect_list(mut self, expect_list: bool) -> Self {
        self.expect_list = expect_list;
        self
    }
}
