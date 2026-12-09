//! The async REST client [`AsyncTradeSmart`] (contract §2): construction, the access token, the login, `request()`
//! and `close()`. Every call runs through one engine ([`engine`]); the order outcome log is [`outcome`].

mod derived;
mod derived_options;
pub(crate) mod engine;
mod gtt;
mod oco;
mod options;
mod orders;
pub(crate) mod outcome;
pub(crate) mod params;
mod read_options;
mod reads;
mod request;
#[cfg(feature = "blocking")]
pub(crate) use request::{GEN_ACS_TOK, session_error};
mod sliced;
mod validation;

/// The order path's pieces that the benchmark seam (`__bench`) and the allocation budgets measure on their own.
#[cfg(any(test, tradesmart_bench))]
pub(crate) mod hot_path {
    pub(crate) use super::orders::place_order_ack;
    pub(crate) use super::validation::place_order_payload;
}

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use http::HeaderValue;

pub use derived_options::OptionGreeksOptions;
pub use options::{ClientOptions, FromEnvOptions, RequestOptions};
pub use params::{
    ModifyGttParams, ModifyOcoParams, ModifyOrderParams, OcoLeg, OrderMarginParams, PlaceGttParams,
    PlaceOcoParams, PlaceOrderParams,
};
pub use read_options::{HistoricalDataOptions, HoldingsOptions};
pub use sliced::{PlaceSlicedOrderParams, SlicedOrderResult};

use crate::auth::{AccessToken, build_authorize_url, check_expiry, check_token_text};
use crate::config::ClientConfig;
use crate::core::fields::{UnknownShapes, py_strip};
use crate::core::rate_limit::RateLimiter;
use crate::core::retry::RetryPolicy;
use crate::env::{Environment, LOGIN_HINT, ProcessEnv, ResolveOptions, resolve_credentials_with};
use crate::error::{ApiError, Error};
use crate::instruments::ScriptMaster;
use crate::net::connect::{Connect, TcpTlsConnect};
use crate::net::failure::CLOSED_MESSAGE;
use crate::net::proxy::ProxySettings;
use crate::net::transport::{HttpTransport, Transport};
use crate::secret::Secret;

/// The async REST client of one account (contract §2), on tokio.
///
/// A client keeps its own connection pool, rate windows and token; clones share them (an `Arc` inside), so one client
/// serves many tasks, and clients of several accounts run side by side in one process without sharing anything. Every
/// method is an `async fn` that must run inside a tokio runtime with its time driver enabled (outside a runtime it
/// returns [`Error::Configuration`]).
///
/// Dropping a call's future cancels it. Dropped before its request was handed to the connection, nothing was sent;
/// dropped after, an order may have been executed: the SDK logs `unknown` with a WARNING on `tradesmart.orders`, and
/// you should check `orders()` (`pending_gtts()` for GTT and OCO orders) before acting, never resend blindly.
///
/// `Debug` shows only the client id.
#[derive(Clone)]
pub struct AsyncTradeSmart {
    inner: Arc<Inner>,
}

/// The state every clone shares.
pub(crate) struct Inner {
    client_id: String,
    config: ClientConfig,
    /// `config.base_url` without trailing slashes.
    base_url: String,
    app_key: Option<Secret>,
    secret_key: Option<Secret>,
    token: RwLock<TokenState>,
    closed: AtomicBool,
    transport: Arc<dyn Transport>,
    limiter: RateLimiter,
    retry: RetryPolicy,
    /// The environment the client was built in (the script master's folder and proxy come from it).
    env: Arc<dyn Environment>,
    /// The script master: downloads, the download gates and the parsed-row cache.
    scripts: ScriptMaster,
    /// The connector of the HTTP transport, which a stream built from the client opens its connections with (same TLS
    /// settings and proxy); `None` over an injected transport (tests).
    connector: Option<Arc<dyn Connect>>,
    /// The unknown timestamp shapes this client has reported (shared by every read it parses).
    shapes: Arc<UnknownShapes>,
    /// The live-order driver's response tap, once installed (that build only). It holds closures that are not
    /// `RefUnwindSafe`; a panic in them is answered as any panic in a call, so the wrapper keeps the client unwind-safe.
    #[cfg(all(tradesmart_livedriver, feature = "blocking"))]
    tap: std::sync::OnceLock<std::panic::AssertUnwindSafe<Arc<crate::livedriver_tap::WireTap>>>,
}

