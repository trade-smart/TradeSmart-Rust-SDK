//! The options of a stream's constructors: the token, the configuration and the handlers.

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use futures_util::future::BoxFuture;

use super::StreamMessage;
use crate::auth::AccessToken;
use crate::config::ClientConfig;
use crate::error::Error;
use crate::models::StreamState;
use crate::secret::Secret;

/// A message handler, boxed once.
pub(crate) type MessageHandler = Arc<dyn Fn(StreamMessage) -> BoxFuture<'static, ()> + Send + Sync>;
/// A handler without a value (`on_connect`, `on_disconnect`, `on_reconnect`).
pub(crate) type EventHandler = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;
/// The `on_error` handler.
pub(crate) type ErrorHandler = Arc<dyn Fn(Error) -> BoxFuture<'static, ()> + Send + Sync>;
/// The `on_state_change` handler.
pub(crate) type StateHandler = Arc<dyn Fn(StreamState) -> BoxFuture<'static, ()> + Send + Sync>;

/// The handlers of one stream (each optional).
#[derive(Clone, Default)]
pub(crate) struct Handlers {
    pub(crate) on_message: Option<MessageHandler>,
    pub(crate) on_touchline: Option<MessageHandler>,
    pub(crate) on_depth: Option<MessageHandler>,
    pub(crate) on_order_update: Option<MessageHandler>,
    pub(crate) on_position: Option<MessageHandler>,
    pub(crate) on_connect: Option<EventHandler>,
    pub(crate) on_disconnect: Option<EventHandler>,
    pub(crate) on_reconnect: Option<EventHandler>,
    pub(crate) on_error: Option<ErrorHandler>,
    pub(crate) on_state_change: Option<StateHandler>,
}

impl Handlers {
    /// Whether a message handler is set (messages are then kept for the handlers, contract §9.7).
    pub(crate) fn has_message_handlers(&self) -> bool {
        self.on_message.is_some()
            || self.on_touchline.is_some()
            || self.on_depth.is_some()
            || self.on_order_update.is_some()
            || self.on_position.is_some()
    }
}

fn message_handler<F, Fut>(f: F) -> MessageHandler
where
    F: Fn(StreamMessage) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    Arc::new(move |msg| Box::pin(f(msg)))
}

fn event_handler<F, Fut>(f: F) -> EventHandler
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    Arc::new(move || Box::pin(f()))
}

/// The optional settings of a stream: the access token (as text or as an [`AccessToken`] with its issue time, not
/// both; [`AsyncTradeSmartStream::new`](crate::AsyncTradeSmartStream::new) needs one), the configuration and the
/// handlers.
///
/// Handlers are `async`: each is awaited on the stream's dispatcher task, one at a time, in arrival order, so a handler
/// may `.await` client calls (an order straight from a tick) without stalling the reading of the connection, which is
/// its own task. For each message `on_message` runs first, then the typed handler: `on_touchline` (`tk`, `tf`),
/// `on_depth` (`dk`, `df`), `on_order_update` (`om`) or `on_position` (`pk`, `pm`). A handler that panics is reported
/// to `on_error` (a panic in `on_error` or `on_state_change` is only logged); the stream continues. Keep handlers short
/// and move CPU-heavy work to `tokio::task::spawn_blocking`. Setting a handler again replaces it.
///
/// ```
/// use tradesmart::{StreamMessage, StreamOptions};
///
/// let options = StreamOptions::default()
///     .access_token("the-token")
///     .on_touchline(|msg: StreamMessage| async move {
///         let _ = msg; // e.g. place an order with a client clone
///     });
/// # let _ = options;
/// ```
///
/// `Debug` never shows the token.
#[non_exhaustive]
#[derive(Clone, Default)]
pub struct StreamOptions {
    pub(crate) access_token: Option<Secret>,
    pub(crate) token: Option<AccessToken>,
    pub(crate) config: Option<ClientConfig>,
    pub(crate) handlers: Handlers,
}

