//! One owner drives the writer, runner and guarded dispatcher.

use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use clock::{Clock, Timestamp};
use facts_nats::{Broker, NatsBroker};
use journal::{Codec, Journal, RecordSeq, StoreError};
use journal_postgres::PostgresJournal;
use node::{CommandData, Production, ProductionChain, ProductionGuard, Query, SourceTag};
use node_runtime::{
    Arrivals, Bridge, BridgeError, CommandIdentity, Dispatch, Dispatched, Dispatcher, External, Inbound,
    OrdersPort, RestoreFrom, RunError, Runner, SendResult, ShadowOrders, Turned,
};
use sqlx::PgConnection;
use strategy_engine::Strategy;
use tokio::sync::watch;
use tokio::time::sleep;

use crate::opening::Opening;
use crate::queries::{Queries, Recovery};
use crate::{Config, ConfigError, audit, config::chain::NoStrategy, data, facts::Facts, notices, store};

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

pub(crate) type Source = Box<dyn Arrivals + Send>;

#[cfg_attr(test, derive(Default))]
pub(crate) struct Sources {
    sources: Vec<Source>,
    /// The full profile's venue queries. Their answers take the turn after the other sources.
    pub(crate) queries: Option<Queries>,
    input: usize,
    gap: usize,
}

impl Sources {
    /// `files` are the readers of the full profile's files. Like every source here, they are
    /// not polled while the books still have positions to adopt.
    pub(crate) fn new(
        data: data::Inputs,
        monitor: audit::AuditMonitor,
        files: Vec<Source>,
        queries: Option<Queries>,
    ) -> Self {
        let mut sources: Vec<Source> = vec![Box::new(data.bars), Box::new(data.session), Box::new(monitor)];
        if let Some(closes) = data.closes {
            sources.push(Box::new(closes));
        }
        sources.extend(files);
        Self {
            sources,
            queries,
            input: 0,
            gap: 0,
        }
    }

    fn ask(&mut self, query: Query) {
        if let Some(queries) = &mut self.queries {
            queries.ask(query);
        }
    }

    // Independent rotations: polling for loss must never skip a source's input turn.
    fn next<T>(
        &mut self,
        mut cursor: usize,
        mut poll: impl FnMut(&mut dyn Arrivals) -> Poll<T>,
    ) -> (usize, Poll<T>) {
        let count = self
            .sources
            .len()
            .saturating_add(usize::from(self.queries.is_some()));
        for _ in 0..count {
            let at = cursor;
            cursor = cursor.saturating_add(1);
            if cursor >= count {
                cursor = 0;
            }
            let value = match (self.sources.get_mut(at), &mut self.queries) {
                (Some(source), _) => poll(source.as_mut()),
                (None, Some(queries)) => poll(queries),
                (None, None) => Poll::Pending,
            };
            if value.is_ready() {
                return (cursor, value);
            }
        }
        (cursor, Poll::Pending)
    }
}

impl Arrivals for Sources {
    fn poll_input(&mut self, cx: &mut Context<'_>) -> Poll<External> {
        let (cursor, input) = self.next(self.input, |s| s.poll_input(cx));
        self.input = cursor;
        input
    }

