//! Runtime deadlines and sleeping; timestamps come from the `clock` crate.

use std::time::Duration;
use tokio::time::Instant;

/// The monotonic instant `after` from now. Configured durations are at most an hour, so the
/// sum cannot overflow; if it ever did, the deadline would be now, never later.
#[expect(
    clippy::disallowed_methods,
    reason = "runtime time is only used for transport deadlines"
)]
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
