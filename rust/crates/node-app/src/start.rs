//! Assemble a restored node of either profile. The caller drives the single writer
//! future. The adapter handles and task sets belong to that same run.

use std::{num::NonZeroU64, pin::Pin, sync::Arc, time::Duration};

use accounting_file::{
    ClassificationsFault, ClassificationsStartError, MovementsFault, StartError as MovementsStartError,
};
use connector_client::{QueryConnectError, QueryLoad};
use facts_nats::Broker;
use journal::{Codec, Disposition, StoreError};
use node::{Code, CommandData, DurableTurn, Input, LifecycleInput, SourceTag, VenueFact};
use node_runtime::{RunError, ShutdownError, Turned};
use notify_http::{Notifier, PostError};
use sqlx::{Connection, PgConnection};
use strategy_engine::Strategy;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{Sleep, sleep, timeout};
use zeroize::Zeroizing;

use crate::queries::{Queries, QueryFaultCode};
use crate::runner::{self, Driver, SharedClock, Sources};
use crate::{
    Config, ConfigError, Implementation, NoStrategy, NoticePoster, PublicationStall, audit, data, deliveries,
    endpoints, facts, notices, relay, store,
};

/// Latest observations, without documents, connection strings or credentials.
#[derive(Debug, Default)]
pub struct Status {
    pub started: bool,
    pub stopping: bool,
    pub session_connected: bool,
    pub audit_healthy: bool,
    pub broken_at: Option<u64>,
    /// Journal positions still to apply to the current projection.
    pub projection_lag: Option<u64>,
    /// A permanent source failure survives later transient faults.
    pub source_ended: bool,
    pub last_input_fault: Option<data::Fault>,
    /// The latest fault of the full profile's movements file: its code, and its line where the
    /// reader gives one. A later good read does not clear it. Always `None` in a data-only node.
    pub last_movements_fault: Option<MovementsFault>,
    /// The same of its classifications file.
    pub last_classifications_fault: Option<ClassificationsFault>,
    pub last_post_error: Option<PostError>,
    /// The runner is backing off. A commit clears this indication.
    pub retry: Option<RunError>,
    /// The inbox store failed on a broker's delivery and the node is backing off. Nothing was
    /// acknowledged. A later success clears this indication.
    pub inbox_retry: Option<StoreError>,
    /// Publication is behind: its oldest unsent event is overdue or parked. The node keeps
    /// committing and stays ready. Always `None` without publication.
    pub publication_stall: Option<PublicationStall>,
    /// How the venue queries of the full profile keep up with what is asked. Of this field,
    /// watchers are told when `limit_reached` or `faults_lost` rises. All zero in a data-only node.
    pub query_load: QueryLoad,
    /// The code of the latest fault of a venue query. It does not say which question failed,
    /// and a later answer does not clear it. Watchers are told of every new fault.
    pub last_query_fault: Option<QueryFaultCode>,
    /// Why the full profile stopped adopting its opening positions, without a lot or an account.
    /// The node then takes no further arrival from outside and keeps its start-up hold. Always
    /// `None` in a data-only node.
    pub opening_stopped: Option<Code>,
    /// One line per holding outside the books. Starts afresh after every restart.
    pub left_out: Vec<crate::LeftOutStatus>,
}

impl Status {
    /// Input readiness only. The startup hold remains in force.
    #[must_use]
    pub fn ready(&self) -> bool {
        self.started
            && !self.stopping
            && self.session_connected
            && self.audit_healthy
            && self.broken_at.is_none()
            && !self.source_ended
            && self.retry.is_none()
            && self.inbox_retry.is_none()
    }