/// A client's current token: an [`AccessToken`] (its expiry checked) or one set as text.
pub(crate) enum CurrentToken {
    Access(AccessToken),
    Text(Secret),
}

/// What a stream built from a client takes from it.
pub(crate) struct StreamParts {
    pub(crate) token: CurrentToken,
    /// `None` over an injected transport.
    pub(crate) connector: Option<Arc<dyn Connect>>,
    pub(crate) env: Arc<dyn Environment>,
}

/// The token of a client: none, one set as text, or an [`AccessToken`] with its expiry.
#[derive(Default)]
struct TokenState {
    text: Option<Secret>,
    token: Option<AccessToken>,
    /// Why `from_env` found no token; `None` otherwise.
    missing_reason: Option<String>,
}

/// Now, as a UTC time (no `chrono` clock feature: the standard library's clock).
pub(crate) fn utc_now() -> DateTime<Utc> {
    DateTime::<Utc>::from(SystemTime::now())
}

impl AsyncTradeSmart {
    /// The client of `client_id` (the account's client id, sent as `uid`).
    ///
    /// # Errors
    ///
    /// `Error::Configuration` for an empty client id, an invalid configuration, both token forms set, a token that
    /// cannot be sent in a header (never shown), or a TLS setup that fails.
    pub fn new(client_id: impl Into<String>, options: ClientOptions) -> Result<Self, Error> {
        let config = client_config(options.config.clone())?;
        let connector = net_connector(&ProcessEnv)?;
        let transport = http_transport(&config, &connector);
        Self::build(
            client_id.into(),
            options,
            config,
            (transport, Some(connector)),
            Arc::new(ProcessEnv),
        )
    }

    /// The client the environment and the saved login describe (contract §6.4): the client id from
    /// `TRADESMART_CLIENT_ID`, else the saved login's; the token from `TRADESMART_ACCESS_TOKEN` (only together with
    /// `TRADESMART_CLIENT_ID`), else the saved login of that client id while it has not expired; the keys from
    /// `TRADESMART_APP_KEY` and `TRADESMART_SECRET_KEY`.
    ///
    /// This constructor is not `async` and blocks the calling thread for a short file read (the saved login). Call it
    /// before entering async code, or inside [`tokio::task::spawn_blocking`] from a task. Inside a tokio runtime the
    /// read itself runs on the runtime's blocking pool, but the calling thread still waits for it.
    ///
    /// # Errors
    ///
    /// Without a usable token and without an app key: `Error::Authentication` when the saved login has expired, else
    /// `Error::Configuration`, both naming the login command (with an app key the client is built and its first
    /// call says why there is no token). `Error::Configuration` for an invalid configuration, an unsendable token, or a
    /// `TRADESMART_*` variable set to text that is not valid Unicode (named, never shown).
    pub fn from_env(config: ClientConfig) -> Result<Self, Error> {
        Self::from_env_with(FromEnvOptions::default().config(config))
    }

    /// [`AsyncTradeSmart::from_env`] with options.
    ///
    /// # Errors
    ///
    /// As [`AsyncTradeSmart::from_env`].
    pub fn from_env_with(options: FromEnvOptions) -> Result<Self, Error> {
        Self::from_env_deps(options, Arc::new(ProcessEnv), None)
    }

