//! The deterministic driver: a live-mode node over a simulated clock, fed by a recording and a
//! simulated venue.
//!
//! The merge rule: simulated time advances to the earliest of the next recorded event, the next
//! due timer, the next thing the venue does and the next cash movement of the recording. At one
//! time, timers run first, then the venue's reports, then cash movements in the recording's
//! order, then recorded events in the recording's order: a movement is in the book before the
//! strategy sees the data of its instant.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::iter::Peekable;
use std::num::NonZeroUsize;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use accounting_file::MovementRow;
use clock::{Clock, SimulatedClock, Timestamp};
use contracts::CommandId;
use controls_engine::{Detector, Reason as HoldReason};
use data_engine::{Freshness, Observation, Unusable, Value};
use ids::{InstrumentId, PrincipalTag, StrategyTag};
use journal::{
    BuildId, Codec, CodecError, Deliveries, Destination, Disposition, Journal, Limits, ManifestId,
    StoreError, StreamId,
};
use market_data::SourceTag;
use node::{
    AccountingInput, CommandData, DurableTurn, Engine, Fact, Input, MarketData, OperatorCommand,
    OperatorInput, OutputData, Production, ProductionChain, ProductionGuard, Reason, ReconciliationRow,
    Scope, VenueFact, accounting_code,
};
use node_runtime::{
    Arrivals, Dispatched, Dispatcher, External, Query, Release, RunError, Runner, SetupError as RunnerError,
    Turned,
};
use portfolio::{Adoption, Balance, ReportedPosition};
use sim_venue::{Script, SimError, SimOrders, SimVenue};
use strategy_engine::Strategy;
use timers::Calendar;

use crate::accounting::{self, AccountingFilesError};
use crate::events::{Unfit, closing_session, observations, received};
use crate::setup::{NodeSetup, RunManifest, Setting, SetupError};
use crate::verify::{RunState, SnapshotError, state_of};
use crate::{Recording, RunSettings};

/// How long the run's own commands stay valid.
const COMMAND_TTL: Duration = Duration::from_secs(60);

/// The destination of the journal's command obligations.
const ORDERS: Destination = Destination(1);

/// What one run is made of.
pub struct Backtest<'a, S, J> {
    pub recording: &'a Recording,
    pub node: &'a NodeSetup,
    pub settings: &'a RunSettings,
    /// The faults the venue makes; [`Script::new`] for none.
    pub script: Script,
    /// The implementations of the registrations, in ascending tag order of the `strategy` section's
    /// registrations.
    pub strategies: Vec<(StrategyTag, S)>,
    /// Your control detectors.
    pub detectors: &'a [Arc<dyn Detector>],
    /// A new journal, created with [`NodeSetup::manifest`] of the same ids.
    pub journal: J,
    /// The runner's settings; its stream and manifest ids are the journal's.
    pub runtime: node_runtime::Config,
    pub strategy_id: BuildId,
    pub build_id: BuildId,
}

/// A run that reached the end of its recording.
#[derive(Debug)]
pub struct Finished<J> {
    /// The record of the run: every input, order, fill and decision.
    pub journal: J,
    pub turns: u64,
    /// The turns that failed and were not applied. A run with one holds the node's fault halt.
    pub not_applied: u64,
    /// The state of the node after the last turn, which [`Finished::verify`] compares with.
    pub state: RunState,
}

