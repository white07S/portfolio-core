//! One owner drives the writer, runner and guarded dispatcher.

use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use clock::{Clock, Timestamp};
use journal::{Codec, Journal, RecordSeq, StoreError};
use journal_postgres::PostgresJournal;
use node::{CommandData, Production, ProductionChain, ProductionGuard, SourceTag};
use node_runtime::{
    Arrivals, Dispatched, Dispatcher, External, RestoreFrom, RunError, Runner, ShadowOrders, Turned,
};
use sqlx::PgConnection;
use tokio::sync::watch;
use tokio::time::sleep;

use crate::{Config, ConfigError, audit, config::chain::NoStrategy, data, notices, store};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("journal connection timed out")]
    ConnectTimeout,
    #[error("cannot connect to the journal")]
    Connect,
    #[error("another reader or writer owns the stream")]
    WriterBusy,
    /// The stream's stored manifest differs from the configuration's manifest, which
    /// includes the library's replay revision.
    #[error("the stored manifest differs from the configuration")]
    ManifestMismatch,
    #[error("unsupported journal schema version")]
    SchemaVersion,
    #[error("journal requires fsync and full_page_writes")]
    UnsafeDurability,
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Restore(#[from] node_runtime::RestoreFailure),
    #[error(transparent)]
    Setup(#[from] node_runtime::SetupError),
    #[error(transparent)]
    Run(#[from] RunError),
}

// Check the dedicated connection even if the next bar is hours away.
const WRITER_CHECK: Duration = Duration::from_secs(30);

type Source = Box<dyn Arrivals + Send>;

#[cfg_attr(test, derive(Default))]
pub(crate) struct Sources {
    sources: Vec<Source>,
    input: usize,
    gap: usize,
}

impl Sources {
    pub(crate) fn new(data: data::Inputs, monitor: audit::AuditMonitor) -> Self {
        let mut sources: Vec<Source> = vec![Box::new(data.bars), Box::new(data.session), Box::new(monitor)];
        if let Some(closes) = data.closes {
            sources.push(Box::new(closes));
        }
        Self {
            sources,
            input: 0,
            gap: 0,
        }
    }

    // Independent rotations: polling for loss must never skip a source's input turn.
    fn next<T>(
        sources: &mut [Source],
        cursor: &mut usize,
        mut poll: impl FnMut(&mut Source) -> Poll<T>,
    ) -> Poll<T> {
        let count = sources.len();
        for _ in 0..count {
            let Some(source) = sources.get_mut(*cursor) else {
                return Poll::Pending;
            };
            *cursor = cursor.saturating_add(1);
            if *cursor == count {
                *cursor = 0;
            }
            if let Poll::Ready(value) = poll(source) {
                return Poll::Ready(value);
            }
        }
        Poll::Pending
    }
}

impl Arrivals for Sources {
    fn poll_input(&mut self, cx: &mut Context<'_>) -> Poll<External> {
        Self::next(&mut self.sources, &mut self.input, |s| s.poll_input(cx))
    }

    fn poll_gap(&mut self, cx: &mut Context<'_>) -> Poll<SourceTag> {
        Self::next(&mut self.sources, &mut self.gap, |s| s.poll_gap(cx))
    }

    fn source_ended(&self) -> bool {
        self.sources.iter().any(|s| s.source_ended())
    }
}

#[derive(Clone)]
pub(crate) struct SharedClock(pub(crate) Arc<dyn Clock + Send + Sync>);

impl Clock for SharedClock {
    fn now(&self) -> Timestamp {
        self.0.now()
    }
}

type Sending = Dispatcher<CommandData, store::Committed, ShadowOrders, ProductionGuard>;
type Live = Runner<ProductionChain, Production<NoStrategy>, PostgresJournal, SharedClock, Sending>;

pub(crate) struct Driver {
    pub(crate) runner: Live,
    clock: SharedClock,
    pub(crate) status: watch::Sender<crate::Status>,
    pub(crate) commits: notices::Commits,
}

impl Driver {
    #[cfg(test)]
    pub(crate) async fn restore(
        config: &Config,
        clock: SharedClock,
        strategies: Vec<crate::Implementation<NoStrategy>>,
    ) -> Result<Self, Error> {
        let writer = store::connect(config).await?;
        Self::restore_on(writer, config, clock, strategies).await
    }

    /// Restore with a writer session the caller has connected.
    pub(crate) async fn restore_on(
        writer: PgConnection,
        config: &Config,
        clock: SharedClock,
        strategies: Vec<crate::Implementation<NoStrategy>>,
    ) -> Result<Self, Error> {
        let (settings, capacity) = config.runtime()?;
        let (node, engines) = config.compose(strategies)?;
        let mut writer = store::open(writer, config, Codec::new(settings.limits)).await?;
        let (node, engines) = node_runtime::restore(
            node,
            engines,
            &mut writer,
            &config.manifest,
            &settings,
            RestoreFrom::LatestSnapshot,
        )
        .await?;

        let position = node.read(|state| state.get().views().kernel.get().position);
        let (wake, commits) = watch::channel(position);
        let status = watch::Sender::new(crate::Status::default());
        let dispatcher = Dispatcher::try_new(
            store::Committed {
                wake,
                status: status.clone(),
                publish_data: config.publication.is_some(),
            },
            ShadowOrders::try_new(capacity)?,
            engines.dispatch_guard(),
            store::COMMANDS,
            capacity,
        )?;
        let runner = Runner::try_new(node, engines, writer, clock.clone(), dispatcher, settings)?;
        Ok(Self {
            runner,
            clock,
            commits,
            status,
        })
    }

    /// Drive one turn and its dispatches. Return after progress so the owner can
    /// service supervisor work even when inputs never run dry.
    pub(crate) async fn step(&mut self, sources: &mut Sources) -> Result<Turned, Error> {
        let turned = loop {
            match self.runner.turn(sources).await {
                Ok(turned) => break turned,
                Err(error) => self.backoff(error).await?,
            }
        };
        if turned == Turned::Idle && self.status.borrow().retry.is_some() {
            self.status.send_modify(|s| s.retry = None);
        }
        if let Some(reason) = self.runner.stopped() {
            return Err(RunError::Stopped { reason, cause: None }.into());
        }
        while !matches!(
            self.runner.dispatch().await?,
            Dispatched::Idle | Dispatched::Blocked
        ) {}
        Ok(turned)
    }

    /// The runner retains the turn. Report even the first retry, including
    /// during Start and Stop, before waiting on a potentially broken writer.
    pub(crate) async fn backoff(&mut self, error: RunError) -> Result<(), Error> {
        let (delay, check) = match &error {
            RunError::NotCommitted(cause) => (
                Duration::from_millis(100),
                matches!(cause, StoreError::Unavailable),
            ),
            RunError::ClockBehind { now, last } => {
                let behind = last.since(*now);
                (behind.min(WRITER_CHECK), behind >= WRITER_CHECK)
            }
            RunError::Stopped { .. } => return Err(error.into()),
        };
        self.status.send_modify(|s| s.retry = Some(error));
        if check {
            self.check_writer().await?;
        }
        sleep(delay).await;
        Ok(())
    }

    async fn check_writer(&mut self) -> Result<(), StoreError> {
        // A zero-frame read checks the session without fetching any history.
        self.runner
            .journal_mut()
            .read(RecordSeq::BEFORE_FIRST, &mut [], &mut [])
            .await?;
        Ok(())
    }

    pub(crate) async fn wait(&mut self, sources: &mut Sources) -> Result<(), Error> {
        let deadline = self
            .runner
            .node()
            .read(|state| state.get().views().kernel.get().timers.next_deadline());
        tokio::select! {
            () = self.runner.wait(sources) => {}
            () = async {
                if let Some(at) = deadline {
                    sleep(at.since(self.clock.now())).await;
                } else {
                    std::future::pending().await
                }
            } => {}
            () = sleep(WRITER_CHECK) => self.check_writer().await?,
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/runner.rs"]
mod tests;
