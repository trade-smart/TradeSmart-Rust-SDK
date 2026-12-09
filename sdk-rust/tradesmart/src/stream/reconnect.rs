//! Reconnect (contract §9.5): the back-off before each attempt, the token check, then open, authenticate and replay.
//! Transport errors and acknowledgement timeouts are failed attempts; an exhausted budget, an expired token or a
//! rejected acknowledgement end the stream.

use std::time::Duration;

use tokio::sync::watch;

use super::engine::{End, Inner};
use crate::error::Error;
use crate::log::{SafeText, ts_warn};

/// The delay slept before 0-based reconnect attempt `attempt`: `min(cap, base · 2^attempt) · (0.5 + U/2)` with `U`
/// uniform in [0, 1), so at least half of the ceiling (rounded up to the nanosecond) and below it. `jitter(n)` is a
/// uniform integer in `[0, n)`. The doubling saturates at the cap, never overflowing.
pub(crate) fn reconnect_delay(
    attempt: u32,
    base: Duration,
    cap: Duration,
    jitter: fn(u64) -> u64,
) -> Duration {
    let ceiling = 1u32
        .checked_shl(attempt)
        .and_then(|factor| base.checked_mul(factor))
        .map_or(cap, |backoff| backoff.min(cap));
    let ceiling = u64::try_from(ceiling.as_nanos()).unwrap_or(u64::MAX);
    let low = ceiling - ceiling / 2;
    let span = ceiling - low;
    let spread = match span.checked_sub(1) {
        Some(highest) => jitter(span).min(highest),
        None => 0,
    };
    Duration::from_nanos(low + spread)
}

impl Inner {
    /// Reconnects after a lost connection: before each attempt the back-off (the first attempt included) and the
    /// token check, then open, authenticate and replay. `attempts` counts consecutive attempts (the budget); it is
    /// the supervisor's own. Returns the new connection, `End::Closed` when the stream started closing, or the
    /// terminal error.
    pub(super) async fn reconnect(
        self: &std::sync::Arc<Self>,
        attempts: &mut u32,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<super::engine::Conn, End> {
        loop {
            if let Some(limit) = self.settings.max_attempts {
                if *attempts >= limit {
                    return Err(End::Failed(Error::network("reconnect attempts exhausted")));
                }
            }
            let delay = reconnect_delay(
                *attempts,
                self.settings.backoff_base,
                self.settings.backoff_cap,
                self.jitter,
            );
            if super::engine::or_stop(stop, tokio::time::sleep(delay))
                .await
                .is_none()
            {
                return Err(End::Closed);
            }
            self.check_expiry().map_err(End::Failed)?;
            *attempts = attempts.saturating_add(1);
            match self.establish(false, stop).await {
                Ok(conn) => return Ok(conn),
                Err(End::Failed(error)) if error.is_transport() => {
                    ts_warn!(
                        T_STREAM,
                        SafeText::owned(format!("Reconnect attempt {attempts} failed: {error}"))
                    );
                }
                Err(end) => return Err(end),
            }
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
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);
    const CAP: Duration = Duration::from_secs(60);

    #[test]
    fn the_delay_doubles_from_half_a_ceiling_and_saturates_at_the_cap() {
        let low = |a| reconnect_delay(a, S, CAP, |_| 0);
        let high = |a| reconnect_delay(a, S, CAP, |n| n - 1);
        let expected_ceilings = [1, 2, 4, 8, 16, 32, 60, 60, 60];
        for (attempt, ceiling) in expected_ceilings.into_iter().enumerate() {
            let attempt = u32::try_from(attempt).unwrap();
            let ceiling = Duration::from_secs(ceiling);
            assert_eq!(low(attempt), ceiling / 2, "attempt {attempt}");
            assert_eq!(
                high(attempt),
                ceiling - Duration::from_nanos(1),
                "attempt {attempt}"
            );
        }
        assert_eq!(low(64), CAP / 2);
        assert_eq!(low(u32::MAX), CAP / 2);
    }

    #[test]
    fn attempt_zero_waits_half_to_one_base() {
        let d = reconnect_delay(0, S, CAP, crate::core::retry::random_below);
        assert!(d >= S / 2 && d < S, "{d:?}");
    }

    #[test]
    fn a_huge_base_is_capped() {
        let d = reconnect_delay(3, Duration::MAX, CAP, |_| 0);
        assert_eq!(d, CAP / 2);
    }
}