/// Why a run did not finish.
#[derive(Debug, thiserror::Error)]
pub enum DriverError {
    #[error(transparent)]
    Setup(#[from] SetupError),
    #[error(transparent)]
    Recording(#[from] Unfit),
    #[error("the journal's manifest is not that of this setup")]
    Manifest,
    #[error("cannot read the journal's manifest")]
    ReadManifest(#[source] CodecError),
    #[error("the journal failed")]
    Store(#[from] StoreError),
    #[error(transparent)]
    Runner(#[from] RunnerError),
    #[error(transparent)]
    Run(#[from] RunError),
    #[error("the simulated venue failed")]
    Venue(#[from] SimError),
    #[error(transparent)]
    Accounting(#[from] AccountingFilesError),
    /// A broken invariant of the driver: the node did not take an input it was offered.
    #[error("the node did not take an input")]
    Stalled,
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
}

/// The recorded events not delivered yet.
type Events = Peekable<std::vec::IntoIter<Observation>>;

/// The runner owns its clock, so the driver keeps a second handle to move it.
#[derive(Clone)]
struct Time(Rc<RefCell<SimulatedClock>>);

impl Clock for Time {
    fn now(&self) -> Timestamp {
        self.0.borrow().now()
    }
}

impl Time {
    /// Moves to `at`, or stays if that is earlier.
    fn advance_to(&self, at: Timestamp) {
        let mut clock = self.0.borrow_mut();
        let at = at.max(clock.now());
        // Not backwards, so it cannot be refused.
        let _ = clock.advance_to(at);
    }
}

/// The one external input the driver has released to the runner.
struct Next(Option<External>);

impl Arrivals for Next {
    fn poll_input(&mut self, _: &mut Context<'_>) -> Poll<External> {
        self.0.take().map_or(Poll::Pending, Poll::Ready)
    }

    fn poll_gap(&mut self, _: &mut Context<'_>) -> Poll<SourceTag> {
        Poll::Pending
    }
}

/// What the driver takes from committed turns.
#[derive(Default)]
struct Committed {
    queries: Vec<Query>,
    turns: u64,
    not_applied: u64,
    /// The first input of the recording's accounting files that the book did not take.
    not_taken: Option<AccountingFilesError>,
}

impl Release<CommandData> for Committed {
    fn destination(&self, _: &OutputData<CommandData>) -> Option<Destination> {
        None
    }

    fn release(&mut self, turn: &DurableTurn<CommandData>) {
        self.turns = self.turns.saturating_add(1);
        let failed = turn.footer().disposition != Disposition::Applied;
        if failed {
            self.not_applied = self.not_applied.saturating_add(1);
        }
        let mut reason = failed.then_some("turn_failed");
        for record in turn.outputs() {
            if let OutputData::Fact(Fact::VenueQuery(query)) = record.payload() {
                self.queries.push(*query);
            }
            if let OutputData::Fact(Fact::AccountingRefused(refused)) = record.payload() {
                reason = Some(accounting_code(refused.reason).wire_name());
            }
        }
        if let Some(reason) = reason
            && let Input::Accounting(input) = &turn.input().payload().0
            && self.not_taken.is_none()
        {
            self.not_taken = accounting::not_taken(input, reason);
        }
    }
}

type Sending = Dispatcher<CommandData, Committed, SimOrders, ProductionGuard>;
type Live<S, J> = Runner<ProductionChain, Production<S>, J, Time, Sending>;

/// The start-up reconciliation the driver asked for and has not seen the end of.
struct Reconciling {
    request: CommandId,
    ended: bool,
}

struct Driver<'a, S: Strategy, J> {
    runner: Live<S, J>,
    clock: Time,
    next: Next,
    settings: &'a RunSettings,
    book: orders::Scope,
    /// The adoptions the node takes just before the operator reconciles.
    adoptions: Vec<(SourceTag, Adoption)>,
    /// The cash movements not delivered yet, by effective time.
    movements: VecDeque<(SourceTag, MovementRow)>,
    calendar: Calendar,
    /// Inputs that go to the node before anything else of the venue.
    ready: VecDeque<(SourceTag, Input)>,
    reconciling: Option<Reconciling>,
    commands: u64,
}

impl<S, J> Driver<'_, S, J>
where
    S: Strategy,
    J: Journal + Deliveries,
{
    fn venue(&mut self) -> &mut SimOrders {
        self.runner.release_mut().port_mut()
    }

    fn move_to(&mut self, at: Timestamp) {
        self.clock.advance_to(at);
        let now = self.clock.now();
        self.venue().advance(now);
    }

    /// Runs turns and sends commands until nothing is left to do at this time.
    async fn drain(&mut self) -> Result<(), DriverError> {
        loop {
            let turned = self.runner.turn(&mut self.next).await?;
            let mut sent = false;
            loop {
                match self.runner.dispatch().await? {
                    Dispatched::Sent { .. } => sent = true,
                    Dispatched::Held { .. } | Dispatched::Returned { .. } => {
                        sent = true;
                        break;
                    }
                    Dispatched::Idle | Dispatched::Blocked => break,
                }
            }
            // Asked after the commands of the same turn have been sent.
            let queries = std::mem::take(&mut self.runner.release_mut().inner_mut().queries);
            let venue = self.venue();
            for query in queries {
                node_runtime::VenueQueries::ask(venue, query);
            }
            if let Some(error) = venue.broken() {
                return Err(error.clone().into());
            }
            if turned == Turned::Idle && !sent {
                return Ok(());
            }
        }
    }

    async fn deliver(&mut self, source: SourceTag, input: Input) -> Result<(), DriverError> {
        self.next.0 = External::new(source, None, input);
        self.drain().await?;
        // Taken by the runner as soon as it is asked.
        if self.next.0.is_some() {
            return Err(DriverError::Stalled);
        }
        Ok(())
    }

    /// An accounting input of the recording's files. A run that went on without it would give
    /// results that look right and are not, so one the book does not take fails the run.
    async fn deliver_accounting(
        &mut self,
        source: SourceTag,
        input: AccountingInput,
    ) -> Result<(), DriverError> {
        self.deliver(source, Input::Accounting(input)).await?;
        match self.runner.release_mut().inner_mut().not_taken.take() {
            Some(error) => Err(error.into()),
            None => Ok(()),
        }
    }

    async fn command(&mut self, command_id: CommandId, command: OperatorCommand) -> Result<(), DriverError> {
        let input = Input::Operator(OperatorInput {
            command_id,
            principal: PrincipalTag(self.settings.operator),
            expires_at: self.clock.now().plus(COMMAND_TTL),
            command,
        });
        let source = SourceTag::new(self.settings.operator_source);
        self.deliver(source, input).await
    }

    fn command_id(&mut self) -> Result<CommandId, DriverError> {
        self.commands = self.commands.saturating_add(1);
        CommandId::new(format!("backtest-{}", self.commands)).map_err(|_| DriverError::Stalled)
    }

    /// Whether the node still holds its start-up hold with every reference usable or closed,
    /// which is when an operator can release it.
    fn may_release(&self) -> bool {
        let now = self.clock.now();
        self.runner.node().read(|state| {
            let views = state.get().views();
            let held = views
                .controls
                .get()
                .holds()
                .any(|hold| hold.key.reason() == HoldReason::Startup);
            let data = views.data.get();
            held && data.revisions().all(|(instrument, _)| {
                matches!(
                    data.reference(&instrument, now),
                    Ok(_) | Err(Unusable::NotFresh(Freshness::Closed))
                )
            })
        })
    }

    /// The operator of the run: reconcile once the node could be released, and release it when
    /// the report has ended.
    async fn operate(&mut self) -> Result<(), DriverError> {
        if self.reconciling.is_none() && self.may_release() {
            // The book takes adoptions only while its stream is opening, so now, before the
            // report and the release, and not before the references: an adopted position of an
            // instrument with none yet would be held as a breach of risk for want of a value.
            for (source, adoption) in std::mem::take(&mut self.adoptions) {
                let input = AccountingInput::Adoption(adoption);
                self.deliver_accounting(source, input).await?;
            }
            let request = self.command_id()?;
            self.reconciling = Some(Reconciling {
                request,
                ended: false,
            });
            let scope = self.book;
            self.command(request, OperatorCommand::Reconcile { scope })
                .await?;
        }
        // `ready` still holds the end of the report until the node has it.
        let reported = self.reconciling.as_ref().is_some_and(|waiting| waiting.ended);
        if reported && self.ready.is_empty() {
            self.reconciling = None;
            let release = OperatorCommand::ReleaseHold {
                source: Engine::Kernel,
                scope: Scope::Node,
                reason: Reason::Startup,
            };
            let command_id = self.command_id()?;
            self.command(command_id, release).await?;
        }
        Ok(())
    }

    /// When the venue next has something to report or to do.
    fn venue_next(&mut self) -> Option<Timestamp> {
        if !self.ready.is_empty() {
            return Some(self.clock.now());
        }
        let latency = Duration::from_nanos(self.settings.latency);
        let venue = self.venue();
        let due = venue.next_due();
        let reports = [
            venue.facts().next_at(),
            venue.fees().next_at(),
            venue.answers().next_at(),
        ];
        reports
            .into_iter()
            .flatten()
            .map(|at| at.plus(latency))
            .chain(due)
            .min()
    }

    /// The venue's next input that has arrived by now; at one time facts go before fees and
    /// fees before answers.
    fn venue_input(&mut self) -> Result<Option<(SourceTag, Input)>, DriverError> {
        if let Some(input) = self.ready.pop_front() {
            return Ok(Some(input));
        }
        let latency = i64::try_from(self.settings.latency).unwrap_or(i64::MAX);
        let made_by = Timestamp::from_unix_nanos(self.clock.now().unix_nanos().saturating_sub(latency));
        let source = SourceTag::new(self.settings.venue_source);
        let fee_source = SourceTag::new(self.settings.fee_source);
        let venue = self.venue();
        let (fact_at, fee_at, answer_at) = (
            venue.facts().next_at(),
            venue.fees().next_at(),
            venue.answers().next_at(),
        );
        let Some(first) = [fact_at, fee_at, answer_at].into_iter().flatten().min() else {
            return Ok(None);
        };
        if first > made_by {
            return Ok(None);
        }
        if fact_at == Some(first) {
            let fact = venue.facts().pop_due(made_by);
            return Ok(fact.map(|(_, fact)| (source, Input::Venue(fact))));
        }
        if fee_at == Some(first) {
            let fee = venue.fees().pop_due(made_by);
            let input = |(_, fee)| Input::Accounting(AccountingInput::Fee(fee));
            return Ok(fee.map(|fee| (fee_source, input(fee))));
        }
        let Some((_, answer)) = venue.answers().pop_due(made_by) else {
            return Ok(None);
        };
        self.answered(source, answer.fact)?;
        Ok(self.ready.pop_front())
    }

    /// The cash and positions the book holds, which the venue does not know.
    fn held(&self) -> (Vec<Balance>, Vec<ReportedPosition>) {
        self.runner.node().read(|state| {
            let views = state.get().views();
            let portfolio = views.portfolio.get();
            portfolio.book(&self.book).map_or_else(Default::default, |book| {
                let positions = book
                    .positions()
                    .filter(|(_, position)| !position.quantity().is_zero())
                    .map(|(instrument, position)| ReportedPosition {
                        instrument,
                        quantity: position.quantity(),
                        currency: position.cost_basis().currency(),
                    })
                    .collect();
                (book.cash().to_vec(), positions)
            })
        })
    }

    /// Queues one part of an answer. The venue holds no cash and no position of the account
    /// before any order, so the report the driver asked for is completed from the book: the cash
    /// it opened with, as moved since, and the positions adopted.
    fn answered(&mut self, source: SourceTag, mut fact: VenueFact) -> Result<(), DriverError> {
        // Read first: the end of the report borrows the driver's waiting reconciliation.
        let end = matches!(fact, VenueFact::ReconciliationEnd { .. }).then(|| self.held());
        if let VenueFact::ReconciliationEnd {
            request_id,
            scope,
            rows,
            complete,
            ..
        } = &mut fact
            && let Some(waiting) = &mut self.reconciling
            && waiting.request == *request_id
            && let Some((cash, positions)) = end
        {
            let held = cash
                .into_iter()
                .map(ReconciliationRow::Cash)
                .chain(positions.into_iter().map(ReconciliationRow::Position));
            for row in held {
                let row = VenueFact::ReconciliationRow {
                    request_id: *request_id,
                    scope: *scope,
                    row,
                };
                self.ready.push_back((source, Input::Venue(row)));
                *rows = rows.saturating_add(1);
            }
            complete.positions = true;
            complete.cash = true;
            waiting.ended = true;
        }
        self.ready.push_back((source, Input::Venue(fact)));
        Ok(())
    }

    /// The venue sees a recorded event first, so an order sent in answer to it can fill on it.
    async fn market(&mut self, observation: Observation) -> Result<(), DriverError> {
        let now = self.clock.now();
        let observation = received(observation, now);
        match observation.value {
            Value::Quote(quote) => self.venue().on_quote(now, &quote)?,
            Value::Bar(bar, _) => {
                // A computed series can inform a strategy, but cannot fill a resting order.
                let tradable = self.runner.node().read(|state| {
                    state
                        .get()
                        .views()
                        .data
                        .get()
                        .stream(&observation.stream())
                        .is_some_and(|stream| stream.bar_price_step.is_none())
                });
                if tradable {
                    let closes = closing_session(&self.calendar, self.book.venue(), &bar.header);
                    self.venue().on_bar(now, &bar, closes)?;
                }
            }
            // Only quotes and bars fill.
            Value::Trade(_) => {}
        }
        let source = observation.value.header().source;
        let input = Input::Market(MarketData::Observation(observation));
        self.deliver(source, input).await?;
        self.operate().await
    }

    /// Starts the node and reports the venue session connected.
    async fn connect(&mut self) -> Result<(), DriverError> {
        // The first turn is the node's start.
        self.drain().await?;
        let session = VenueFact::SessionStatus {
            venue: self.book.venue(),
            connected: true,
        };
        let source = SourceTag::new(self.settings.venue_source);
        self.deliver(source, Input::Venue(session)).await
    }

    /// Moves to the next thing that happens and takes it; `false` when nothing is left.
    async fn step(&mut self, events: &mut Events) -> Result<bool, DriverError> {
        let data_at = events.peek().map(|next| next.value.header().event_time);
        let movement_at = self
            .movements
            .front()
            .map(|(_, movement)| movement.effective_at());
        let venue_at = self.venue_next();
        // Timers alone do not keep a run going: some are periodic.
        let Some(next) = [data_at, movement_at, venue_at].into_iter().flatten().min() else {
            return Ok(false);
        };
        let now = self.clock.now();
        let timer_at = self
            .runner
            .node()
            .read(|state| state.get().views().kernel.get().timers.next_deadline())
            .filter(|at| *at > now);
        self.move_to(timer_at.map_or(next, |timer| timer.min(next)));
        // Due timers first.
        self.drain().await?;

        if let Some((source, input)) = self.venue_input()? {
            self.deliver(source, input).await?;
            self.operate().await?;
        } else if movement_at.is_some_and(|at| at <= self.clock.now())
            && let Some((source, movement)) = self.movements.pop_front()
        {
            self.deliver_accounting(source, movement.input()).await?;
            self.operate().await?;
        } else if data_at.is_some_and(|at| at <= self.clock.now())
            && let Some(observation) = events.next()
        {
            self.market(observation).await?;
        }
        Ok(true)
    }
}

fn venue(node: &NodeSetup, settings: &RunSettings) -> Result<(SimVenue, orders::Scope), SetupError> {
    let (scope, _) = node.book()?;
    let data = node.data()?;
    let markets = settings
        .instruments
        .iter()
        .map(|name| {
            let instrument = InstrumentId::new(name).setting("backtest.instruments")?;
            let revision = data
                .streams
                .iter()
                .find(|stream| stream.instrument == instrument)
                .map(|stream| stream.revision);
            let definition = node
                .definitions
                .iter()
                .filter(|definitions| Some(definitions.revision) == revision)
                .map(crate::RevisionSettings::revision)
                .next()
                .transpose()?;
            let spec = definition
                .as_ref()
                .and_then(|definition| definition.instruments.get(&instrument))
                .map(|instrument| instrument.spec)
                .ok_or("no stream and definition of this instrument")
                .setting("backtest.instruments")?;
            sim_venue::Market::new(instrument, spec, settings.participation).setting("backtest.participation")
        })
        .collect::<Result<Vec<_>, _>>()?;
    let config = sim_venue::Config::with_markets(scope, markets, settings.fee_schedule()?)
        .setting("backtest.instruments")?;
    Ok((SimVenue::new(config), scope))
}

/// The manifest a journal was created with.
pub(crate) async fn recorded_manifest<J: Journal>(
    journal: &mut J,
    limits: Limits,
) -> Result<RunManifest, ManifestError> {
    let mut stored = vec![0; limits.manifest_bytes()];
    let len = journal.manifest(&mut stored).await?;
    let document = stored.get(..len).ok_or(StoreError::Corrupt)?;
    Codec::new(limits)
        .decode_manifest(document)
        .map_err(ManifestError::Decode)
}

pub(crate) enum ManifestError {
    Store(StoreError),
    Decode(CodecError),
}

impl From<StoreError> for ManifestError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl From<ManifestError> for DriverError {
    fn from(error: ManifestError) -> Self {
        match error {
            ManifestError::Store(error) => Self::Store(error),
            ManifestError::Decode(error) => Self::ReadManifest(error),
        }
    }
}

/// Runs the recording through a new node and the simulated venue, writing the journal. Nothing
/// reads a real clock or a random source: the same run writes the same journal.
///
/// The run starts the node, reports the venue session connected and, at the first event after
/// which every reference is usable, reconciles the account and releases the start-up hold as
/// `operator`. It ends after the last event, once the venue has nothing left to report and no
/// order of it is working.
///
/// # Errors
/// A setup or recording that does not fit, refused before the first turn; an input of the
/// recording's accounting files that the book did not take, or adoptions left undelivered; or a
/// journal, runner or venue that failed.
pub async fn run<S, J>(backtest: Backtest<'_, S, J>) -> Result<Finished<J>, DriverError>
where
    S: Strategy,
    J: Journal + Deliveries,
{
    let (stream, manifest_id, limits) = (
        backtest.runtime.stream,
        backtest.runtime.manifest,
        backtest.runtime.limits,
    );
    let (mut driver, events) = compose(backtest).await?;
    driver.connect().await?;
    finish(driver, events, stream, manifest_id, limits).await
}

/// Takes a connected driver to the end of its events.
async fn finish<S, J>(
    mut driver: Driver<'_, S, J>,
    mut events: Events,
    stream: StreamId,
    manifest_id: ManifestId,
    limits: Limits,
) -> Result<Finished<J>, DriverError>
where
    S: Strategy,
    J: Journal + Deliveries,
{
    while driver.step(&mut events).await? {}
    if !driver.adoptions.is_empty() {
        let count = driver.adoptions.len();
        return Err(AccountingFilesError::AdoptionsUndelivered { count }.into());
    }
    let committed = driver.runner.release_mut().inner_mut();
    let (turns, not_applied) = (committed.turns, committed.not_applied);
    let state = state_of(driver.runner.node(), stream, manifest_id, limits)?;
    Ok(Finished {
        journal: driver.runner.into_journal(),
        turns,
        not_applied,
        state,
    })
}

/// The driver of a run before its first turn, and the events it has to deliver.
async fn compose<'a, S, J>(backtest: Backtest<'a, S, J>) -> Result<(Driver<'a, S, J>, Events), DriverError>
where
    S: Strategy,
    J: Journal + Deliveries,
{
    let Backtest {
        recording,
        node,
        settings,
        script,
        strategies,
        detectors,
        mut journal,
        runtime,
        strategy_id,
        build_id,
    } = backtest;
    let start = Timestamp::from_unix_nanos(settings.start);
    let events = observations(recording, &node.data()?.streams, start)?;
    let (venue, book) = venue(node, settings)?;
    let end = events.iter().map(|event| event.value.header().event_time).max();
    let accounting::Inputs { adoptions, movements } =
        accounting::read(recording, node, settings, start, end)?;
    let calendar = node.calendar.calendar()?;
    let (composed, chain) = node.compose(strategies, detectors)?;
    let manifest = node.manifest(runtime.stream, runtime.manifest, strategy_id, build_id);
    // Refused before the first turn: the journal records another setup than the one about to
    // write it.
    if recorded_manifest(&mut journal, runtime.limits).await? != manifest {
        return Err(DriverError::Manifest);
    }

    let clock = Time(Rc::new(RefCell::new(SimulatedClock::new(start))));
    let mut orders = SimOrders::new(venue, start);
    orders.script(script);
    let capacity = NonZeroUsize::new(composed.output_room()).unwrap_or(NonZeroUsize::MIN);
    let guard = chain.dispatch_guard();
    let sending = Dispatcher::try_new(Committed::default(), orders, guard, ORDERS, capacity)?;
    let runner = Runner::try_new(composed, chain, journal, clock.clone(), sending, runtime)?;
    let driver = Driver {
        runner,
        clock,
        next: Next(None),
        settings,
        book,
        adoptions,
        movements,
        calendar,
        ready: VecDeque::new(),
        reconciling: None,
        commands: 0,
    };
    Ok((driver, events.into_iter().peekable()))
}

#[cfg(test)]
mod tests;