impl StreamOptions {
    /// The access token as text, sent as it is (stripped of surrounding whitespace) and never checked for expiry.
    #[must_use]
    pub fn access_token(mut self, token: impl Into<String>) -> Self {
        self.access_token = Some(Secret::new(token));
        self
    }

    /// The access token with its issue time: checked for expiry before connecting and before every reconnect while
    /// [`ClientConfig::check_token_expiry`] is on.
    #[must_use]
    pub fn token(mut self, token: AccessToken) -> Self {
        self.token = Some(token);
        self
    }

    /// The configuration (default: [`ClientConfig::default`]; `from_client` takes the client's).
    #[must_use]
    pub fn config(mut self, config: ClientConfig) -> Self {
        self.config = Some(config);
        self
    }

    /// Called for every message, before its typed handler.
    #[must_use]
    pub fn on_message<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(StreamMessage) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.handlers.on_message = Some(message_handler(f));
        self
    }

    /// Called for every touchline message (`tk`, `tf`).
    #[must_use]
    pub fn on_touchline<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(StreamMessage) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.handlers.on_touchline = Some(message_handler(f));
        self
    }

    /// Called for every depth message (`dk`, `df`).
    #[must_use]
    pub fn on_depth<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(StreamMessage) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.handlers.on_depth = Some(message_handler(f));
        self
    }

    /// Called for every order update (`om`).
    #[must_use]
    pub fn on_order_update<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(StreamMessage) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.handlers.on_order_update = Some(message_handler(f));
        self
    }

    /// Called for every position message (`pk`, `pm`).
    #[must_use]
    pub fn on_position<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(StreamMessage) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.handlers.on_position = Some(message_handler(f));
        self
    }

    /// Called every time the stream becomes `CONNECTED`.
    #[must_use]
    pub fn on_connect<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.handlers.on_connect = Some(event_handler(f));
        self
    }

    /// Called once each time `CONNECTED` is left (after an earlier `on_connect`; never after a failed initial
    /// connect).
    #[must_use]
    pub fn on_disconnect<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.handlers.on_disconnect = Some(event_handler(f));
        self
    }

    /// Called after each successful reconnect, after `on_connect`.
    #[must_use]
    pub fn on_reconnect<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.handlers.on_reconnect = Some(event_handler(f));
        self
    }

    /// Called with the terminal error that ended the stream (after the messages received before it) and with every
    /// handler panic.
    ///
    /// A handler panic arrives as an `Error::TradeSmart` reading `<handler> handler panicked: <text>`, where `<text>`
    /// is the panic's own message when it is a string (redacted and cleaned like every error text); the log line has
    /// the handler's name only. So the panic text reaches this handler: keep secrets out of panic messages.
    #[must_use]
    pub fn on_error<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(Error) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.handlers.on_error = Some(Arc::new(move |e| Box::pin(f(e))));
        self
    }

    /// Called once for every state change (contract §9.6).
    #[must_use]
    pub fn on_state_change<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(StreamState) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.handlers.on_state_change = Some(Arc::new(move |s| Box::pin(f(s))));
        self
    }
}

impl fmt::Debug for StreamOptions {
    /// Whether the token is set and which handlers are, never the token.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let h = &self.handlers;
        let set: Vec<&str> = [
            ("on_message", h.on_message.is_some()),
            ("on_touchline", h.on_touchline.is_some()),
            ("on_depth", h.on_depth.is_some()),
            ("on_order_update", h.on_order_update.is_some()),
            ("on_position", h.on_position.is_some()),
            ("on_connect", h.on_connect.is_some()),
            ("on_disconnect", h.on_disconnect.is_some()),
            ("on_reconnect", h.on_reconnect.is_some()),
            ("on_error", h.on_error.is_some()),
            ("on_state_change", h.on_state_change.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, on)| on.then_some(name))
        .collect();
        let token = if self.access_token.is_some() || self.token.is_some() {
            "<set>"
        } else {
            "<unset>"
        };
        f.debug_struct("StreamOptions")
            .field("access_token", &token)
            .field("config", &self.config)
            .field("handlers", &set)
            .finish()
    }
}
