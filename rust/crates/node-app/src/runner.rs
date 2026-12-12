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
use tokio::sync::watch;
use tokio::time::sleep;

use crate::{Config, ConfigError, audit, config::chain::NoStrategy, data, notices, store};

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("journal connection timed out")]
    ConnectTimeout,
    #[error("cannot connect to the journal")]
    Connect,
    #[error("another writer owns the stream")]
    WriterBusy,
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
    #[cfg_attr(test, expect(dead_code, reason = "tests substitute scripted sources"))]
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
    pub(crate) commits: notices::Commits,
}

impl Driver {
    pub(crate) async fn restore(config: &Config, clock: SharedClock) -> Result<Self, Error> {
        let (settings, capacity) = config.runtime()?;
        let (node, engines) = config.compose::<NoStrategy>(vec![])?;
        let mut writer = store::open(config, Codec::new(settings.limits)).await?;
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
        let dispatcher = Dispatcher::try_new(
            store::Committed(wake),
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
        })
    }

    /// Drive one turn and its dispatches. Return after progress so the owner can
    /// service supervisor work even when inputs never run dry.
    pub(crate) async fn step(&mut self, sources: &mut Sources) -> Result<Turned, Error> {
        loop {
            let turned = match self.runner.turn(sources).await {
                Ok(turned) => turned,
                Err(RunError::NotCommitted(error)) => {
                    // A broken session also appears as Unavailable. Check it on
                    // the same connection before retrying the retained turn.
                    if matches!(error, StoreError::Unavailable) {
                        self.check_writer().await?;
                    }
                    sleep(Duration::from_millis(100)).await;
                    continue;
                }
                Err(RunError::ClockBehind { now, last }) => {
                    let behind = last.since(now);
                    sleep(behind.min(WRITER_CHECK)).await;
                    if behind >= WRITER_CHECK {
                        self.check_writer().await?;
                    }
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            // A failed lifecycle turn is committed but cannot start the node.
            if let Some(reason) = self.runner.stopped() {
                return Err(RunError::Stopped { reason, cause: None }.into());
            }
            if turned == Turned::ShutDown {
                return Ok(turned);
            }
            while !matches!(
                self.runner.dispatch().await?,
                Dispatched::Idle | Dispatched::Blocked
            ) {}
            if turned != Turned::Idle {
                return Ok(turned);
            }
            self.wait(sources).await?;
        }
    }

    async fn check_writer(&mut self) -> Result<(), StoreError> {
        // A zero-frame read checks the session without fetching any history.
        self.runner
            .journal_mut()
            .read(RecordSeq::BEFORE_FIRST, &mut [], &mut [])
            .await?;
        Ok(())
    }

    async fn wait(&mut self, sources: &mut Sources) -> Result<(), Error> {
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
