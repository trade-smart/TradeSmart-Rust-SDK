//! Client-side rate limits (contract §3.4): sliding windows per client instance and per group; a call is recorded
//! only when it is allowed.
//!
//! ```text
//! group          endpoints                       windows
//! orders         PlaceOrder, PlaceMultiOrder,    order_rate_limit_per_second / 1 s, order_rate_limit_per_minute / 60 s
//!                ModifyOrder, CancelOrder,       (GTT, OCO and iceberg calls are not counted)
//!                ExitSNOOrder
//! quotes         GetQuotes, GetQuotesMultiple    100 / 1 s and 1000 / 60 s
//! tpseries       TPSeries                        100 / 1 s and 500 / 60 s
//! option_chain   GetOptionChain                  5 / 1 s and 60 / 60 s (fixed: not a setting)
//! ```
//!
//! In `Wait` mode a call sleeps until its group's windows allow it; an order call's total wait is capped at
//! `order_rate_limit_max_wait`, beyond which it fails with [`Error::RateLimit`] (`retry_after` the needed wait, no
//! HTTP status) and nothing is recorded; the other groups wait without a cap. In `Raise` mode the error comes at
//! once. When both windows refuse, the message names the one with the longer wait (the per-second window on a tie)
//! and `retry_after` is that wait. Waiting calls are not served in arrival order: each sleeps its own computed wait
//! and they race for the freed slot, as in the other SDKs.
//!
//! The limiter starts no task. Each group's instants sit behind a `std::sync::Mutex` held only while one window
//! check runs (never across an `.await`), so a future dropped while it sleeps has recorded nothing. The clock is
//! `tokio::time`, so tests run on a paused clock.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::time::{Instant, sleep};

use crate::config::{ClientConfig, RateLimitMode};
use crate::core::request_names::RateGroup;
use crate::error::{ApiError, Error, RateLimitError};
use crate::log::{SafeText, ts_debug};

/// At most `count` calls in any `length`-long window; `unit` names the length in a refusal message.
#[derive(Debug, Clone, Copy)]
struct Window {
    count: u32,
    length: Duration,
    unit: &'static str,
}

impl Window {
    /// `count` calls a second (at least 1: a validated configuration has at least 1).
    fn per_second(count: u32) -> Self {
        Self {
            count: count.max(1),
            length: Duration::from_secs(1),
            unit: "second",
        }
    }

    /// `count` calls a minute (at least 1).
    fn per_minute(count: u32) -> Self {
        Self {
            count: count.max(1),
            length: Duration::from_secs(60),
            unit: "minute",
        }
    }

    /// The count as a queue length.
    fn len(self) -> usize {
        usize::try_from(self.count).unwrap_or(usize::MAX)
    }
}

/// Why a call may not go now: how long until it may, the window that says so, and the instant of the check.
struct Refusal {
    wait: Duration,
    window: Window,
    now: Instant,
}

/// One group's windows and the instants of its most recent calls (as many as the largest window counts).
struct Group {
    group: RateGroup,
    /// The total wait of one call is capped at `order_rate_limit_max_wait` (the orders group).
    capped: bool,
    /// The per-second window first, so it wins a tie.
    windows: [Window; 2],
    capacity: usize,
    stamps: Mutex<VecDeque<Instant>>,
}

impl Group {
    fn new(group: RateGroup, capped: bool, second: Window, minute: Window) -> Self {
        Self {
            group,
            capped,
            windows: [second, minute],
            capacity: second.len().max(minute.len()),
            stamps: Mutex::new(VecDeque::new()),
        }
    }

