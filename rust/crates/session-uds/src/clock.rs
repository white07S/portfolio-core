//! The transport's one clock. Everything else gets time from here, so the clock ban in
//! `clippy.toml` has exactly these two exceptions.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use session::Timestamp;
use tokio::time::Instant;

// Anchor epoch time once per connection; elapsed time and deadlines stay monotonic even if
// the wall clock steps. SendingTime remains UTC milliseconds with that initial offset.
pub(crate) struct Clock {
    epoch: Timestamp,
    start: Instant,
}

impl Clock {
    #[expect(clippy::disallowed_methods, reason = "the transport's one clock reading")]
    pub(crate) fn new() -> Self {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        Self {
            epoch: Timestamp::from_unix_millis(ms),
            start: Instant::now(),
        }
    }

    pub(crate) fn now(&self) -> Timestamp {
        self.epoch.plus(self.start.elapsed())
    }
}

/// The monotonic instant `after` from now. Configured durations are at most an hour, so the
/// sum cannot overflow; if it ever did, the deadline would be now, never later.
#[expect(clippy::disallowed_methods, reason = "the transport's one clock reading")]
pub(crate) fn deadline_after(after: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(after).unwrap_or(now)
}

/// Waits until `deadline`, or forever when there is none.
pub(crate) async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}