    /// `from_env_with` in `env`, over `transport` (`None`: the HTTP transport of the configuration).
    pub(crate) fn from_env_deps(
        options: FromEnvOptions,
        env: Arc<dyn Environment>,
        transport: Option<Arc<dyn Transport>>,
    ) -> Result<Self, Error> {
        let config = client_config(options.config)?;
        let ignore_expiry = !config.check_token_expiry;
        let found = read_blocking(env.clone(), move |env| {
            resolve_credentials_with(
                env,
                utc_now(),
                ResolveOptions {
                    stream: false,
                    ignore_expiry,
                },
            )
        })?;
        let mut client_options = ClientOptions::default();
        if let Some(token) = found.env_token {
            client_options.access_token = Some(token);
        } else if let Some(token) = found.saved_token {
            client_options.token = Some(token);
        }
        client_options.app_key = found.app_key;
        client_options.secret_key = found.secret_key;
        let transport = match transport {
            Some(t) => (t, None),
            None => {
                let connector = net_connector(env.as_ref())?;
                (http_transport(&config, &connector), Some(connector))
            }
        };
        let client = Self::build(found.client_id, client_options, config, transport, env)?;
        client.inner.token_mut().missing_reason = found.missing_token_reason;
        Ok(client)
    }

    /// The client over `transport` in `env` (tests put an in-memory transport here).
    pub(crate) fn with_deps(
        client_id: impl Into<String>,
        options: ClientOptions,
        transport: Arc<dyn Transport>,
        env: Arc<dyn Environment>,
    ) -> Result<Self, Error> {
        let config = client_config(options.config.clone())?;
        Self::build(client_id.into(), options, config, (transport, None), env)
    }

    fn build(
        client_id: String,
        options: ClientOptions,
        config: ClientConfig,
        (transport, connector): (Arc<dyn Transport>, Option<Arc<dyn Connect>>),
        env: Arc<dyn Environment>,
    ) -> Result<Self, Error> {
        if client_id.is_empty() {
            return Err(Error::configuration("client_id must not be empty"));
        }
        let token = match (options.access_token, options.token) {
            (Some(_), Some(_)) => {
                return Err(Error::configuration(
                    "set either ClientOptions::access_token or ClientOptions::token, not both",
                ));
            }
            (Some(text), None) => TokenState {
                text: clean_text_token(text.expose())?,
                ..TokenState::default()
            },
            (None, Some(token)) => TokenState {
                token: Some(token),
                ..TokenState::default()
            },
            (None, None) => TokenState::default(),
        };
        let base_url = config.base_url.trim_end_matches('/').to_owned();
        let mut config = config;
        config.base_url.clone_from(&base_url);
        Ok(Self {
            inner: Arc::new(Inner {
                client_id,
                limiter: RateLimiter::new(&config),
                retry: RetryPolicy::new(&config),
                config,
                base_url,
                app_key: options.app_key,
                secret_key: options.secret_key,
                token: RwLock::new(token),
                closed: AtomicBool::new(false),
                transport,
                env,
                scripts: ScriptMaster::default(),
                connector,
                shapes: Arc::new(UnknownShapes::default()),
                #[cfg(all(tradesmart_livedriver, feature = "blocking"))]
                tap: std::sync::OnceLock::new(),
            }),
        })
    }

    /// Installs the live-order driver's response tap (that build only; see [`crate::livedriver_tap`]).
    #[cfg(all(tradesmart_livedriver, feature = "blocking"))]
    pub(crate) fn install_tap(&self, tap: crate::livedriver_tap::WireTap) -> Result<(), Error> {
        self.inner.check_open()?;
        self.inner
            .tap
            .set(std::panic::AssertUnwindSafe(Arc::new(tap)))
            .map_err(|_| Error::configuration("the client is already tapped"))
    }

    /// The installed tap (that build only).
    #[cfg(all(tradesmart_livedriver, feature = "blocking"))]
    pub(crate) fn wire_tap(&self) -> Option<&Arc<crate::livedriver_tap::WireTap>> {
        self.inner.tap.get().map(|tap| &tap.0)
    }

    /// The client's script master (downloads and the parsed-row cache, `crate::instruments`).
    pub(crate) fn scripts(&self) -> &ScriptMaster {
        &self.inner.scripts
    }

    /// The calls sleeping in the client's rate windows now (tests).
    #[cfg(all(test, feature = "blocking"))]
    pub(crate) fn rate_waiting(&self) -> usize {
        self.inner.limiter.waiting()
    }

    /// The environment the client was built in.
    pub(crate) fn environment(&self) -> &Arc<dyn Environment> {
        &self.inner.env
    }

