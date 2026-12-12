//! The production chain: the six engines of this workspace composed into one node.
//!
//! [`ProductionChain`] names their message and state types and [`Production`] is their
//! [`Engines`]. Build a node of it with [`Production::subscriptions`] and a controls
//! configuration that has issued its emitters
//! ([`controls_engine::Config::issue_emitters`]), and give the same bundle to
//! [`Production::try_new`]. Nothing here does I/O.

#![expect(
    clippy::result_large_err,
    reason = "boxing would allocate; a turn error is fixed-size"
)]

mod controls;
mod guard;
mod strategy;
mod trading;

use std::sync::Arc;
use std::time::Duration;

use cache::{Read, Write};
use clock::Timestamp;
use contracts::{ClientOrderId, CommandId};
use controls_engine::{Emitter, Emitters, Mandatory, Submitted};
use data_engine::{DataState, Freshness, Unusable};
use execution_engine::{Command, ExecutionState};
use ids::{StrategyTag, VenueId};
use market_data::SourceTag;
use orders::Execution;
use portfolio::Book;
use portfolio_engine::PortfolioState;
use risk_engine::{Excess, Mark, PassedOrder, Policies, RiskState, RuleId};
use strategy_engine::{AttributedPosition, Intent, PlacedOrder, Strategy, StrategyState};

use crate::{
    Books, BreachCause, Chain, Code, CommandData, ControlsEmitter, ControlsViews, Correlation, DataEmitter,
    DataViews, Durable, Engine, Engines, Event, ExecutionEmitter, ExecutionViews, FillViews, HoldRequest,
    LifecycleInput, OrderChange, Partitions, PortfolioEmitter, PortfolioViews, ReceivedInput, RiskEmitter,
    RiskViews, Scope, StateConfig, StrategyEmitter, StrategyViews, SubscriptionError, Subscriptions, Tag,
    TurnError, Verdict, Views, fill_code,
};

pub use guard::ProductionGuard;

/// The most books, one per venue and account, a production node holds.
pub const MAX_PRODUCTION_BOOKS: usize = 16;
// The release of the startup and fault holds needs execution's agreement of every book.
const _: () = assert!(MAX_PRODUCTION_BOOKS <= execution_engine::MAX_REPORT_AGREEMENTS);

/// The types of the production chain.
#[derive(Debug, Clone, Copy)]
pub struct ProductionChain;

/// What risk hands to controls: a proof, or a cancel, which needs none.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "a proof is passed by value: boxing it would allocate in the turn"
)]
pub enum Passed {
    Order(PassedOrder),
    Cancel {
        strategy: StrategyTag,
        client_order_id: ClientOrderId,
    },
}

/// What controls hands to execution.
#[derive(Debug)]
pub enum Cleared {
    /// Cleared to be placed, or waiting for its approval.
    Order(Submitted),
    Cancel {
        strategy: StrategyTag,
        client_order_id: ClientOrderId,
    },
}

impl Chain for ProductionChain {
    type Intent = Intent;
    type Passed = Passed;
    type Cleared = Cleared;
    type Command = Command;

    fn is_cancel(command: &Command) -> bool {
        command.is_cancel()
    }

    fn command_id(command: &Command) -> CommandId {
        command.command_id()
    }
}

impl Durable for ProductionChain {
    type CommandData = CommandData;

    fn command_data(command: &Command) -> CommandData {
        CommandData::from(command)
    }
}

impl Partitions for ProductionChain {
    type Data = DataState;
    type Strategy = StrategyState;
    type Risk = RiskState;
    type Controls = controls_engine::ControlsState;
    type Execution = ExecutionState;
    type Portfolio = PortfolioState;
}

