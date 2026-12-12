//! Run both projections beside the writer. Only the monitor supplies health
//! readings to controls. A whole-chain check reports a break through the head.

use std::num::{NonZeroU32, NonZeroU64};
use std::time::Duration;

use journal::{Codec, StreamId};
use node::SourceTag;
pub(crate) use projections_postgres::AuditMonitor;
use projections_postgres::{
    AuditProjector, MonitorStartError, Projector, Settings, Verification, verify_audit_log,
};
use sqlx::PgConnection;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::sleep;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("current projection failed")]
    Current,
    #[error("cannot open the audit log")]
    Audit,
    #[error(transparent)]
    Monitor(#[from] MonitorStartError),
    #[error("audit chain check failed")]
    Check,
    #[error("cannot record the audit chain break at position {position}")]
    Unrecorded { position: u64 },
}

pub(crate) struct Projections {
    /// Move directly into the runner's sources. The monitor retains a failure
    /// even if the projector recovers before the runner polls it.
    pub(crate) monitor: AuditMonitor,
    /// Initial and subsequent findings for status, never a source of recovery.
    pub(crate) broken_at: watch::Receiver<Option<u64>>,
    pub(crate) lag: watch::Receiver<Option<u64>>,
    /// Any exit, including a panic, requires the supervisor to stop the run.
    pub(crate) tasks: JoinSet<Error>,
}

/// Use the validated node's reserved source and interval. The current role
/// supplies one session and the audit role supplies two independent sessions.
pub(crate) async fn start(
    runtime: &node_runtime::Config,
    settings: Settings,
    source: SourceTag,
    interval_secs: NonZeroU64,
    current: PgConnection,
    audit: PgConnection,
    mut verifier: PgConnection,
) -> Result<Projections, Error> {
    let stream = runtime.stream;
    let codec = Codec::new(runtime.limits);
    let timeout = settings.statement_timeout_ms;
    let current = Projector::open(current, codec, stream, settings.clone())
        .await
        .map_err(|_| Error::Current)?;
    let audit = AuditProjector::open(audit, codec, stream, settings)
        .await
        .map_err(|_| Error::Audit)?;

    // No task can report healthy or extend the chain before this completes.
    let initial = check(&mut verifier, stream, timeout).await?;
    let (report, broken_at) = watch::channel(initial);
    let monitor = AuditMonitor::start(audit, source)?;
    let mut tasks = JoinSet::new();
    let (progress, lag) = watch::channel(None);
    tasks.spawn(project(current, progress));
    tasks.spawn(async move {
        loop {
            // Measure from completion, so a slow scan cannot pile up checks.
            sleep(Duration::from_secs(interval_secs.get())).await;
            match check(&mut verifier, stream, timeout).await {
                Ok(position) => {
                    report.send_replace(position);
                }
                Err(error) => return error,
            }
        }
    });
    Ok(Projections {
        monitor,
        broken_at,
        lag,
        tasks,
    })
}

async fn project(mut current: Projector, progress: watch::Sender<Option<u64>>) -> Error {
    loop {
        let Ok(count) = current.step().await else {
            return Error::Current;
        };
        let Ok(lag) = current.lag().await else {
            return Error::Current;
        };
        progress.send_replace(Some(lag));
        if count == 0 {
            sleep(Duration::from_millis(500)).await;
        }
    }
}

async fn check(
    verifier: &mut PgConnection,
    stream: StreamId,
    timeout: NonZeroU32,
) -> Result<Option<u64>, Error> {
    match verify_audit_log(verifier, stream, timeout)
        .await
        .map_err(|_| Error::Check)?
    {
        Verification::Intact { .. } => Ok(None),
        Verification::Broken {
            position,
            recorded: true,
        } => Ok(Some(position)),
        Verification::Broken {
            position,
            recorded: false,
        } => Err(Error::Unrecorded { position }),
    }
}

#[cfg(test)]
mod tests;