    /// `Error::Configuration` once the client is closed.
    pub(crate) fn ensure_open(&self) -> Result<(), Error> {
        self.inner.check_open()
    }

    /// The client id.
    pub fn client_id(&self) -> &str {
        &self.inner.client_id
    }

    /// What a stream built from the client takes: its current token (the `Error::Authentication` of a missing or
    /// expired one, for the endpoint `WebSocket`), the connector of its transport (`None` over an injected one) and
    /// its environment.
    pub(crate) fn stream_parts(&self) -> Result<StreamParts, Error> {
        Ok(StreamParts {
            token: self.inner.current_token("WebSocket")?,
            connector: self.inner.connector.clone(),
            env: Arc::clone(&self.inner.env),
        })
    }

    /// The client's configuration (validated; `base_url` without trailing slashes).
    pub fn config(&self) -> &ClientConfig {
        &self.inner.config
    }

    /// The token when it was set as an [`AccessToken`] (by [`ClientOptions::token`], [`AsyncTradeSmart::set_token`],
    /// [`AsyncTradeSmart::generate_session`] or a saved login); `None` when there is none or it was set as text.
    pub fn access_token(&self) -> Option<AccessToken> {
        self.inner.token_ref().token.clone()
    }

    /// Replaces the token by `token` as text (contract §6.3): stripped of surrounding whitespace, a blank one means no
    /// token. A plain text token's expiry is not checked.
    ///
    /// # Errors
    ///
    /// `Error::Configuration` when the token holds anything but visible ASCII (never shown); the old token is kept.
    pub fn set_access_token(&self, token: &str) -> Result<(), Error> {
        let text = clean_text_token(token)?;
        let mut state = self.inner.token_mut();
        state.text = text;
        state.token = None;
        Ok(())
    }

    /// Replaces the token by `token`, whose expiry is checked before every call while
    /// [`ClientConfig::check_token_expiry`] is on.
    ///
    /// It cannot fail, so it returns `()`: an [`AccessToken`] is validated when it is built ([`AccessToken::new`]
    /// refuses an empty or unsendable token), unlike the text that [`AsyncTradeSmart::set_access_token`] checks.
    pub fn set_token(&self, token: AccessToken) {
        let mut state = self.inner.token_mut();
        state.text = None;
        state.token = Some(token);
    }

    /// The login page address to open in a browser (contract §6.1).
    ///
    /// # Errors
    ///
    /// `Error::Configuration` without an app key.
    pub fn login_url(&self) -> Result<String, Error> {
        let app_key = self.inner.app_key.as_ref().ok_or_else(|| {
            Error::configuration("app_key is required to build the authorize URL")
        })?;
        build_authorize_url(&self.inner.config, app_key.expose())
    }

    /// Releases the client's connections. Every later call (on any clone) returns `Error::Configuration`
    /// ("client is closed; create a new client") and sends nothing; an order call logs `not_sent`. Calling it again
    /// does nothing. Dropping the last clone without `close` also releases the connections.
    pub async fn close(&self) {
        self.inner.closed.store(true, Ordering::SeqCst);
        self.inner.transport.close();
        // Ends script-master downloads in flight and calls waiting for one.
        self.inner.scripts.close();
    }
}

impl fmt::Debug for AsyncTradeSmart {
    /// The client id only, never a token or key.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncTradeSmart")
            .field("client_id", &self.inner.client_id)
            .finish()
    }
}