/// A chain that could not be composed.
#[derive(Debug, thiserror::Error)]
pub enum ProductionError {
    #[error("a production node holds at most {MAX_PRODUCTION_BOOKS} books")]
    TooManyBooks,
    /// One session flag is kept, so a second venue's session could cover for a lost one.
    #[error("a production node trades at one venue")]
    TooManyVenues,
    #[error("the controls configuration has issued no emitters")]
    UnissuedControls,
    #[error("the emitter bundle has no emitter for the holds control, a risk rule or the strategy")]
    MissingEmitter,
    #[error("the register has no holds or approval control")]
    MissingControl,
    #[error("strategies must be given once each, in ascending tag order")]
    StrategyOrder,
    /// A strategy may trade the instrument on the account, and no rule of the node or of the
    /// account covers it.
    #[error("no node or account risk rule covers {instrument:?} for {account:?}")]
    NoBaselinePolicy {
        account: orders::Scope,
        instrument: ids::InstrumentId,
    },
    #[error("the memory for the configured capacities cannot be reserved")]
    Capacity,
}

/// Capacity reserved once and refilled, so that no turn allocates.
fn reserved<T>(capacity: usize) -> Result<Vec<T>, ProductionError> {
    let mut list = Vec::new();
    list.try_reserve_exact(capacity)
        .map_err(|_| ProductionError::Capacity)?;
    Ok(list)
}

/// The one venue `state` names, if it names one. A venue id that is not one is left to the node,
/// which refuses it.
fn only_venue(state: &StateConfig<ProductionChain>) -> Result<Option<VenueId>, ProductionError> {
    let listed = state.execution.venues.iter();
    let mut venues = state
        .portfolio
        .books
        .iter()
        .map(|book| book.venue)
        .chain(listed.filter_map(|entry| VenueId::new(&entry.venue).ok()));
    let first = venues.next();
    if venues.any(|venue| Some(venue) != first) {
        return Err(ProductionError::TooManyVenues);
    }
    Ok(first)
}

/// Every account and instrument a registration may trade needs a rule of the node or of the
/// account. Ids that are not ids are left to the node, which refuses them.
fn baseline_covered(
    policies: &Policies,
    strategy: &strategy_engine::Settings,
) -> Result<(), ProductionError> {
    for registration in &strategy.registrations {
        for account in &registration.accounts {
            let Ok(account) = orders::Scope::new(&account.venue, &account.account) else {
                continue;
            };
            let instruments = registration.instruments.iter();
            for instrument in instruments.filter_map(|id| ids::InstrumentId::new(id).ok()) {
                if !policies.has_baseline(account, &instrument) {
                    return Err(ProductionError::NoBaselinePolicy { account, instrument });
                }
            }
        }
    }
    Ok(())
}

/// The six engines as a node calls them. `S` is your strategy implementation; one type serves
/// every registration, so make it an enum to run more than one kind.
///
/// It holds no state of the node: only the configuration the engines read, the emitters of the
/// holds it places and buffers it refills in each call.
#[derive(Debug)]
pub struct Production<S> {
    policies: Arc<Policies>,
    strategies: Vec<(StrategyTag, S)>,
    /// The definitions the data engine was configured with, which risk prices against.
    revisions: Arc<[data_engine::Revision]>,
    calendar: Arc<timers::Calendar>,
    /// The holds control's emitter: engine faults, cash and overdue fees.
    holds: Emitter,
    /// The reference data control's emitter: the stale data hold, which its condition releases.
    data_holds: Emitter,
    rules: Vec<(RuleId, Emitter)>,
    strategy_holds: Emitter,
    approval_control: controls_engine::ControlId,
    audit_monitor: Option<SourceTag>,
    /// The venue of the books and of `execution.venues`, whose session is the node's.
    venue: Option<VenueId>,
    marks: Vec<Mark>,
    orders: Vec<PlacedOrder>,
    attribution: Vec<AttributedPosition>,
}

