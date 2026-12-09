//! The broker's streams and lifecycle: the streams it builds, the market ticks and the stream drills, and `close` and
//! `Drop`, which stop the streams it built, then the server, then remove the private folder.

use std::path::Path;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use tokio::sync::watch;

use super::broker::{OfflineBroker, remove_folder};
use super::invalid_input;
use super::replies::QUOTE_FIELDS;
use crate::client::{AsyncTradeSmart, utc_now};
use crate::config::ClientConfig;
use crate::error::Error;
use crate::stream::{AsyncTradeSmartStream, StreamOptions};

impl OfflineBroker {
    /// A real stream of the broker, not started: [`start`](AsyncTradeSmartStream::start) connects it with the broker's
    /// synthetic login. It is built with [`AsyncTradeSmartStream::from_client`] from a client of
    /// [`client_options`](Self::client_options), so its live option chains read the broker's script master. The
    /// handlers of `options` are kept and its token setters ignored; a configuration in `options` must keep the
    /// broker's URLs (start from [`config`](Self::config) and change other settings). [`close`](Self::close) stops it
    /// (dropping every clone of it stops it too; the broker never keeps a stream alive).
    ///
    /// ```
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), tradesmart::Error> {
    /// use tradesmart::StreamOptions;
    /// use tradesmart::testing::OfflineBroker;
    ///
    /// let broker = OfflineBroker::start(None).await?;
    /// let stream = broker.stream(StreamOptions::default())?;
    /// stream.start().await?;
    /// stream.subscribe_orders().await?;
    /// broker.close().await; // stops the stream too
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// The contract's `ValueError` once the broker is closed or for a configuration whose URLs are not the broker's;
    /// `from_client`'s errors (an invalid configuration).
    pub fn stream(&self, options: StreamOptions) -> Result<AsyncTradeSmartStream, Error> {
        self.check_open()?;
        let mut options = options;
        let config = match options.config.take() {
            Some(config) => {
                self.check_urls(&config)?;
                config
            }
            None => self.config(),
        };
        let client = AsyncTradeSmart::new(self.client_id(), self.client_options().config(config))?;
        let stream = AsyncTradeSmartStream::from_client(&client, options)?;
        let mut streams = self.streams.lock().unwrap_or_else(PoisonError::into_inner);
        if self.state.closed.load(Ordering::SeqCst) {
            return Err(closed());
        }
        streams.retain(crate::stream::WeakStream::is_alive);
        streams.push(stream.downgrade());
        Ok(stream)
    }

    /// Refuses a configuration whose REST, login, script-master or stream URL is not the broker's.
    fn check_urls(&self, config: &ClientConfig) -> Result<(), Error> {
        let own = self.config();
        let trim = |s: &str| s.trim_end_matches('/').to_owned();
        let same = trim(&config.base_url) == trim(&own.base_url)
            && trim(&config.script_master_base_url) == trim(&own.script_master_base_url)
            && config.authorize_url == own.authorize_url
            && config.ws_url == own.ws_url;
        if same {
            Ok(())
        } else {
            Err(invalid_input(
                "the configuration's URLs must be the offline broker's (start from config())",
            ))
        }
    }

    /// Updates an instrument's quote (the fields [`set_quote`](Self::set_quote) accepts) and sends the changed fields
    /// as a touchline feed (`tf`) and a depth feed (`df`) to the stream connections subscribed to the instrument
    /// (`exchange|token`). After `close` it only updates the quote.
    ///
    /// # Errors
    ///
    /// The contract's `ValueError` for an unknown name or a value that must be a number and is not (nothing changes
    /// and nothing is sent).
    pub fn tick(&self, exchange: &str, token: &str, fields: &[(&str, &str)]) -> Result<(), Error> {
        let wire = QUOTE_FIELDS.check(fields).map_err(|m| invalid_input(&m))?;
        self.state.lock().tick(exchange, token, &wire, utc_now());
        Ok(())
    }

    /// Cuts every stream connection at once, with no closing handshake; the streams reconnect and resubscribe.
    pub fn drop_stream(&self) {
        self.state.hub.drop_all();
    }

    /// Answers the next stream connect with `s` = `Not_Ok`, so that stream's `start()` fails with the contract's
    /// `AuthenticationError` (`Error::Authentication`). Only the next connect is refused.
    pub fn refuse_stream_login(&self) {
        self.state.hub.refuse_next_login();
    }

    /// Stops answering heartbeats, so the streams find the silence after twice the heartbeat interval (about 1 s
    /// with [`config`](Self::config)) and reconnect.
    pub fn silence_stream(&self) {
        self.state.hub.set_silenced(true);
    }

    /// Answers heartbeats again.
    pub fn resume_stream(&self) {
        self.state.hub.set_silenced(false);
    }

    /// The broker's private script-master folder (`tradesmart-offline-<random>` in the system's temporary folder),
    /// the `instruments_dir` of [`config`](Self::config). `close` (or dropping the broker) removes it.
    pub fn instruments_dir(&self) -> &Path {
        &self.folder
    }

    /// Stops the streams [`stream`](Self::stream) built (each with its closing handshake), then the server (any
    /// other stream connection is cut and a held request ends at once), then removes the private folder; it returns
    /// within 5 s. Clients built here fail from then on; close a stream built some other way before the broker.
    /// The clean-up runs as one task on the runtime the broker was started on, so cancelling a `close()` (a timeout, a
    /// `select!` branch that lost) interrupts none of it. Every call, the first and any later or concurrent one,
    /// returns once that task has finished.
    pub async fn close(&self) {
        let mut done = self.start_cleanup();
        // An error means the task is gone with its runtime (shut down): nothing is left to wait for.
        let _ = done.wait_for(|finished| *finished).await;
    }

    /// Marks the broker closed and spawns the clean-up task once (on the broker's runtime): close the streams it built,
    /// stop the server and wait for it, remove the private folder, then signal the end. Returns the end signal.
    fn start_cleanup(&self) -> watch::Receiver<bool> {
        let mut slot = self.cleanup.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(done) = slot.as_ref() {
            return done.clone();
        }
        let streams = self.mark_closed();
        let server = self
            .server
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let stop = self.stop.clone();
        let folder = self.folder.clone();
        let (finished, done) = watch::channel(false);
        let cleanup = async move {
            stop_streams(streams).await;
            stop.send_replace(true);
            if let Some(server) = server {
                // The task ends once it has stopped every connection; a panic inside it is not the caller's error.
                let _ = server.await;
            }
            remove_folder(&folder);
            finished.send_replace(true);
        };
        // Detached: the signal reports its end. A runtime that has shut down drops it unrun, and with it the clone of
        // the stop signal: once the broker's own sender is dropped too, a server still there ends.
        drop(self.runtime.spawn(cleanup));
        *slot = Some(done.clone());
        done
    }

    /// Marks the broker closed (no new client or stream) and takes the streams it built that still exist.
    fn mark_closed(&self) -> Vec<AsyncTradeSmartStream> {
        let mut streams = self.streams.lock().unwrap_or_else(PoisonError::into_inner);
        self.state.closed.store(true, Ordering::SeqCst);
        std::mem::take(&mut *streams)
            .iter()
            .filter_map(crate::stream::WeakStream::upgrade)
            .collect()
    }
}

/// The refusal of a closed broker.
fn closed() -> Error {
    invalid_input("the offline broker is closed; start a new one")
}

/// Closes every stream at once. Each close is bounded by the stream itself: at most 2 s for the closing handshake and
/// 2 s for a handler still running.
async fn stop_streams(streams: Vec<AsyncTradeSmartStream>) {
    futures_util::future::join_all(streams.iter().map(AsyncTradeSmartStream::close)).await;
}

impl Drop for OfflineBroker {
    /// Does what `close` does without waiting, from any thread: marks the broker closed and removes the private folder
    /// at once, and starts the clean-up task of `close` on the runtime the broker was started on (unless a `close()`
    /// already started it), which closes the streams it built, stops the server and removes the folder again (a
    /// script master saved late would otherwise recreate it). If that runtime has shut down, its tasks are gone
    /// already: the task is not run, and dropping the stop signal ends a server that is somehow still there.
    fn drop(&mut self) {
        drop(self.start_cleanup());
        remove_folder(&self.folder);
    }
}