    // Only the release handler sees these readings, after installation. A
    // reconnect can already be queued behind a loss by the time it commits.
    pub(crate) fn committed(&mut self, turn: &DurableTurn<CommandData>) {
        self.retry = None;
        let applied = turn.footer().disposition == Disposition::Applied;
        match &turn.input().payload().0 {
            Input::Lifecycle(LifecycleInput::Start) => self.started = applied,
            Input::Venue(VenueFact::SessionStatus { venue, connected }) => {
                if venue.as_str() == node::AUDIT_LOG_VENUE {
                    self.audit_healthy = applied && *connected;
                } else {
                    self.session_connected = applied && *connected;
                }
            }
            Input::Venue(fact) if applied => {
                for entry in &mut self.left_out {
                    entry.observe(fact);
                }
            }
            Input::Market(_)
            | Input::Venue(_)
            | Input::Timer(_)
            | Input::Operator(_)
            | Input::Approval(_)
            | Input::Lifecycle(_)
            | Input::Accounting(_) => {}
        }
        if applied && !self.left_out.is_empty() {
            for output in turn.outputs() {
                if let node::OutputData::Fact(node::Fact::VenueQuery(query)) = output.payload()
                    && let Some((request, scope)) = node::requested_report(query)
                {
                    for entry in self.left_out.iter_mut().filter(|entry| entry.book == scope) {
                        entry.begin(request);
                    }
                }
            }
        }
    }

    /// Keep the query client's load, and say whether watchers are to be told of it.
    pub(crate) fn queried(&mut self, load: QueryLoad) -> bool {
        let told = load.limit_reached > self.query_load.limit_reached
            || load.faults_lost > self.query_load.faults_lost;
        self.query_load = load;
        told
    }