impl<S: Strategy> Production<S> {
    /// Compose the chain over `state`, whose controls configuration issued `emitters`. Risk
    /// enforces the rules that configuration was checked against, and `strategies` hold the
    /// implementation of each registration. With `audit_monitor`, the audit log is enabled:
    /// start its monitor under that source tag, which no other input may use. Trading then
    /// stays halted until the monitor's first healthy reading.
    ///
    /// # Errors
    /// See [`ProductionError`].
    pub fn try_new(
        state: &StateConfig<ProductionChain>,
        mut emitters: Emitters,
        strategies: Vec<(StrategyTag, S)>,
        audit_monitor: Option<SourceTag>,
    ) -> Result<Self, ProductionError> {
        if state.portfolio.books.len() > MAX_PRODUCTION_BOOKS {
            return Err(ProductionError::TooManyBooks);
        }
        if !strategies.is_sorted_by(|(left, _), (right, _)| left < right) {
            return Err(ProductionError::StrategyOrder);
        }
        // Without an identity the node's state could not tell another bundle's emitters apart.
        if !state.controls.is_issued() {
            return Err(ProductionError::UnissuedControls);
        }
        let policies = Arc::clone(state.controls.policies());
        baseline_covered(&policies, &state.strategy)?;
        let register = state.controls.register();
        let control = |mandatory| {
            register
                .mandatory(mandatory)
                .map(|control| control.id)
                .ok_or(ProductionError::MissingControl)
        };
        let holds = emitters
            .take_control(control(Mandatory::Holds)?)
            .ok_or(ProductionError::MissingEmitter)?;
        let data_holds = emitters
            .take_control(control(Mandatory::ReferenceData)?)
            .ok_or(ProductionError::MissingEmitter)?;
        let rules = policies
            .rule_ids()
            .map(|rule| {
                let emitter = emitters.take_rule(rule).ok_or(ProductionError::MissingEmitter)?;
                Ok((rule, emitter))
            })
            .collect::<Result<_, ProductionError>>()?;
        let instruments = state
            .data
            .revisions
            .iter()
            .map(|loaded| loaded.instruments.len())
            .sum();
        let venue = only_venue(state)?;
        Ok(Self {
            holds,
            data_holds,
            rules,
            strategy_holds: emitters.take_strategy().ok_or(ProductionError::MissingEmitter)?,
            approval_control: control(Mandatory::Approval)?,
            audit_monitor,
            venue,
            revisions: Arc::clone(&state.data.revisions),
            calendar: Arc::clone(&state.data.calendar),
            marks: reserved(instruments)?,
            orders: reserved(state.execution.capacity.orders)?,
            attribution: reserved(state.risk.positions.get())?,
            policies,
            strategies,
        })
    }

    /// The dispatch guard of this chain, for the runtime that sends its commands.
    #[must_use]
    pub fn dispatch_guard(&self) -> ProductionGuard {
        ProductionGuard::new(Arc::clone(&self.calendar), self.policies.version())
    }

    /// What each engine of the production chain receives. The turn's fixed order does the rest:
    /// data and accounting facts reach every engine before any intent they raise is judged.
    ///
    /// # Errors
    /// None for this fixed table.
    pub fn subscriptions() -> Result<Subscriptions, SubscriptionError> {
        use Engine::{Controls, Data, Execution, Portfolio, Risk, Strategy as Strategies};
        let table: [(Engine, &[Tag]); 6] = [
            (
                Data,
                &[
                    Tag::MarketInput,
                    Tag::TimerInput,
                    Tag::LifecycleInput,
                    Tag::TimerRearmedFact,
                ],
            ),
            (
                Strategies,
                &[
                    Tag::DataFact,
                    Tag::FeeFact,
                    Tag::MovementFact,
                    Tag::ConversionFact,
                    Tag::TimerInput,
                    Tag::TimerRearmedFact,
                ],
            ),
            (
                Risk,
                &[
                    Tag::ApprovalFact,
                    Tag::OrderFact,
                    Tag::PortfolioFact,
                    Tag::AdoptionFact,
                    Tag::UnplacedFact,
                ],
            ),
            (
                Controls,
                &[
                    Tag::OperatorInput,
                    Tag::ApprovalInput,
                    Tag::LifecycleInput,
                    Tag::TimerInput,
                    Tag::VenueInput,
                    Tag::DataFact,
                    Tag::PortfolioFact,
                    Tag::OrderFact,
                    Tag::RecheckFact,
                    Tag::UnplacedFact,
                    Tag::HoldFact,
                    Tag::ReconciliationFact,
                    Tag::BookReportFact,
                    Tag::TimerRearmedFact,
                ],
            ),
            (
                Execution,
                &[
                    Tag::OperatorInput,
                    Tag::VenueInput,
                    Tag::LifecycleInput,
                    Tag::ApprovalFact,
                    Tag::HoldFact,
                    Tag::CommandFact,
                ],
            ),
            (
                Portfolio,
                &[
                    Tag::AccountingInput,
                    Tag::TimerInput,
                    Tag::VenueInput,
                    Tag::QueryFact,
                    Tag::LifecycleInput,
                ],
            ),
        ];
        let mut subscriptions = Subscriptions::new();
        for (engine, tags) in table {
            for tag in tags {
                subscriptions.subscribe(*tag, engine)?;
            }
        }
        Ok(subscriptions)
    }