    fn poll_gap(&mut self, cx: &mut Context<'_>) -> Poll<SourceTag> {
        let (cursor, gap) = self.next(self.gap, |s| s.poll_gap(cx));
        self.gap = cursor;
        gap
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

// Until another attempt at what the journal's store did not do.
const RETRY: Duration = Duration::from_millis(100);

type Sending = Dispatcher<CommandData, store::Committed, Port, ProductionGuard>;

/// The orders port of a run: the shadow port, which a test watches.
pub(crate) struct Port {
    shadow: ShadowOrders,
    /// The commands this process gave the port.
    #[cfg(test)]
    pub(crate) given: Vec<ids::CommandId>,
}

impl<C> OrdersPort<C> for Port
where
    ShadowOrders: OrdersPort<C>,
{
    fn identity(&self, command: &C) -> CommandIdentity {
        self.shadow.identity(command)
    }

    fn send(&mut self, dispatch: Dispatch<C>) {
        #[cfg(test)]
        self.given
            .push(self.shadow.identity(dispatch.command()).command_id);
        self.shadow.send(dispatch);
    }

    fn poll_result(&mut self, context: &mut Context<'_>) -> Poll<SendResult> {
        <ShadowOrders as OrdersPort<C>>::poll_result(&mut self.shadow, context)
    }
}

type Live<S> = Runner<ProductionChain, Production<S>, PostgresJournal, SharedClock, Sending>;

/// A data-only node has no strategy and no broker.
pub(crate) struct Driver<S: Strategy = NoStrategy, B: Broker = NatsBroker> {
    pub(crate) runner: Live<S>,
    /// Present in the full profile. It alone then drives turns.
    pub(crate) inbound: Option<Bridge<Facts<B>>>,
    /// The positions the books still have to adopt. It alone then drives turns. `None` once
    /// they hold all of them, and in a stream whose opening has closed.
    pub(crate) opening: Option<Opening>,
    clock: SharedClock,
    pub(crate) status: watch::Sender<crate::Status>,
    pub(crate) commits: notices::Commits,
    /// What the restored state still had to learn from the venue.
    recovery: Recovery,
}

#[cfg(test)]
impl Driver {
    pub(crate) async fn restore(
        config: &Config,
        clock: SharedClock,
        strategies: Vec<crate::Implementation<NoStrategy>>,
    ) -> Result<Self, Error> {
        let writer = store::connect(config).await?;
        Self::restore_on(writer, config, clock, strategies, None).await
    }
}

impl<S: Strategy, B: Broker> Driver<S, B> {
    /// Restore with a writer session the caller has connected. The full profile takes the
    /// broker its publishers' deliveries come from, and a data-only node takes none.
    pub(crate) async fn restore_on(
        writer: PgConnection,
        config: &Config,
        clock: SharedClock,
        strategies: Vec<crate::Implementation<S>>,
        broker: Option<B>,
    ) -> Result<Self, Error> {
        let (settings, capacity) = config.drive()?;
        let facts = match (config.registrations().is_empty(), broker) {
            (true, None) => None,
            (false, Some(broker)) => Some(config.facts(broker)?),
            (true, Some(_)) | (false, None) => return Err(ConfigError::Invalid("facts").into()),
        };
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
        let recovery = node.read(|state| Recovery::new(state.get().views().execution.get()));
        // The first release of the start-up hold closes the opening for good.
        let released = node.read(|state| state.get().views().controls.get().startup_released());
        let opening = (!released).then(|| config.opening()).flatten();
        let (wake, commits) = watch::channel(position);
        let status = watch::Sender::new(crate::Status {
            left_out: config.left_out(),
            ..crate::Status::default()
        });
        let (gaps, journalled) = watch::channel(None);
        let inbound = facts.map(|(inbound, attempts)| Bridge::new(Facts::new(inbound, journalled), attempts));
        let dispatcher = Dispatcher::try_new(
            store::Committed {
                gaps,
                wake,
                status: status.clone(),
                publish_data: config.publication.is_some(),
                queries: Vec::new(),
                adoption: None,
            },
            Port {
                shadow: ShadowOrders::try_new(capacity)?,
                #[cfg(test)]
                given: Vec::new(),
            },
            engines.dispatch_guard(),
            store::COMMANDS,
            capacity,
        )?;
        let runner = Runner::try_new(node, engines, writer, clock.clone(), dispatcher, settings)?;
        Ok(Self {
            runner,
            inbound,
            opening,
            clock,
            commits,
            status,
            recovery,
        })
    }

    /// Drive one turn and its dispatches. Return after progress so the owner can
    /// service supervisor work even when inputs never run dry.
    pub(crate) async fn step(&mut self, sources: &mut Sources) -> Result<Turned, Error> {
        if self.opening.as_ref().is_some_and(Opening::is_done) {
            self.opening = None;
        }
        let turned = loop {
            let result = match (&mut self.opening, &mut self.inbound) {
                (Some(opening), _) => self.runner.turn(opening).await.map_err(BridgeError::Run),
                (None, None) => self.runner.turn(sources).await.map_err(BridgeError::Run),
                (None, Some(bridge)) => {
                    let result = bridge.turn_with(&mut self.runner, sources).await;
                    if bridge.inbound_mut().source_ended() {
                        self.status
                            .send_if_modified(|s| !std::mem::replace(&mut s.source_ended, true));
                    }
                    result
                }
            };
            match result {
                Ok(turned) => break turned,
                Err(BridgeError::Run(error)) => self.backoff(error).await?,
                Err(BridgeError::Store(error)) => self.inbox_backoff(error.into()).await?,
                // The journal already holds what the delivery caused and the broker gives it
                // again: there is nothing to undo or to wait out. Go on to dispatch.
                Err(BridgeError::Acknowledge(_)) => break Turned::Idle,
            }
        };
        if let Some(outcome) = self.runner.release_mut().inner_mut().adoption.take()
            && let Some(opening) = &mut self.opening
        {
            match outcome {
                Ok(()) => opening.taken(),
                // The row is never taken, so the opening offers nothing more.
                Err(code) => self.status.send_modify(|s| s.opening_stopped = Some(code)),
            }
        }
        // Taken from the released turns themselves, halted or not: a watch of the latest
        // position can skip one.
        for query in self.runner.release_mut().inner_mut().queries.drain(..) {
            self.recovery.asked(&query);
            sources.ask(query);
        }
        if self.status.borrow().inbox_retry.is_some() {
            self.status.send_modify(|s| s.inbox_retry = None);
        }
        if turned == Turned::Idle && self.status.borrow().retry.is_some() {
            self.status.send_modify(|s| s.retry = None);
        }
        if let Some(reason) = self.runner.stopped() {
            return Err(RunError::Stopped { reason, cause: None }.into());
        }
        let idle = loop {
            match self.runner.dispatch().await? {
                Dispatched::Idle => break true,
                Dispatched::Blocked => break false,
                Dispatched::Sent { .. } | Dispatched::Held { .. } | Dispatched::Returned { .. } => {}
            }
        };
        // Idle follows `Start` and the turn of every command an earlier process left owed.
        if idle {
            let recovery = &mut self.recovery;
            let lookups = self
                .runner
                .node()
                .read(|state| recovery.take(state.get().views().execution.get()));
            for query in lookups {
                sources.ask(query);
            }
        }
        Ok(turned)
    }

    /// The runner retains the turn. Report even the first retry, including
    /// during Start and Stop, before waiting on a potentially broken writer.
    pub(crate) async fn backoff(&mut self, error: RunError) -> Result<(), Error> {
        let (delay, check) = match &error {
            RunError::NotCommitted(cause) => (RETRY, matches!(cause, StoreError::Unavailable)),
            RunError::ClockBehind { now, last } => {
                let behind = last.since(*now);
                (behind.min(WRITER_CHECK), behind >= WRITER_CHECK)
            }
            RunError::Stopped { .. } => return Err(error.into()),
        };
        self.status.send_modify(|s| s.retry = Some(error));
        self.pause(delay, check).await
    }

    /// The bridge keeps the delivery, unacknowledged, and the next call goes on with it.
    async fn inbox_backoff(&mut self, error: StoreError) -> Result<(), Error> {
        let check = matches!(error, StoreError::Unavailable);
        self.status.send_modify(|s| s.inbox_retry = Some(error));
        self.pause(RETRY, check).await
    }

    async fn pause(&mut self, delay: Duration, check: bool) -> Result<(), Error> {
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
            () = async {
                match (&mut self.opening, &mut self.inbound) {
                    (Some(opening), _) => self.runner.wait(opening).await,
                    (None, None) => self.runner.wait(sources).await,
                    (None, Some(bridge)) => bridge.wait_with(&mut self.runner, sources).await,
                }
            } => {}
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