    /// Records a call now, or returns why not (recording nothing).
    fn try_acquire(&self) -> Result<(), Refusal> {
        // Nothing panics while the lock is held, so a poisoned lock still guards consistent instants.
        let mut stamps = self.stamps.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let mut refusal: Option<Refusal> = None;
        for window in self.windows {
            // The call `count` places back must have left the window.
            let Some(oldest) = stamps
                .len()
                .checked_sub(window.len())
                .and_then(|i| stamps.get(i))
            else {
                continue;
            };
            let wait = oldest
                .checked_add(window.length)
                .map_or(window.length, |free| free.saturating_duration_since(now));
            if wait > refusal.as_ref().map_or(Duration::ZERO, |r| r.wait) {
                refusal = Some(Refusal { wait, window, now });
            }
        }
        if let Some(refusal) = refusal {
            return Err(refusal);
        }
        if stamps.len() >= self.capacity {
            stamps.pop_front();
        }
        stamps.push_back(now);
        Ok(())
    }
}

/// The rate windows of one client (contract §3.4). A clone of a client shares its limiter; another client has its
/// own. Safe for concurrent use.
pub(crate) struct RateLimiter {
    raise: bool,
    max_wait: Duration,
    orders: Group,
    quotes: Group,
    tpseries: Group,
    option_chain: Group,
    /// The calls sleeping in `acquire` now (tests).
    #[cfg(test)]
    waiting: std::sync::atomic::AtomicUsize,
}

impl RateLimiter {
    /// The limiter of one client with a validated configuration: the order limits, the mode and the orders' maximum
    /// wait.
    pub(crate) fn new(config: &ClientConfig) -> Self {
        Self {
            raise: matches!(config.rate_limit_mode, RateLimitMode::Raise),
            max_wait: config.order_rate_limit_max_wait,
            orders: Group::new(
                RateGroup::Orders,
                true,
                Window::per_second(config.order_rate_limit_per_second),
                Window::per_minute(config.order_rate_limit_per_minute),
            ),
            quotes: Group::new(
                RateGroup::Quotes,
                false,
                Window::per_second(100),
                Window::per_minute(1000),
            ),
            tpseries: Group::new(
                RateGroup::TpSeries,
                false,
                Window::per_second(100),
                Window::per_minute(500),
            ),
            option_chain: Group::new(
                RateGroup::OptionChain,
                false,
                Window::per_second(5),
                Window::per_minute(60),
            ),
            #[cfg(test)]
            waiting: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn group(&self, group: RateGroup) -> &Group {
        match group {
            RateGroup::Orders => &self.orders,
            RateGroup::Quotes => &self.quotes,
            RateGroup::TpSeries => &self.tpseries,
            RateGroup::OptionChain => &self.option_chain,
        }
    }

    /// Takes a slot of `group` for one attempt of `endpoint` (retries included), waiting as the mode says. Only an
    /// `Ok` records the call. An [`Error::RateLimit`] (endpoint `endpoint`, no HTTP status, `retry_after` the needed
    /// wait) when `Raise` mode or an order's maximum wait refuses. Dropping the future while it waits records
    /// nothing.
    pub(crate) async fn acquire(&self, group: RateGroup, endpoint: &str) -> Result<(), Error> {
        let group = self.group(group);
        // The latest instant an order call may still start, fixed at the first refusal (`None` inside: beyond the
        // clock's range, so no cap).
        let mut deadline: Option<Option<Instant>> = None;
        loop {
            let refusal = match group.try_acquire() {
                Ok(()) => return Ok(()),
                Err(refusal) => refusal,
            };
            let deadline = *deadline.get_or_insert_with(|| refusal.now.checked_add(self.max_wait));
            let over_cap = group.capped
                && deadline
                    .is_some_and(|d| refusal.wait > d.saturating_duration_since(refusal.now));
            if self.raise || over_cap {
                return Err(refused(group.group, &refusal, endpoint));
            }
            ts_debug!(
                T_TRANSPORT,
                SafeText::new("rate limit wait"),
                endpoint = SafeText::new(endpoint),
                wait_ms = u64::try_from(refusal.wait.as_millis()).unwrap_or(u64::MAX),
            );
            #[cfg(test)]
            let _waiting = WaitingMark::new(&self.waiting);
            sleep(refusal.wait).await;
        }
    }

    /// Looks ahead without recording anything: how long from now until `n` more calls of `group` fit its window of
    /// length `window` (zero when they fit now). `None` when they never can: `n` is 0 or above the window's count, or
    /// the group has no window of that length. The sliced orders use it to refuse an order the current minute has no
    /// room for before its first slice (contract §5.7).
    pub(crate) fn wait_for(
        &self,
        group: RateGroup,
        n: usize,
        window: Duration,
    ) -> Option<Duration> {
        let group = self.group(group);
        let window = group.windows.into_iter().find(|w| w.length == window)?;
        if n == 0 || n > window.len() {
            return None;
        }
        let stamps = group.stamps.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        // The calls in the window must leave room for n: the (count - n + 1)-th newest must have left it.
        let must_leave = stamps
            .len()
            .saturating_add(n)
            .checked_sub(window.len().saturating_add(1))
            .and_then(|i| stamps.get(i));
        Some(must_leave.map_or(Duration::ZERO, |stamp| {
            stamp
                .checked_add(window.length)
                .map_or(window.length, |free| free.saturating_duration_since(now))
        }))
    }

    /// The client-side `RateLimit` error of `group`'s minute window for `endpoint`, with `retry_after` `wait`: the
    /// up-front refusal of a sliced order, which names the minute window (contract §3.4).
    pub(crate) fn minute_refusal(&self, group: RateGroup, endpoint: &str, wait: Duration) -> Error {
        let group = self.group(group);
        let [_, minute] = group.windows;
        refused(
            group.group,
            &Refusal {
                wait,
                window: minute,
                now: Instant::now(),
            },
            endpoint,
        )
    }

    /// The calls sleeping in `acquire` now (tests).
    #[cfg(all(test, feature = "blocking"))]
    pub(crate) fn waiting(&self) -> usize {
        self.waiting.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The recorded instants of `group`, oldest first (tests only).
    #[cfg(test)]
    fn stamps(&self, group: RateGroup) -> Vec<Instant> {
        let stamps = self
            .group(group)
            .stamps
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        stamps.iter().copied().collect()
    }
}

/// Counts one call sleeping in `acquire` while alive (tests).
#[cfg(test)]
struct WaitingMark<'a>(&'a std::sync::atomic::AtomicUsize);

#[cfg(test)]
impl<'a> WaitingMark<'a> {
    fn new(count: &'a std::sync::atomic::AtomicUsize) -> Self {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(count)
    }
}

#[cfg(test)]
impl Drop for WaitingMark<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl fmt::Debug for RateLimiter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RateLimiter")
            .field("raise", &self.raise)
            .field("max_wait", &self.max_wait)
            .finish_non_exhaustive()
    }
}