    /// The reference of every instrument at `now`, as data judges it.
    fn mark(&mut self, data: &DataState, now: Timestamp) {
        self.marks.clear();
        for (instrument, revision) in data.revisions() {
            let Some(spec) = definition(&self.revisions, revision, &instrument) else {
                continue;
            };
            let (reference, closed) = match data.reference(&instrument, now) {
                Ok(price) => (Some(price), false),
                Err(unusable) => (None, unusable == Unusable::NotFresh(Freshness::Closed)),
            };
            self.marks.push(Mark {
                instrument,
                currency: spec.settlement(),
                revision,
                reference,
                closed,
            });
        }
    }
}

fn definition(
    revisions: &[data_engine::Revision],
    revision: u32,
    instrument: &ids::InstrumentId,
) -> Option<instruments::InstrumentSpec> {
    revisions
        .iter()
        .find(|loaded| loaded.revision == revision)
        .and_then(|loaded| loaded.instruments.get(instrument))
        .map(|instrument| instrument.spec)
}

/// Every book in scope order, in storage on the stack. [`Production::try_new`] refused more.
fn with_books<R>(portfolio: &PortfolioState, decide: impl FnOnce(&[&Book]) -> R) -> R {
    let mut books = portfolio.books();
    let Some(first) = books.next() else {
        return decide(&[]);
    };
    let mut all = [first; MAX_PRODUCTION_BOOKS];
    let mut len = 1_usize;
    for (slot, book) in all.iter_mut().skip(1).zip(books) {
        *slot = book;
        len = len.saturating_add(1);
    }
    decide(all.get(..len).unwrap_or_default())
}

fn failed(code: Code) -> TurnError {
    TurnError {
        code,
        scope: Scope::Node,
        correlation: Correlation::default(),
    }
}

impl<S: Strategy> Engines<ProductionChain> for Production<S> {
    fn data(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        state: Write<'_, DataState>,
        _: DataViews<'_, ProductionChain>,
        out: DataEmitter<'_, ProductionChain>,
    ) -> Result<(), TurnError> {
        trading::data(received, event, state, out)
    }

    fn strategy(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        state: Write<'_, StrategyState>,
        views: StrategyViews<'_, ProductionChain>,
        out: StrategyEmitter<'_, ProductionChain>,
    ) -> Result<(), TurnError> {
        self.run_strategies(received, event, state, &views, out)
    }

    fn disposition(
        &mut self,
        received: &ReceivedInput,
        change: &OrderChange,
        state: Write<'_, StrategyState>,
        views: StrategyViews<'_, ProductionChain>,
        out: StrategyEmitter<'_, ProductionChain>,
    ) -> Result<(), TurnError> {
        strategy::disposition(received, change, state, &views, out)
    }

    fn continuation(&self, views: Views<'_, ProductionChain>) -> Option<LifecycleInput> {
        trading::continuation(views.execution.get(), views.portfolio.get())
    }

    fn breaches(
        &mut self,
        received: &ReceivedInput,
        cause: BreachCause,
        state: Read<'_, RiskState>,
        views: RiskViews<'_, ProductionChain>,
        mut out: RiskEmitter<'_, ProductionChain>,
    ) -> Result<(), TurnError> {
        self.mark(views.data.get(), received.now);
        let mut full = false;
        with_books(views.portfolio.get(), |books| {
            state
                .get()
                .breaches(&self.policies, &self.marks, books, |excess: Excess| {
                    full |= out.excess(cause, excess, views.controls.get()).is_err();
                })
        })
        .map_err(|error| failed(trading::risk_code(error)))?;
        if full {
            return Err(failed(Code::CapacityReached));
        }
        Ok(())
    }