    fn fault(&mut self, fault: data::Fault) {
        self.source_ended |= match fault {
            data::Fault::Bars(f) => f.kind == connector_client::DataFaultKind::TaskEnded,
            data::Fault::Closes(f) => f.kind == closes_file::ClosesFaultKind::TaskEnded,
        };
        self.last_input_fault = Some(fault);
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Notify(#[from] notify_http::ConfigError),
    #[error(transparent)]
    Runner(#[from] runner::Error),
    #[error(transparent)]
    Projection(#[from] audit::Error),
    #[error(transparent)]
    Input(#[from] data::Error),
    /// The client of the venue queries could not start.
    #[error("cannot start the venue query client of orders_client: {0}")]
    Queries(#[from] QueryConnectError),
    /// The reader of the movements file could not start.
    #[error("cannot start the movements file reader: {0}")]
    Movements(#[from] MovementsStartError),
    /// The reader of the classifications file could not start.
    #[error("cannot start the classifications file reader: {0}")]
    Classifications(#[from] ClassificationsStartError),
    #[error(transparent)]
    Delivery(#[from] notices::Error),
    #[error("cannot connect to {0}")]
    Connection(&'static str),
    /// The address of this setting could not be bound.
    #[error("cannot listen on {0}")]
    Listen(&'static str),
    #[error(transparent)]
    Publication(#[from] relay::Error),
    #[error("supervised task ended unexpectedly")]
    TaskEnded,
    #[error("shutdown deadline expired")]
    Deadline,
    #[error("shutdown deadline expired draining notices")]
    DrainDeadline,
    #[error("shutdown deadline expired storing a snapshot")]
    SnapshotDeadline,
    #[error("run failed ({cause}) and shutdown failed ({shutdown})")]
    Shutdown { cause: Box<Error>, shutdown: Box<Error> },
    #[error("snapshot failed")]
    Snapshot(#[source] StoreError),
}

pub(crate) struct Settings<'a> {
    pub(crate) runtime: node_runtime::Config,
    pub(crate) inputs: data::Settings<'a>,
    pub(crate) projections: projections_postgres::Settings,
    pub(crate) audit_source: SourceTag,
    pub(crate) interval: NonZeroU64,
    pub(crate) shutdown: Duration,
    pub(crate) current: Zeroizing<String>,
    pub(crate) audit: Zeroizing<String>,
    pub(crate) publication: Option<relay::Settings<'a>>,
}

/// Restore a data-only node with the document's required HTTP notice destination.
pub async fn start(
    config: Config,
    strategies: Vec<Implementation<NoStrategy>>,
) -> Result<Running<Notifier>, Error> {
    let poster = configured(&config)?;
    let runtime = config.runtime()?.0;
    assemble(config, runtime, strategies, poster).await
}

/// Restore a data-only node with one custom destination. Omit the document's `notify` section.
pub async fn start_with_poster<P: NoticePoster>(
    config: Config,
    strategies: Vec<Implementation<NoStrategy>>,
    poster: P,
) -> Result<Running<P>, Error> {
    unconfigured(&config)?;
    let runtime = config.runtime()?.0;
    assemble(config, runtime, strategies, poster).await
}

/// Restore a node of the full profile in shadow, with the document's required HTTP notice
/// destination. It runs `strategies`, one for each registration in ascending tag order, and sends
/// no order command: it has no transport for one.
///
/// It takes `node.orders` of `shadow` with `orders_client.access` of `read_only`, and
/// registrations of one account each.
pub async fn start_full<S: Strategy>(
    config: Config,
    strategies: Vec<Implementation<S>>,
) -> Result<Running<Notifier, S>, Error> {
    let runtime = config.full()?.0;
    let poster = configured(&config)?;
    assemble(config, runtime, strategies, poster).await
}

/// [`start_full`] with one custom destination. Omit the document's `notify` section.
pub async fn start_full_with_poster<S: Strategy, P: NoticePoster>(
    config: Config,
    strategies: Vec<Implementation<S>>,
    poster: P,
) -> Result<Running<P, S>, Error> {
    let runtime = config.full()?.0;
    unconfigured(&config)?;
    assemble(config, runtime, strategies, poster).await
}

/// The destination of the document's `notify` section.
fn configured(config: &Config) -> Result<Notifier, Error> {
    let settings = config.notify().ok_or(ConfigError::Invalid("notify"))?;
    Ok(Notifier::new(settings)?)
}

/// A caller's own destination takes the place of the section.
fn unconfigured(config: &Config) -> Result<(), Error> {
    if config.notify().is_some() {
        return Err(ConfigError::Invalid("notify").into());
    }
    Ok(())
}

async fn connect(key: &'static str, url: &str) -> Result<PgConnection, Error> {
    timeout(Duration::from_secs(30), PgConnection::connect(url.trim()))
        .await
        .map_err(|_| Error::Connection(key))?
        .map_err(|_| Error::Connection(key))
}

async fn assemble<S: Strategy, P: NoticePoster>(
    config: Config,
    runtime: node_runtime::Config,
    strategies: Vec<Implementation<S>>,
    poster: P,
) -> Result<Running<P, S>, Error> {
    // Before any connection: a broker's consumer is created as it is connected.
    config.check_implementations(&strategies)?;
    let settings = config.startup(runtime)?;
    // Before the journal is opened: a stream's first open fixes whether it publishes.
    let (writer, publication) = match settings.publication {
        Some(publication) => {
            let pool = relay::pool(&publication.database).await?;
            let mut writer = store::connect(&config).await?;
            let relay = relay::connect(publication, pool, &mut writer).await?;
            (writer, Some(relay))
        }
        None => (store::connect(&config).await?, None),
    };
    let clock = SharedClock(Arc::new(clock::RealClock::new()));
    // The full profile alone has a broker and signed endpoints.
    let broker = match config.inbound() {
        Some(settings) => Some(facts::connect(settings).await?),
        None => None,
    };
    let signed = match config.signed() {
        Some((approval, operator)) => {
            Some(endpoints::Bound::connect(approval, operator, clock.clone()).await?)
        }
        None => None,
    };
    let driver = Driver::restore_on(writer, &config, clock.clone(), strategies, broker).await?;
    let projections = audit::start(
        &settings.runtime,
        settings.projections,
        settings.audit_source,
        settings.interval,
        connect("node.current", &settings.current).await?,
        connect("node.audit", &settings.audit).await?,
        connect("node.audit", &settings.audit).await?,
    )
    .await?;
    let status = driver.status.clone();
    status.send_modify(|s| s.broken_at = *projections.broken_at.borrow());
    let (inputs, mut drains) = data::start(settings.inputs, driver.runner.node(), &clock, move |fault| {
        status.send_modify(|s| s.fault(fault));
    })?;
    let files = config.followed().start(&clock.0, &driver.status, &mut drains)?;
    let queries = config
        .queries()?
        .map(|bindings| Queries::start(bindings, clock.0.clone(), &driver.status, &mut drains))
        .transpose()?;
    let notices = deliveries::start(
        Codec::new(settings.runtime.limits),
        driver.commits.clone(),
        poster,
        driver.status.clone(),
    );
    let relay = relay::Task::start(publication, driver.status.clone());
    // Served once nothing else can fail the startup.
    let endpoints = signed.map(endpoints::Bound::serve).unwrap_or_default();
    Ok(Running {
        relay,
        endpoints,
        sources: Sources::new(inputs, projections.monitor, files, queries),
        drains,
        tasks: projections.tasks,
        broken_at: projections.broken_at,
        lag: projections.lag,
        shutdown: settings.shutdown,
        notices,
        driver,
    })
}

/// A single run. Dropping the handle or cancelling `run_until` requires a
/// fresh restore. The writer is deliberately the last resource released.
#[must_use]
pub struct Running<P: NoticePoster, S: Strategy = NoStrategy> {
    sources: Sources,
    drains: JoinSet<()>,
    tasks: JoinSet<audit::Error>,
    broken_at: watch::Receiver<Option<u64>>,
    lag: watch::Receiver<Option<u64>>,
    shutdown: Duration,
    notices: notices::Notices<P>,
    relay: relay::Task,
    pub(crate) endpoints: endpoints::Tasks,
    driver: Driver<S>,
}

impl<P: NoticePoster, S: Strategy> Running<P, S> {
    #[must_use]
    pub fn status(&self) -> watch::Receiver<Status> {
        self.driver.status.subscribe()
    }

    /// Drive turns until the signal completes or a supervised task fails.
    /// A shutdown error means the next run must recover from the journal.
    pub async fn run_until(mut self, shutdown: impl Future<Output = ()>) -> Result<(), Error> {
        let status = self.driver.status.clone();
        let result = tokio::select! {
            biased;
            error = supervise(&mut self.tasks, &mut self.drains, &mut self.broken_at, &mut self.lag, &status) => Err(error),
            error = self.relay.failed() => Err(error.into()),
            error = self.endpoints.failed() => Err(error),
            () = shutdown => Ok(()),
            result = drive(&mut self.driver, &mut self.sources, &mut self.notices) => result,
        };
        status.send_modify(|s| {
            s.stopping = true;
            if let Err(Error::Projection(audit::Error::Unrecorded { position })) = &result {
                s.broken_at = Some(*position);
            }
        });
        // The relay finishes its cycle and the endpoints their open requests while the writer
        // stops, on the same budget.
        let mut deadline = std::pin::pin!(sleep(self.shutdown));
        self.relay.stop();
        self.endpoints.stop();
        // A stopped runner or a lost writer can only be restored. Do not
        // relaunch a failed poster during drain. Its record stays pending.
        let stopped = if matches!(result, Err(Error::Runner(_))) {
            Ok(())
        } else {
            let drain = if matches!(result, Err(Error::Delivery(_))) {
                None
            } else {
                Some(&mut self.notices)
            };
            stop(&mut self.driver, drain, deadline.as_mut()).await
        };
        self.relay.join(deadline.as_mut()).await;
        self.endpoints.join(deadline).await;
        self.notices.stop().await;
        self.drains.shutdown().await;
        self.tasks.shutdown().await;
        match (result, stopped) {
            (Err(cause), Err(shutdown)) => Err(Error::Shutdown {
                cause: Box::new(cause),
                shutdown: Box::new(shutdown),
            }),
            (result, Ok(())) | (Ok(()), result) => result,
        }
    }
}

impl<P: NoticePoster, S: Strategy> Drop for Running<P, S> {
    fn drop(&mut self) {
        // Cancellation must not leave the receiver's final value ready.
        self.driver
            .status
            .send_if_modified(|s| !std::mem::replace(&mut s.stopping, true));
    }
}

async fn supervise(
    tasks: &mut JoinSet<audit::Error>,
    drains: &mut JoinSet<()>,
    broken: &mut watch::Receiver<Option<u64>>,
    lag: &mut watch::Receiver<Option<u64>>,
    status: &watch::Sender<Status>,
) -> Error {
    loop {
        tokio::select! {
            exit = tasks.join_next() => return match exit {
                Some(Ok(error)) => Error::Projection(error),
                _ => Error::TaskEnded,
            },
            exit = drains.join_next(), if !drains.is_empty() => {
                // Normal completion follows the source's final TaskEnded fault.
                if let Some(Err(_)) = exit {
                    return Error::TaskEnded;
                }
            }
            Ok(()) = broken.changed() => status.send_modify(|s| s.broken_at = *broken.borrow_and_update()),
            Ok(()) = lag.changed() => status.send_modify(|s| s.projection_lag = *lag.borrow_and_update()),
        }
    }
}

async fn drive<S: Strategy>(
    driver: &mut Driver<S>,
    sources: &mut Sources,
    notices: &mut notices::Notices<impl NoticePoster>,
) -> Result<(), Error> {
    loop {
        let turned = {
            // An append can retry indefinitely. Notice task loss must still
            // reach the supervisor without interrupting an ordinary commit.
            let mut step = std::pin::pin!(driver.step(sources));
            tokio::select! {
                result = step.as_mut() => result?,
                result = notices.wait() => {
                    result?;
                    step.await?
                }
            }
        };
        notices.step(driver.runner.journal_mut()).await?;
        if turned == Turned::Idle {
            tokio::select! {
                result = notices.wait() => result?,
                result = driver.wait(sources) => result?,
            }
        }
    }
}

pub(crate) async fn stop<S: Strategy, B: Broker>(
    driver: &mut Driver<S, B>,
    mut notices: Option<&mut notices::Notices<impl NoticePoster>>,
    mut deadline: Pin<&mut Sleep>,
) -> Result<(), Error> {
    loop {
        let mut drained = Ok(());
        let report = driver
            .runner
            .shutdown(deadline.as_mut(), async |writer| {
                if let Some(notices) = notices.as_deref_mut() {
                    drained = deliveries::drain(notices, writer).await;
                }
            })
            .await;
        match report {
            Err(ShutdownError::Deadline) => return Err(Error::Deadline),
            Err(ShutdownError::Run(error)) => tokio::select! {
                () = deadline.as_mut() => return Err(Error::Deadline),
                result = driver.backoff(error) => result?,
            },
            Ok(report) => {
                drained?;
                if !report.drained {
                    return Err(Error::DrainDeadline);
                }
                return report
                    .snapshot
                    .ok_or(Error::SnapshotDeadline)?
                    .map_err(Error::Snapshot);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reader_that_cannot_start_names_its_file_and_keeps_its_reason() {
        for reason in [
            MovementsStartError::ZeroPollInterval,
            MovementsStartError::ZeroRows,
            MovementsStartError::NoBook,
            MovementsStartError::NoCurrency,
            MovementsStartError::NotBound,
            MovementsStartError::NoRuntime,
        ] {
            assert_eq!(
                Error::from(reason.clone()).to_string(),
                format!("cannot start the movements file reader: {reason}")
            );
        }
        for reason in [
            ClassificationsStartError::ZeroPollInterval,
            ClassificationsStartError::ZeroRows,
            ClassificationsStartError::NoBook,
            ClassificationsStartError::NotBound,
            ClassificationsStartError::NoRuntime,
        ] {
            assert_eq!(
                Error::from(reason.clone()).to_string(),
                format!("cannot start the classifications file reader: {reason}")
            );
        }
    }
}
