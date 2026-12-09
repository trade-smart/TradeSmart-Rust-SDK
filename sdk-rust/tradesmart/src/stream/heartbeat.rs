//! Heartbeat and liveness (contract §9.5): while `CONNECTED`, `{"t":"h"}` every `heartbeat_interval`; a connection
//! with no frame for twice the interval is dead. A heartbeat that cannot be written is a lost connection, which
//! reconnects (as the Go and .NET SDKs; Python ends the stream instead).

use std::future::poll_fn;
use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

use super::engine::{Conn, Inner};
use super::proto;

/// How one connected period ended.
pub(super) enum Served {
    /// The stream started closing.
    Stop,
    /// The connection was lost: it ended, a write failed, or (`silent`) no frame arrived for twice the interval.
    Lost { silent: bool },
}

/// `now + d`, or about thirty years from now when that does not fit an [`Instant`].
fn after(now: Instant, d: Duration) -> Instant {
    now.checked_add(d)
        .unwrap_or_else(|| now + Duration::from_secs(30 * 365 * 24 * 3600))
}

enum Wake {
    Stop,
    Lost,
    Heartbeat,
    Liveness,
}

impl Inner {
    /// Serves one `CONNECTED` period of `conn`: sends a heartbeat every interval and watches that some frame arrives
    /// within twice the interval. Returns when the connection is lost or the stream starts closing.
    pub(super) async fn serve(&self, conn: &mut Conn, stop: &mut watch::Receiver<bool>) -> Served {
        let interval = self.settings.heartbeat;
        let silence = self.settings.silence();
        let mut next_beat = pin!(tokio::time::sleep_until(after(Instant::now(), interval)));
        let mut live = pin!(tokio::time::sleep_until(after(conn.clock.last(), silence)));
        let mut stopped = pin!(stop.wait_for(|s| *s));
        let mut lost = pin!(conn.lost.wait_for(|l| *l));
        loop {
            let wake = poll_fn(|cx| {
                if stopped.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Wake::Stop);
                }
                if lost.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Wake::Lost);
                }
                if next_beat.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Wake::Heartbeat);
                }
                if live.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Wake::Liveness);
                }
                Poll::Pending
            })
            .await;
            match wake {
                Wake::Stop => return Served::Stop,
                Wake::Lost => return Served::Lost { silent: false },
                Wake::Heartbeat => {
                    let sent = conn.outbox.as_ref().is_some_and(|outbox| {
                        outbox.send(Message::text(proto::heartbeat_frame())).is_ok()
                    });
                    if !sent {
                        return Served::Lost { silent: false };
                    }
                    // One interval after the later of the planned beat and now: after a stall (a busy runtime, a
                    // suspended machine) one heartbeat goes out, never a burst of the missed ones.
                    let deadline = after(next_beat.deadline().max(Instant::now()), interval);
                    next_beat.as_mut().reset(deadline);
                }
                Wake::Liveness => {
                    let last = conn.clock.last();
                    if Instant::now().saturating_duration_since(last) >= silence {
                        return Served::Lost { silent: true };
                    }
                    live.as_mut().reset(after(last, silence));
                }
            }
        }
    }
}