impl Inner {
    fn token_ref(&self) -> std::sync::RwLockReadGuard<'_, TokenState> {
        self.token.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn token_mut(&self) -> std::sync::RwLockWriteGuard<'_, TokenState> {
        self.token.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// `Error::Configuration` once the client is closed.
    fn check_open(&self) -> Result<(), Error> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(Error::configuration(CLOSED_MESSAGE));
        }
        Ok(())
    }

    /// The `Authorization` value for a call to `endpoint`, or the `Error::Authentication` of a missing or expired
    /// token (contract §6.3; nothing is sent then).
    fn bearer(&self, endpoint: &str) -> Result<HeaderValue, Error> {
        match self.current_token(endpoint)? {
            CurrentToken::Access(token) => engine::bearer_header(token.value().expose()),
            CurrentToken::Text(text) => engine::bearer_header(text.expose()),
        }
    }

    /// The token a call to `endpoint` (or a stream built from the client) uses, or the `Error::Authentication` of a
    /// missing or expired one (contract §6.3).
    pub(crate) fn current_token(&self, endpoint: &str) -> Result<CurrentToken, Error> {
        let state = self.token_ref();
        if let Some(token) = &state.token {
            check_expiry(token, self.config.check_token_expiry, utc_now(), endpoint)?;
            return Ok(CurrentToken::Access(token.clone()));
        }
        if let Some(text) = &state.text {
            return Ok(CurrentToken::Text(text.clone()));
        }
        let message = match &state.missing_reason {
            Some(reason) => {
                format!("No access token set: {reason}; {LOGIN_HINT}, or call generate_session()")
            }
            None => format!(
                "No access token set; call generate_session() or set_access_token(), or {LOGIN_HINT} and build the \
                 client with from_env()"
            ),
        };
        Err(authentication(&message, endpoint))
    }
}

impl Drop for Inner {
    /// The last clone is gone: the connections are dropped without waiting (nothing is flushed that could send).
    fn drop(&mut self) {
        self.transport.close();
    }
}

/// A client-side `Error::Authentication` (no HTTP status).
fn authentication(message: &str, endpoint: &str) -> Error {
    Error::authentication(ApiError::new(message, endpoint, None, None, None, None))
}

/// A token given as text, stripped: `None` when blank, else checked to be visible ASCII.
fn clean_text_token(token: &str) -> Result<Option<Secret>, Error> {
    if py_strip(token).is_empty() {
        return Ok(None);
    }
    check_token_text(token).map(|t| Some(Secret::new(t)))
}

/// The client's own copy of `config` (the default when `None`), validated, `base_url` without trailing slashes.
fn client_config(config: Option<ClientConfig>) -> Result<ClientConfig, Error> {
    let config = config.unwrap_or_default();
    config.validate()?;
    config.warn_plaintext_rest();
    Ok(config)
}

/// The SDK's own connector (TCP, TLS, `TCP_NODELAY`), honouring the `HTTPS_PROXY` / `NO_PROXY` of `env`: the one the
/// REST transport and the streams open their connections with.
pub(crate) fn net_connector(env: &dyn Environment) -> Result<Arc<dyn Connect>, Error> {
    let connector = TcpTlsConnect::new(&[])
        .map_err(|_| Error::configuration("the TLS configuration could not be built"))?
        .with_proxy(ProxySettings::from_env(env));
    Ok(Arc::new(connector))
}

/// The HTTP transport of `config` over `connector`.
fn http_transport(config: &ClientConfig, connector: &Arc<dyn Connect>) -> Arc<dyn Transport> {
    Arc::new(HttpTransport::new(config, Arc::clone(connector)))
}

/// Runs the file-reading `f`: inside a tokio runtime on its blocking pool (`spawn_blocking`, where file I/O belongs),
/// the caller waiting for the result; outside one on the calling thread. The constructor is not `async`, so the
/// caller's thread waits either way.
pub(crate) fn read_blocking<R, F>(env: Arc<dyn Environment>, f: F) -> Result<R, Error>
where
    R: Send + 'static,
    F: FnOnce(&dyn Environment) -> Result<R, Error> + Send + 'static,
{
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return f(env.as_ref());
    };
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    // The task's handle is not needed: the result comes back over the channel (a refused spawn drops the sender).
    drop(handle.spawn_blocking(move || {
        let _ = tx.send(f(env.as_ref()));
    }));
    rx.recv().unwrap_or_else(|_| {
        Err(Error::configuration(
            "the saved login could not be read: the tokio runtime is shutting down",
        ))
    })
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod clients_tests;
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod core_tests;
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::float_arithmetic
)]
mod derived_tests;
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod drop_tests;
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod orders_tests;
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod reads_tests;
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod sliced_tests;