/// The client-side refusal `client-side rate limit for <group> (<count> per <unit>)`, naming the window that
/// refused.
fn refused(group: RateGroup, refusal: &Refusal, endpoint: &str) -> Error {
    let message = format!(
        "client-side rate limit for {} ({} per {})",
        group.name(),
        refusal.window.count,
        refusal.window.unit
    );
    Error::rate_limit(RateLimitError::new(
        ApiError::new(&message, endpoint, None, None, None, None),
        Some(refusal.wait),
    ))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::time::{Instant, advance, timeout};

    use super::*;
    use crate::config::RateLimitMode;
    use crate::core::request_names::canonical_request_name;
    use crate::error::RateLimitError;

    const SECOND: Duration = Duration::from_secs(1);

    fn limiter(change: impl FnOnce(&mut ClientConfig)) -> RateLimiter {
        let mut config = ClientConfig::default();
        change(&mut config);
        RateLimiter::new(&config)
    }

    /// The `RateLimitError` of a refusal, or a panic naming what came instead.
    fn refusal(got: Result<(), Error>) -> RateLimitError {
        match got {
            Err(Error::RateLimit(e)) => *e,
            other => panic!("want a RateLimitError, got {other:?}"),
        }
    }

    /// `n` order calls that must each pass at once (no time passes).
    async fn orders_at_once(limiter: &RateLimiter, n: usize) {
        for i in 0..n {
            let before = Instant::now();
            limiter
                .acquire(RateGroup::Orders, "PlaceOrder")
                .await
                .unwrap_or_else(|e| panic!("order {i}: {e:?}"));
            assert_eq!(before.elapsed(), Duration::ZERO, "order {i} waited");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ten_orders_in_a_second_pass_and_the_eleventh_waits_a_second() {
        let limiter = limiter(|_| {});
        orders_at_once(&limiter, 10).await;
        let before = Instant::now();
        limiter
            .acquire(RateGroup::Orders, "PlaceOrder")
            .await
            .unwrap();
        assert_eq!(before.elapsed(), SECOND);
        // The window slides: the next ten wait for the second that follows the first ten.
        orders_at_once(&limiter, 9).await;
        let before = Instant::now();
        limiter
            .acquire(RateGroup::Orders, "PlaceOrder")
            .await
            .unwrap();
        assert_eq!(before.elapsed(), SECOND);
    }

    #[tokio::test(start_paused = true)]
    async fn six_hundred_per_minute_hold_and_the_601st_names_the_minute_window() {
        let limiter = limiter(|c| {
            c.order_rate_limit_per_second = 30;
            c.algo_id = Some("ALGO1".to_owned());
        });
        let start = Instant::now();
        for i in 0..600 {
            limiter
                .acquire(RateGroup::Orders, "PlaceOrder")
                .await
                .unwrap_or_else(|e| panic!("order {i}: {e:?}"));
        }
        // 30 a second: the 600 took 19 seconds of waiting.
        assert_eq!(start.elapsed(), Duration::from_secs(19));
        advance(SECOND).await; // the second window is free again; the minute window is not
        let err = refusal(limiter.acquire(RateGroup::Orders, "ModifyOrder").await);
        assert_eq!(
            err.api.message,
            "client-side rate limit for orders (600 per minute)"
        );
        assert_eq!(err.api.endpoint, "ModifyOrder");
        assert_eq!(err.api.http_status, None);
        assert_eq!(err.retry_after, Some(Duration::from_secs(40)));
        assert_eq!(
            start.elapsed(),
            Duration::from_secs(20),
            "the refusal did not wait"
        );
        // Nothing was recorded: once the first second's calls leave the minute, 30 more pass at once.
        advance(Duration::from_secs(40)).await;
        let before = Instant::now();
        for _ in 0..30 {
            limiter
                .acquire(RateGroup::Orders, "PlaceOrder")
                .await
                .unwrap();
        }
        assert_eq!(before.elapsed(), Duration::ZERO);
        assert_eq!(limiter.stamps(RateGroup::Orders).len(), 600);
    }

    #[tokio::test(start_paused = true)]
    async fn modify_cancel_and_exit_count_in_the_order_windows() {
        let limiter = limiter(|c| c.rate_limit_mode = RateLimitMode::Raise);
        let calls = [
            "PlaceOrder",
            "ModifyOrder",
            "CancelOrder",
            "ExitSNOOrder",
            "PlaceMultiOrder",
            "modifyorder",
            "CancelOrder",
            "ModifyOrder",
            "CancelOrder",
            "PlaceOrder",
        ];
        for endpoint in calls {
            let name = canonical_request_name(endpoint).unwrap();
            let group = name.rate_group.expect("an order call has a group");
            limiter.acquire(group, name.endpoint).await.unwrap();
        }
        let err = refusal(limiter.acquire(RateGroup::Orders, "CancelOrder").await);
        assert_eq!(
            err.api.message,
            "client-side rate limit for orders (10 per second)"
        );
        assert_eq!(err.api.endpoint, "CancelOrder");
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_above_the_order_cap_is_refused_and_records_nothing() {
        let limiter = limiter(|c| c.order_rate_limit_max_wait = Duration::from_millis(500));
        orders_at_once(&limiter, 10).await;
        let before = Instant::now();
        let err = refusal(limiter.acquire(RateGroup::Orders, "PlaceOrder").await);
        assert_eq!(before.elapsed(), Duration::ZERO, "a refusal does not wait");
        assert_eq!(
            err.api.message,
            "client-side rate limit for orders (10 per second)"
        );
        assert_eq!(err.retry_after, Some(SECOND));
        assert_eq!(limiter.stamps(RateGroup::Orders).len(), 10);
        // The refused call took no slot: a second later ten more pass at once.
        advance(SECOND).await;
        orders_at_once(&limiter, 10).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_zero_cap_refuses_any_order_wait() {
        let limiter = limiter(|c| c.order_rate_limit_max_wait = Duration::ZERO);
        orders_at_once(&limiter, 10).await;
        let err = refusal(limiter.acquire(RateGroup::Orders, "PlaceOrder").await);
        assert_eq!(err.retry_after, Some(SECOND));
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_within_the_cap_sleeps_only_the_rest_of_the_window() {
        let limiter = limiter(|_| {});
        orders_at_once(&limiter, 10).await;
        advance(Duration::from_millis(400)).await;
        let before = Instant::now();
        limiter
            .acquire(RateGroup::Orders, "PlaceOrder")
            .await
            .unwrap();
        assert_eq!(before.elapsed(), Duration::from_millis(600));
    }

    #[tokio::test(start_paused = true)]
    async fn raise_mode_refuses_at_once_in_every_group() {
        let limiter = limiter(|c| c.rate_limit_mode = RateLimitMode::Raise);
        orders_at_once(&limiter, 10).await;
        let before = Instant::now();
        let err = refusal(limiter.acquire(RateGroup::Orders, "PlaceOrder").await);
        assert_eq!(before.elapsed(), Duration::ZERO);
        assert_eq!(err.retry_after, Some(SECOND));
        assert_eq!(
            err.api.message,
            "client-side rate limit for orders (10 per second)"
        );
        let shown = format!("{}", Error::rate_limit(err.clone()));
        assert_eq!(shown, "client-side rate limit for orders (10 per second)");

        for _ in 0..100 {
            limiter
                .acquire(RateGroup::Quotes, "GetQuotes")
                .await
                .unwrap();
        }
        let err = refusal(limiter.acquire(RateGroup::Quotes, "GetQuotes").await);
        assert_eq!(
            err.api.message,
            "client-side rate limit for quotes (100 per second)"
        );
        assert_eq!(before.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_wait_consumes_no_slot() {
        let limiter = limiter(|_| {});
        orders_at_once(&limiter, 10).await;
        let dropped = timeout(
            Duration::from_millis(500),
            limiter.acquire(RateGroup::Orders, "PlaceOrder"),
        )
        .await;
        assert!(dropped.is_err(), "the 11th order should still be waiting");
        assert_eq!(limiter.stamps(RateGroup::Orders).len(), 10);
        // A second after the first ten, ten more pass at once: the dropped call took none of them.
        advance(Duration::from_millis(500)).await;
        orders_at_once(&limiter, 10).await;
        assert_eq!(limiter.stamps(RateGroup::Orders).len(), 20);
    }

    #[tokio::test(start_paused = true)]
    async fn the_option_chain_sixth_call_in_a_second_waits() {
        // A zero order cap does not touch the other groups: they wait without a cap.
        let limiter = limiter(|c| c.order_rate_limit_max_wait = Duration::ZERO);
        for _ in 0..5 {
            let before = Instant::now();
            limiter
                .acquire(RateGroup::OptionChain, "GetOptionChain")
                .await
                .unwrap();
            assert_eq!(before.elapsed(), Duration::ZERO);
        }
        let before = Instant::now();
        limiter
            .acquire(RateGroup::OptionChain, "GetOptionChain")
            .await
            .unwrap();
        assert_eq!(before.elapsed(), SECOND);
    }

    #[tokio::test(start_paused = true)]
    async fn the_option_chain_minute_window_waits_without_a_cap() {
        let limiter = limiter(|_| {});
        let start = Instant::now();
        for _ in 0..60 {
            limiter
                .acquire(RateGroup::OptionChain, "GetOptionChain")
                .await
                .unwrap();
        }
        assert_eq!(start.elapsed(), Duration::from_secs(11));
        limiter
            .acquire(RateGroup::OptionChain, "GetOptionChain")
            .await
            .unwrap();
        assert_eq!(start.elapsed(), Duration::from_secs(60));
    }

    #[tokio::test(start_paused = true)]
    async fn the_option_chain_refusal_names_its_windows() {
        let limiter = limiter(|c| c.rate_limit_mode = RateLimitMode::Raise);
        for _ in 0..5 {
            limiter
                .acquire(RateGroup::OptionChain, "GetOptionChain")
                .await
                .unwrap();
        }
        let err = refusal(
            limiter
                .acquire(RateGroup::OptionChain, "GetOptionChain")
                .await,
        );
        assert_eq!(
            err.api.message,
            "client-side rate limit for option_chain (5 per second)"
        );
        for _ in 0..11 {
            advance(SECOND).await;
            for _ in 0..5 {
                limiter
                    .acquire(RateGroup::OptionChain, "GetOptionChain")
                    .await
                    .unwrap();
            }
        }
        advance(SECOND).await;
        let err = refusal(
            limiter
                .acquire(RateGroup::OptionChain, "GetOptionChain")
                .await,
        );
        assert_eq!(
            err.api.message,
            "client-side rate limit for option_chain (60 per minute)"
        );
        assert_eq!(err.retry_after, Some(Duration::from_secs(48)));
    }

    #[tokio::test(start_paused = true)]
    async fn quotes_and_tpseries_have_their_own_windows() {
        let limiter = limiter(|c| c.rate_limit_mode = RateLimitMode::Raise);
        for _ in 0..100 {
            limiter
                .acquire(RateGroup::Quotes, "GetQuotes")
                .await
                .unwrap();
            limiter
                .acquire(RateGroup::TpSeries, "TPSeries")
                .await
                .unwrap();
        }
        orders_at_once(&limiter, 10).await;
        let err = refusal(limiter.acquire(RateGroup::TpSeries, "TPSeries").await);
        assert_eq!(
            err.api.message,
            "client-side rate limit for tpseries (100 per second)"
        );
        let mut minute = 100;
        while minute < 1000 {
            advance(SECOND).await;
            for _ in 0..100 {
                limiter
                    .acquire(RateGroup::Quotes, "GetQuotesMultiple")
                    .await
                    .unwrap();
            }
            minute += 100;
        }
        advance(SECOND).await;
        let err = refusal(limiter.acquire(RateGroup::Quotes, "GetQuotes").await);
        assert_eq!(
            err.api.message,
            "client-side rate limit for quotes (1000 per minute)"
        );
        assert_eq!(err.retry_after, Some(Duration::from_secs(50)));
    }

    #[tokio::test(start_paused = true)]
    async fn tpseries_allows_500_a_minute() {
        let limiter = limiter(|c| c.rate_limit_mode = RateLimitMode::Raise);
        let mut taken = 0;
        while taken < 500 {
            for _ in 0..100 {
                limiter
                    .acquire(RateGroup::TpSeries, "TPSeries")
                    .await
                    .unwrap();
            }
            taken += 100;
            advance(SECOND).await;
        }
        let err = refusal(limiter.acquire(RateGroup::TpSeries, "TPSeries").await);
        assert_eq!(
            err.api.message,
            "client-side rate limit for tpseries (500 per minute)"
        );
        assert_eq!(err.retry_after, Some(Duration::from_secs(55)));
    }

    #[tokio::test(start_paused = true)]
    async fn the_longer_wait_names_the_window_and_a_tie_names_the_second() {
        // One a second, two a minute.
        let limiter = limiter(|c| {
            c.rate_limit_mode = RateLimitMode::Raise;
            c.order_rate_limit_per_second = 1;
            c.order_rate_limit_per_minute = 2;
        });
        limiter
            .acquire(RateGroup::Orders, "PlaceOrder")
            .await
            .unwrap();
        advance(Duration::from_secs(59)).await;
        limiter
            .acquire(RateGroup::Orders, "PlaceOrder")
            .await
            .unwrap();
        // Both windows need one second: the tie names the second window.
        let err = refusal(limiter.acquire(RateGroup::Orders, "PlaceOrder").await);
        assert_eq!(
            err.api.message,
            "client-side rate limit for orders (1 per second)"
        );
        assert_eq!(err.retry_after, Some(SECOND));

        let limiter = self::limiter(|c| {
            c.rate_limit_mode = RateLimitMode::Raise;
            c.order_rate_limit_per_second = 1;
            c.order_rate_limit_per_minute = 2;
        });
        limiter
            .acquire(RateGroup::Orders, "PlaceOrder")
            .await
            .unwrap();
        advance(SECOND).await;
        limiter
            .acquire(RateGroup::Orders, "PlaceOrder")
            .await
            .unwrap();
        advance(Duration::from_millis(500)).await;
        // The second window needs 0.5 s, the minute window 58.5 s: the longer one is named.
        let err = refusal(limiter.acquire(RateGroup::Orders, "PlaceOrder").await);
        assert_eq!(
            err.api.message,
            "client-side rate limit for orders (2 per minute)"
        );
        assert_eq!(err.retry_after, Some(Duration::from_millis(58_500)));
    }

    #[tokio::test(start_paused = true)]
    async fn two_limiters_keep_their_own_windows() {
        // One account's limiter saturated, the other's first order goes through at once.
        let first = Arc::new(limiter(|_| {}));
        let second = limiter(|_| {});
        orders_at_once(&first, 10).await;
        let waiting = {
            let first = Arc::clone(&first);
            tokio::spawn(async move {
                let before = Instant::now();
                first
                    .acquire(RateGroup::Orders, "PlaceOrder")
                    .await
                    .unwrap();
                before.elapsed()
            })
        };
        tokio::task::yield_now().await;
        assert!(
            !waiting.is_finished(),
            "the first account's 11th order waits"
        );
        orders_at_once(&second, 10).await;
        assert_eq!(waiting.await.unwrap(), SECOND);
        assert_eq!(first.stamps(RateGroup::Orders).len(), 11);
        assert_eq!(second.stamps(RateGroup::Orders).len(), 10);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn eight_tasks_on_a_multi_thread_runtime_never_exceed_the_rate() {
        // Real time: a paused clock needs a current-thread runtime. 30 a second keeps the run near two seconds.
        let limiter = Arc::new(limiter(|c| {
            c.order_rate_limit_per_second = 30;
            c.algo_id = Some("ALGO1".to_owned());
            c.order_rate_limit_max_wait = Duration::from_secs(30);
        }));
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let limiter = Arc::clone(&limiter);
                tokio::spawn(async move {
                    for _ in 0..8 {
                        limiter
                            .acquire(RateGroup::Orders, "PlaceOrder")
                            .await
                            .unwrap();
                    }
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap();
        }
        let stamps = limiter.stamps(RateGroup::Orders);
        assert_eq!(stamps.len(), 64);
        assert!(stamps.windows(2).all(|w| w[0] <= w[1]), "in order");
        // Any 31 consecutive calls span at least a second.
        for (i, w) in stamps.windows(31).enumerate() {
            let span = w[30] - w[0];
            assert!(span >= SECOND, "calls {i}..{} span {span:?}", i + 30);
        }
    }

    #[test]
    fn the_limiter_and_its_wait_are_send_and_sync() {
        fn send_sync<T: Send + Sync>(_: &T) {}
        fn send<T: Send>(_: &T) {}
        let limiter = limiter(|_| {});
        send_sync(&limiter);
        let wait = limiter.acquire(RateGroup::Orders, "PlaceOrder");
        send(&wait);
    }

    const MINUTE: Duration = Duration::from_secs(60);

    /// `wait_for` looks ahead without recording: n calls fit now in an empty window, and asking changes nothing.
    #[tokio::test(start_paused = true)]
    async fn wait_for_an_empty_window_is_zero_and_records_nothing() {
        let limiter = limiter(|_| {});
        assert_eq!(
            limiter.wait_for(RateGroup::Orders, 25, MINUTE),
            Some(Duration::ZERO)
        );
        assert_eq!(
            limiter.wait_for(RateGroup::Orders, 10, SECOND),
            Some(Duration::ZERO)
        );
        assert!(limiter.stamps(RateGroup::Orders).is_empty());
        orders_at_once(&limiter, 10).await;
    }

    /// The wait until n more calls fit the minute window: the calls inside it must leave room for n, so the first
    /// ones beyond that room must have left it. Nothing is recorded.
    #[tokio::test(start_paused = true)]
    async fn wait_for_is_the_time_until_n_more_calls_fit_the_minute() {
        let limiter = limiter(|c| c.order_rate_limit_per_minute = 12);
        orders_at_once(&limiter, 10).await; // at t = 0
        advance(SECOND).await;
        orders_at_once(&limiter, 1).await; // at t = 1 s
        advance(SECOND).await; // t = 2 s: 11 calls in the minute, room for 1
        assert_eq!(
            limiter.wait_for(RateGroup::Orders, 1, MINUTE),
            Some(Duration::ZERO)
        );
        // Two need one of the calls of t = 0 to leave (at 60 s); twelve need all eleven to leave (the last at 61 s).
        assert_eq!(
            limiter.wait_for(RateGroup::Orders, 2, MINUTE),
            Some(Duration::from_secs(58))
        );
        assert_eq!(
            limiter.wait_for(RateGroup::Orders, 11, MINUTE),
            Some(Duration::from_secs(58))
        );
        assert_eq!(
            limiter.wait_for(RateGroup::Orders, 12, MINUTE),
            Some(Duration::from_secs(59))
        );
        assert_eq!(
            limiter.stamps(RateGroup::Orders).len(),
            11,
            "nothing recorded"
        );
        advance(Duration::from_secs(58)).await;
        assert_eq!(
            limiter.wait_for(RateGroup::Orders, 11, MINUTE),
            Some(Duration::ZERO)
        );
        advance(SECOND).await;
        assert_eq!(
            limiter.wait_for(RateGroup::Orders, 12, MINUTE),
            Some(Duration::ZERO)
        );
    }

    /// The per-second window looks ahead the same way.
    #[tokio::test(start_paused = true)]
    async fn wait_for_the_second_window() {
        let limiter = limiter(|_| {});
        orders_at_once(&limiter, 4).await;
        advance(Duration::from_millis(300)).await;
        assert_eq!(
            limiter.wait_for(RateGroup::Orders, 6, SECOND),
            Some(Duration::ZERO)
        );
        assert_eq!(
            limiter.wait_for(RateGroup::Orders, 7, SECOND),
            Some(Duration::from_millis(700))
        );
    }

    /// `None` when the calls can never fit: none asked for, more than the window holds, or no window of that length.
    #[tokio::test(start_paused = true)]
    async fn wait_for_is_none_when_the_calls_never_fit() {
        let limiter = limiter(|_| {});
        assert_eq!(limiter.wait_for(RateGroup::Orders, 0, MINUTE), None);
        assert_eq!(limiter.wait_for(RateGroup::Orders, 601, MINUTE), None);
        assert_eq!(limiter.wait_for(RateGroup::Orders, 11, SECOND), None);
        assert_eq!(
            limiter.wait_for(RateGroup::Orders, 1, Duration::from_secs(5)),
            None
        );
        assert_eq!(limiter.wait_for(RateGroup::OptionChain, 61, MINUTE), None);
    }

    /// The up-front refusal of a sliced order names the minute window, whatever the wait.
    #[tokio::test(start_paused = true)]
    async fn the_minute_refusal_names_the_minute_window() {
        let limiter = limiter(|c| c.order_rate_limit_per_minute = 12);
        let err = refusal(Err(limiter.minute_refusal(
            RateGroup::Orders,
            "PlaceOrder",
            Duration::from_secs(58),
        )));
        assert_eq!(
            err.api.message,
            "client-side rate limit for orders (12 per minute)"
        );
        assert_eq!(err.api.endpoint, "PlaceOrder");
        assert_eq!(err.api.http_status, None);
        assert_eq!(err.retry_after, Some(Duration::from_secs(58)));
    }
}