    fn risk(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        state: Write<'_, RiskState>,
        views: RiskViews<'_, ProductionChain>,
        out: RiskEmitter<'_, ProductionChain>,
    ) -> Result<(), TurnError> {
        self.follow_orders(received, event, state, &views, out)
    }

    fn check(
        &mut self,
        received: &ReceivedInput,
        intent: Intent,
        state: Write<'_, RiskState>,
        views: RiskViews<'_, ProductionChain>,
        out: RiskEmitter<'_, ProductionChain>,
    ) -> Result<(), TurnError> {
        self.admit(received, intent, state, &views, out)
    }

    fn controls(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        state: Write<'_, controls_engine::ControlsState>,
        views: ControlsViews<'_, ProductionChain>,
        out: ControlsEmitter<'_, ProductionChain>,
    ) -> Result<(), TurnError> {
        self.supervise(received, event, state, &views, out)
    }

    fn clear(
        &mut self,
        received: &ReceivedInput,
        order: Passed,
        state: Write<'_, controls_engine::ControlsState>,
        views: ControlsViews<'_, ProductionChain>,
        out: ControlsEmitter<'_, ProductionChain>,
    ) -> Result<(), TurnError> {
        self.clearance(received, order, state, &views, out)
    }

    fn apply_hold(
        &mut self,
        received: &ReceivedInput,
        request: HoldRequest,
        state: Write<'_, controls_engine::ControlsState>,
        _: ControlsViews<'_, ProductionChain>,
        out: ControlsEmitter<'_, ProductionChain>,
    ) -> Result<(), TurnError> {
        self.hold(received, &request, state, out)
    }

    fn preventative(
        &mut self,
        received: &ReceivedInput,
        mut state: Write<'_, controls_engine::ControlsState>,
        views: ControlsViews<'_, ProductionChain>,
        mut out: ControlsEmitter<'_, ProductionChain>,
    ) -> Result<(), TurnError> {
        state
            .get_mut()
            .arm_detectors(views.data.get(), received.now, &mut out)
            .map_err(controls::watch_failure)
    }

    fn permit(
        &mut self,
        received: &ReceivedInput,
        command: &Command,
        state: Read<'_, controls_engine::ControlsState>,
        views: ControlsViews<'_, ProductionChain>,
        out: ControlsEmitter<'_, ProductionChain>,
    ) -> Result<Verdict, TurnError> {
        self.final_barrier(received, command, state, &views, out)
    }

    fn place(
        &mut self,
        received: &ReceivedInput,
        order: Cleared,
        state: Write<'_, ExecutionState>,
        views: ExecutionViews<'_, ProductionChain>,
        out: ExecutionEmitter<'_, ProductionChain>,
    ) -> Result<(), TurnError> {
        trading::place(received, order, state, views.portfolio.get(), out)
    }

    fn execution(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        state: Write<'_, ExecutionState>,
        views: ExecutionViews<'_, ProductionChain>,
        out: ExecutionEmitter<'_, ProductionChain>,
    ) -> Result<(), TurnError> {
        trading::execution(received, event, state, views.controls.get(), out)
    }

    fn fill(
        &mut self,
        received: &ReceivedInput,
        execution: &Execution,
        mut state: Write<'_, ExecutionState>,
        books: Books<'_, PortfolioState>,
        _: FillViews<'_, ProductionChain>,
        mut out: ExecutionEmitter<'_, ProductionChain>,
    ) -> Result<(), TurnError> {
        state
            .get_mut()
            .fill(execution, received.now, books, &mut out)
            .map_err(|error| failed(fill_code(&error)))
    }

    fn portfolio(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        state: Write<'_, PortfolioState>,
        views: PortfolioViews<'_, ProductionChain>,
        out: PortfolioEmitter<'_, ProductionChain>,
    ) -> Result<(), TurnError> {
        trading::portfolio(received, event, state, &views, &self.revisions, out)
    }
}

/// How long a command may live, as execution declares it.
fn command_ttl(views: &ControlsViews<'_, ProductionChain>) -> Duration {
    views.execution.get().command_ttl()
}
