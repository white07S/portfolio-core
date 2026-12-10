//! Runs the audit log and tells the node whether it is healthy.

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll};
use std::time::Duration;

use ids::VenueId;
use node::{AUDIT_LOG_VENUE, Input, SourceTag, VenueFact};
use node_runtime::{Arrivals, External};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use super::AuditProjector;

/// How long the monitor waits before it looks again when there is nothing to write. Fixed, like
/// [`STALL`]: a setting that delayed the readings would be one that turns the hold off.
const IDLE: Duration = Duration::from_millis(500);

/// A step and its check that take longer than this are reported as unhealthy until they end.
const STALL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MonitorStartError {
    #[error("the audit log's venue id is not a venue id")]
    BadVenue,
    #[error("the monitor must be started inside a Tokio runtime")]
    NoRuntime,
}

/// An [`Arrivals`] source of the audit log's health, as a [`VenueFact::SessionStatus`] of
/// [`AUDIT_LOG_VENUE`] under its own source tag. It steps the projector and, after each step,
/// asks [`AuditProjector::finding`]: connected means there is none. It reports the first reading
/// and then each change; the node maps a reading with [`node::audit_log_health`] to controls,
/// which holds trading while the log is unhealthy.
///
/// Only the latest reading is kept, so a failure that healed between two polls is not reported.
/// If its task ends, it reports unhealthy. Dropping it stops the log.
#[derive(Debug)]
pub struct AuditMonitor {
    venue: VenueId,
    source: SourceTag,
    healthy: watch::Receiver<Option<bool>>,
    changed: mpsc::Receiver<()>,
    told: Option<bool>,
    _task: JoinSet<()>,
}

impl AuditMonitor {
    /// Starts the projector's task. `source` is the tag the node accepts these readings from;
    /// give it to nothing else.
    pub fn start(projector: AuditProjector, source: SourceTag) -> Result<Self, MonitorStartError> {
        let runtime = Handle::try_current().map_err(|_| MonitorStartError::NoRuntime)?;
        let venue = VenueId::new(AUDIT_LOG_VENUE).map_err(|_| MonitorStartError::BadVenue)?;
        let (reading, healthy) = watch::channel(None);
        // One waiting wake-up is enough: the reading is read whole.
        let (wake, changed) = mpsc::channel(1);
        let mut task = JoinSet::new();
        task.spawn_on(watch_log(projector, reading, wake), &runtime);
        Ok(Self {
            venue,
            source,
            healthy,
            changed,
            told: None,
            _task: task,
        })
    }
}

async fn watch_log(
    mut projector: AuditProjector,
    reading: watch::Sender<Option<bool>>,
    wake: mpsc::Sender<()>,
) {
    let tell = |healthy: bool| {
        if reading.send_if_modified(|last| last.replace(healthy) != Some(healthy)) {
            // A full channel already holds a wake-up.
            let _ = wake.try_send(());
        }
    };
    loop {
        let look = async {
            // A failed step is remembered by the projector and is part of the finding.
            let applied = projector.step().await.unwrap_or(0);
            (applied, projector.finding().await.is_none())
        };
        let (applied, healthy) = unstalled(look, STALL, || tell(false)).await;
        tell(healthy);
        if applied == 0 {
            tokio::time::sleep(IDLE).await;
        }
    }
}

/// Runs `work` to its end, calling `stalled` once if it takes longer than `limit`. The work is
/// not cancelled, so a connection is never left in the middle of a statement.
async fn unstalled<T>(work: impl Future<Output = T>, limit: Duration, stalled: impl FnOnce()) -> T {
    let mut work = pin!(work);
    if let Ok(done) = tokio::time::timeout(limit, work.as_mut()).await {
        return done;
    }
    stalled();
    work.await
}

impl Arrivals for AuditMonitor {
    fn poll_input(&mut self, context: &mut Context<'_>) -> Poll<External> {
        loop {
            // The task holds the sender for as long as it runs.
            let ended = self.changed.is_closed();
            let latest = if ended {
                Some(false)
            } else {
                *self.healthy.borrow()
            };
            if let Some(connected) = latest.filter(|latest| self.told != Some(*latest)) {
                self.told = Some(connected);
                let fact = VenueFact::SessionStatus {
                    venue: self.venue,
                    connected,
                };
                // A venue fact is always an external input.
                if let Some(external) = External::new(self.source, None, Input::Venue(fact)) {
                    return Poll::Ready(external);
                }
            }
            match self.changed.poll_recv(context) {
                Poll::Ready(Some(())) => {}
                Poll::Ready(None) if !ended => {}
                Poll::Ready(None) | Poll::Pending => return Poll::Pending,
            }
        }
    }

    /// A reading is the whole state: nothing can be lost from it.
    fn poll_gap(&mut self, _: &mut Context<'_>) -> Poll<SourceTag> {
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::unstalled;

    #[tokio::test(start_paused = true)]
    async fn work_that_stalls_is_reported_once_and_still_finished() {
        let mut stalls = 0;
        let done = unstalled(
            async {
                tokio::time::sleep(Duration::from_secs(90)).await;
                7
            },
            Duration::from_secs(30),
            || stalls += 1,
        )
        .await;
        assert_eq!((done, stalls), (7, 1));
        let quick = unstalled(async { 1 }, Duration::from_secs(30), || stalls += 1).await;
        assert_eq!((quick, stalls), (1, 1));
    }
}
