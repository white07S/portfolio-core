//! The production chain in whole turns: the six real engines with fake ports.

#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::result_large_err,
    reason = "tests fail by panicking and use small invented numbers"
)]

mod chain;
mod connector;
#[path = "../../node-runtime/tests/harness/mod.rs"]
mod harness;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use cache::State as _;
use cache::{Read, Write};
use chain::common::{self, APPROVER, DESK, ELSEWHERE, HALTER, OPERATOR, RELEASER, account, instrument};
use chain::market::{CONTINUOUS, ns};
use chain::{
    GRACE_MS, MONITOR, Setup, compose, controls_config, controls_config_with, data, ms, policy, risk_config,
    state_config, usd,
};
use connector::Connector;
use contracts::{ClientOrderId, CommandId, EvidenceId, ExecutionId, OrderSide};
use controls_engine::{
    ApprovalStatus, ControlsState, DecisionCode, Emitters, PlaceError, Reason as HoldReason, ReleaseRule,
    Restriction, TradingState,
};
use data_engine::DataState;
use execution_engine::{Command, ExecutionState, SendState};
use ids::SessionId;
use journal::{Codec, Disposition, Limits, ManifestId, RecordSeq, StreamId, TurnId};
use market_data::SourceTag;
use money::{Price, Quantity};
use node::{
    AUDIT_LOG_VENUE, AccountingInput, Approval, ApprovalFact, Books, BreachCause, Cleared, Code, CommandData,
    Completeness, ControlsEmitter, ControlsViews, DataEmitter, DataViews, DispatchGuard as _, Eligibility,
    Engine, Engines, Event, ExecutionEmitter, ExecutionViews, Fact, FillViews, HoldRequest, Input,
    LifecycleInput, MarketData, Node, OperatorCommand, OperatorInput, OperatorRefusal, OrderChange,
    OutputData, Passed, Persist, PortfolioEmitter, PortfolioViews, PrincipalTag, Production, ProductionChain,
    ProductionError, ProductionGuard, Reason, ReceivedInput, ReconciliationResult, ReconciliationRow,
    RequiredRole, RiskEmitter, RiskViews, Scope, Selection, StateConfig, StrategyEmitter, StrategyViews,
    TurnError, VenueFact, Verdict, Views, decode_snapshot,
};
use orders::{Execution, Fill, OrderEvent, Status};
use portfolio::{AdoptedLot, Adoption, Balance, ExecutionFee, ReportedPosition};
use portfolio_engine::{Classification, ForeignClass, PortfolioState};
use risk_engine::{
    Check, NewReservation, Policies, RiskScope, RiskState, RuleId, RuleRefusal, SavedReservation,
};
use rust_decimal::Decimal;
use strategy_engine::{
    Context, Emitter as Out, Intent, OrderFact, Proposal, Strategy, StrategyFault, StrategyState,
};
use timers::{Calendar, Interval, Listing, PhaseIntervals, SessionIntervals, TimerFired, TimerId};

type Outputs = Vec<OutputData<CommandData>>;

fn other_account() -> orders::Scope {
    orders::Scope::new("V1", "A2").unwrap()
}

/// The order the strategy proposes at its next observation.
#[derive(Debug, Clone, Copy)]
struct Wish {
    id: &'static str,
    quantity: i64,
    /// In nanoseconds.
    deadline: i64,
}

#[derive(Debug, Default)]
struct Script {
    next: Option<Wish>,
    /// Ask for a halt of itself in the same callback as the next order.
    halt: bool,
    /// The order facts the strategy was told.
    told: Vec<OrderFact>,
    /// The attributed position it read at its last observation.
    attributed: Option<Decimal>,
    /// ACME lots read from the permitted account at the last observation.
    lots: Vec<(Decimal, Price, Option<clock::Timestamp>)>,
    /// Whether each bar it was handed was current, in order.
    bars_seen: Vec<data_engine::Freshness>,
    /// The close time of every bar it was handed, in order: the window of a strategy that keeps
    /// every admitted bar.
    window: Vec<i64>,
    /// The window as it stood at each current bar, which is when such a strategy decides.
    decided: Vec<Vec<i64>>,
}

#[derive(Debug, Clone, Default)]
struct Scripted(Rc<RefCell<Script>>);

impl Strategy for Scripted {
    fn on_event<O: strategy_engine::Output>(
        &self,
        context: &Context<'_>,
        _: &mut [u8],
        out: &mut Out<'_, O>,
    ) -> Result<(), StrategyFault> {
        let mut script = self.0.borrow_mut();
        match context.event {
            strategy_engine::Event::Observation(admitted) => {
                if matches!(admitted.observation.value, data_engine::Value::Bar(..)) {
                    script.bars_seen.push(admitted.freshness);
                    let closed = admitted.observation.value.header().event_time.unix_nanos();
                    script.window.push(closed);
                    if admitted.freshness == data_engine::Freshness::Current {
                        let window = script.window.clone();
                        script.decided.push(window);
                    }
                }
                script.attributed = context.attribution.positions().map(|held| held.quantity).next();
                script.lots.clear();
                if let Some(position) = context
                    .accounts
                    .book(&account())
                    .and_then(|book| book.position(&instrument("ACME")))
                {
                    script.lots.extend(position.lots());
                }
            }
            strategy_engine::Event::Order(fact) => script.told.push(fact),
            strategy_engine::Event::Timer { .. }
            | strategy_engine::Event::Fee { .. }
            | strategy_engine::Event::Movement(_)
            | strategy_engine::Event::Conversion(_) => return Ok(()),
        }
        if let Some(wish) = script.next.take() {
            let side = if wish.quantity < 0 {
                OrderSide::Sell
            } else {
                OrderSide::Buy
            };
            out.place(Proposal {
                client_order_id: ClientOrderId::new(wish.id).unwrap(),
                account: account(),
                instrument: instrument("ACME"),
                side,
                quantity: Quantity::from_decimal(Decimal::from(wish.quantity.abs())).unwrap(),
                limit: Price::from_decimal(Decimal::from(10)).unwrap(),
                phase: CONTINUOUS,
                deadline: ns(wish.deadline),
            })?;
            if std::mem::take(&mut script.halt) {
                out.request_hold(strategy_engine::Hold::Halt)?;
            }
        }

        Ok(())
    }
}

/// Where one turn is made to fail, before the real engine is called or after it has done its work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fail {
    Sweep,
    Data,
    Strategy,
    Controls,
    Fill,
    /// After the other engines have done their work.
    Execution,
    Breaches,
    Permit,
}

/// The production chain, able to fail one turn.
struct Chain {
    chain: Production<Scripted>,
    fail: Option<Fail>,
}

impl Chain {
    fn fails(&mut self, at: Fail) -> Result<(), TurnError> {
        if self.fail != Some(at) {
            return Ok(());
        }
        self.fail = None;
        Err(TurnError {
            code: Code::CapacityReached,
            scope: Scope::Node,
            correlation: node::Correlation::default(),
        })
    }
}

#[rustfmt::skip]
impl Engines<ProductionChain> for Chain {
    fn data(&mut self, a: &ReceivedInput, b: Event<'_>, c: Write<'_, DataState>,
        d: DataViews<'_, ProductionChain>, e: DataEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.fails(Fail::Data)?;
        self.chain.data(a, b, c, d, e)
    }
    fn strategy(&mut self, a: &ReceivedInput, b: Event<'_>, c: Write<'_, StrategyState>,
        d: StrategyViews<'_, ProductionChain>, e: StrategyEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.fails(Fail::Strategy)?;
        self.chain.strategy(a, b, c, d, e)
    }
    fn disposition(&mut self, a: &ReceivedInput, b: &OrderChange, c: Write<'_, StrategyState>,
        d: StrategyViews<'_, ProductionChain>, e: StrategyEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.disposition(a, b, c, d, e)
    }
    fn continuation(&self, a: Views<'_, ProductionChain>) -> Option<LifecycleInput> {
        self.chain.continuation(a)
    }
    fn breaches(&mut self, a: &ReceivedInput, b: BreachCause, c: Read<'_, RiskState>,
        d: RiskViews<'_, ProductionChain>, e: RiskEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.breaches(a, b, c, d, e)?;
        self.fails(Fail::Breaches)
    }
    fn risk(&mut self, a: &ReceivedInput, b: Event<'_>, c: Write<'_, RiskState>,
        d: RiskViews<'_, ProductionChain>, e: RiskEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.risk(a, b, c, d, e)
    }
    fn check(&mut self, a: &ReceivedInput, b: Intent, c: Write<'_, RiskState>,
        d: RiskViews<'_, ProductionChain>, e: RiskEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.check(a, b, c, d, e)
    }
    fn controls(&mut self, a: &ReceivedInput, b: Event<'_>, c: Write<'_, ControlsState>,
        d: ControlsViews<'_, ProductionChain>, e: ControlsEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.fails(Fail::Controls)?;
        self.chain.controls(a, b, c, d, e)
    }
    fn clear(&mut self, a: &ReceivedInput, b: Passed, c: Write<'_, ControlsState>,
        d: ControlsViews<'_, ProductionChain>, e: ControlsEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.clear(a, b, c, d, e)
    }
    fn apply_hold(&mut self, a: &ReceivedInput, b: HoldRequest, c: Write<'_, ControlsState>,
        d: ControlsViews<'_, ProductionChain>, e: ControlsEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.apply_hold(a, b, c, d, e)
    }
    fn preventative(&mut self, a: &ReceivedInput, c: Write<'_, ControlsState>,
        d: ControlsViews<'_, ProductionChain>, e: ControlsEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.preventative(a, c, d, e)
    }
    fn permit(&mut self, a: &ReceivedInput, b: &Command, c: Read<'_, ControlsState>,
        d: ControlsViews<'_, ProductionChain>, e: ControlsEmitter<'_, ProductionChain>) -> Result<Verdict, TurnError> {
        let verdict = self.chain.permit(a, b, c, d, e)?;
        self.fails(Fail::Permit)?;
        Ok(verdict)
    }
    fn place(&mut self, a: &ReceivedInput, b: Cleared, c: Write<'_, ExecutionState>,
        d: ExecutionViews<'_, ProductionChain>, e: ExecutionEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.place(a, b, c, d, e)
    }
    fn execution(&mut self, a: &ReceivedInput, b: Event<'_>, c: Write<'_, ExecutionState>,
        d: ExecutionViews<'_, ProductionChain>, e: ExecutionEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        if matches!(b, Event::Input(Input::Lifecycle(LifecycleInput::SweepContinue))) {
            self.fails(Fail::Sweep)?;
        }
        self.chain.execution(a, b, c, d, e)?;
        self.fails(Fail::Execution)
    }
    fn fill(&mut self, a: &ReceivedInput, b: &Execution, c: Write<'_, ExecutionState>,
        d: Books<'_, PortfolioState>, e: FillViews<'_, ProductionChain>,
        f: ExecutionEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.fails(Fail::Fill)?;
        self.chain.fill(a, b, c, d, e, f)
    }
    fn portfolio(&mut self, a: &ReceivedInput, b: Event<'_>, c: Write<'_, PortfolioState>,
        d: PortfolioViews<'_, ProductionChain>, e: PortfolioEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.portfolio(a, b, c, d, e)
    }
}

/// A node and its chain with the scripted strategy, able to fail one turn.
fn build(setup: Setup, bundle: Option<Emitters>) -> (Node<ProductionChain>, Chain, Scripted) {
    let scripted = Scripted::default();
    scripted.0.borrow_mut().told.reserve(64);
    scripted
        .0
        .borrow_mut()
        .lots
        .reserve(setup.lots_per_position.unwrap_or(4));
    let (node, chain) = compose(setup, bundle, scripted.clone());
    let chain = Chain { chain, fail: None };
    (node, chain, scripted)
}

/// An admitted input: when, from where, what, the order the strategy then wished for and where
/// its turn was made to fail.
type Logged = (i64, SourceTag, Input, Option<Wish>, Option<Fail>);

struct Run {
    setup: Setup,
    node: Node<ProductionChain>,
    chain: Chain,
    script: Scripted,
    turns: u64,
    quotes: u64,
    reports: u32,
    /// Each operator command of a run has an id of its own, as a signer gives them.
    commands: u32,
    /// What a restart replays: each input with the order its strategy then wished for and
    /// where its turn was made to fail.
    log: Vec<Logged>,
    /// What each turn of `log` put out, in the same order.
    emitted: Vec<Outputs>,
}

impl Run {
    fn new(setup: Setup) -> Self {
        let (node, chain, script) = build(setup, None);
        Self {
            setup,
            node,
            chain,
            script,
            turns: 0,
            quotes: 0,
            reports: 0,
            commands: 0,
            log: Vec::new(),
            emitted: Vec::new(),
        }
    }

    /// A started, reconciled and activated node.
    fn active() -> Self {
        Self::activated(Setup::default())
    }

    fn activated(setup: Setup) -> Self {
        let mut run = Self::new(setup);
        run.start(100);
        run.activate(110);
        assert_eq!(run.trading(), TradingState::Active);
        run
    }

    /// `Start`, a connected venue and a first quote.
    fn start(&mut self, now: i64) {
        self.step(now, Input::Lifecycle(LifecycleInput::Start));
        self.session(now);
        self.quote(now);
    }

    /// Both accounts reconciled, then the operator's release.
    fn activate(&mut self, now: i64) -> Outputs {
        self.report(account(), 0, 1_000, now);
        self.finish_report(account(), now);
        self.report(other_account(), 0, 1_000, now + 1);
        self.finish_report(other_account(), now + 1);
        self.release_startup(now + 2)
    }

    fn release_startup(&mut self, now: i64) -> Outputs {
        self.release(Engine::Kernel, Scope::Node, Reason::Startup, now)
    }

    /// The operator releases the fault hold of a turn failed by [`Fail`].
    fn release_fault(&mut self, now: i64) -> Outputs {
        let reason = Reason::Fault(Code::CapacityReached);
        self.release(Engine::Kernel, Scope::Node, reason, now)
    }

    /// One turn made to fail at `at`.
    fn fail(&mut self, at: Fail, now: i64, input: Input) -> Outputs {
        self.chain.fail = Some(at);
        let wish = self.script.0.borrow().next;
        self.log
            .push((now, SourceTag::new(1), input.clone(), wish, Some(at)));
        let (outputs, disposition) = self.apply(SourceTag::new(1), now, input);
        assert_eq!(disposition, Disposition::NotApplied, "{outputs:?}");
        self.emitted.push(outputs.clone());
        assert_eq!(self.chain.fail, None, "the turn never reached {at:?}");
        outputs
    }

    fn quote_input(&mut self, now: i64) -> Input {
        self.quotes += 1;
        let quote = data::quote(self.quotes, now * 1_000_000, "10", "10");
        Input::Market(MarketData::Observation(quote))
    }

    fn session(&mut self, now: i64) -> Outputs {
        let venue = ids::VenueId::new("V1").unwrap();
        self.step(
            now,
            Input::Venue(VenueFact::SessionStatus {
                venue,
                connected: true,
            }),
        )
    }

    fn audit(&mut self, healthy: bool, now: i64) -> Outputs {
        let venue = ids::VenueId::new(AUDIT_LOG_VENUE).unwrap();
        self.step_from(
            MONITOR,
            now,
            Input::Venue(VenueFact::SessionStatus {
                venue,
                connected: healthy,
            }),
        )
    }

    fn step(&mut self, now: i64, input: Input) -> Outputs {
        self.step_from(SourceTag::new(1), now, input)
    }

    fn step_from(&mut self, source: SourceTag, now: i64, input: Input) -> Outputs {
        let wish = self.script.0.borrow().next;
        self.log.push((now, source, input.clone(), wish, None));
        let (outputs, disposition) = self.apply(source, now, input);
        assert_eq!(disposition, Disposition::Applied, "{outputs:?}");
        self.emitted.push(outputs.clone());
        outputs
    }

    fn apply(&mut self, source: SourceTag, now: i64, input: Input) -> (Outputs, Disposition) {
        self.turns += 1;
        let received = ReceivedInput {
            turn: TurnId::new(RecordSeq::BEFORE_FIRST.checked_add(self.turns * 100).unwrap()).unwrap(),
            now: ms(now),
            source,
            source_key: None,
            input,
        };
        let candidate = self.node.step(&received, &mut self.chain);
        let disposition = candidate.disposition();
        let outputs: Outputs = candidate
            .outputs()
            .iter()
            .map(|envelope| OutputData::from_output(envelope.output(), CommandData::from))
            .collect();
        candidate.commit();
        // Every output has a journal form that reads back.
        for output in &outputs {
            let text = serde_json::to_string(output).unwrap();
            let read: OutputData<CommandData> = serde_json::from_str(&text).unwrap();
            assert_eq!(&read, output);
        }
        (outputs, disposition)
    }

    /// A new process that replays everything this one admitted.
    fn restart(&self) -> Self {
        let mut next = Self::new(self.setup);
        for (now, source, input, wish, fail) in &self.log {
            next.script.0.borrow_mut().next = *wish;
            next.chain.fail = *fail;
            let (outputs, _) = next.apply(*source, *now, input.clone());
            next.emitted.push(outputs);
        }
        next.quotes = self.quotes;
        next.reports = self.reports;
        next.commands = self.commands;
        next.log = self.log.clone();
        next
    }

    fn quote_at(&mut self, price: &str, now: i64) -> Outputs {
        self.quotes += 1;
        let quote = data::quote(self.quotes, now * 1_000_000, price, price);
        self.step(now, Input::Market(MarketData::Observation(quote)))
    }

    fn quote(&mut self, now: i64) -> Outputs {
        self.quote_at("10", now)
    }

    fn propose(&mut self, id: &'static str, quantity: i64, now: i64) -> Outputs {
        self.propose_by(id, quantity, 9_000_000_000, now)
    }

    fn propose_by(&mut self, id: &'static str, quantity: i64, deadline: i64, now: i64) -> Outputs {
        self.script.0.borrow_mut().next = Some(Wish {
            id,
            quantity,
            deadline,
        });
        self.quote(now)
    }

    fn operator(&mut self, command: OperatorCommand, now: i64) -> Outputs {
        self.commands += 1;
        let id = format!("op-{}", self.commands);
        self.command(&id, now + 50, command, now)
    }

    /// The operator's command `id`, valid until `expires_ms`.
    fn command(&mut self, id: &str, expires_ms: i64, command: OperatorCommand, now: i64) -> Outputs {
        let input = OperatorInput {
            command_id: CommandId::new(id).unwrap(),
            principal: OPERATOR,
            expires_at: ms(expires_ms),
            command,
        };
        self.step(now, Input::Operator(input))
    }

    fn release(&mut self, source: Engine, scope: Scope, reason: Reason, now: i64) -> Outputs {
        let command = OperatorCommand::ReleaseHold {
            source,
            scope,
            reason,
        };
        self.operator(command, now)
    }

    fn answer(&mut self, request: ApprovalFact, approved: bool, now: i64) -> Outputs {
        let approval = Approval {
            request_id: request.request_id,
            approved,
            scope: request.scope,
            principal: APPROVER,
            expires_at: ms(now + 500),
        };
        self.step(now, Input::Approval(approval))
    }

    /// Acknowledge nothing: fill the whole of `order` at 10.
    fn fill(&mut self, order: &str, execution: &str, quantity: i64, now: i64) -> Outputs {
        let execution = filled(order, execution, quantity, now);
        self.step(now, Input::Venue(VenueFact::Execution(execution)))
    }

    /// Fill the whole of a sell `order` at 10.
    fn fill_sell(&mut self, order: &str, execution: &str, quantity: i64, now: i64) -> Outputs {
        let execution = filled_of(order, execution, quantity, now);
        self.step(now, Input::Venue(VenueFact::Execution(execution)))
    }

    /// The signed position risk attributes to the strategy in ACME.
    fn attributed_in_risk(&self) -> Decimal {
        self.node.read(|state| {
            let risk = state.get().views().risk;
            risk.get()
                .position(common::ME, &instrument("ACME"))
                .map_or(Decimal::ZERO, |held| {
                    held.bought.to_decimal() - held.sold.to_decimal()
                })
        })
    }

    /// How many positions risk attributes to a strategy.
    fn attributed_positions(&self) -> usize {
        self.node
            .read(|state| state.get().views().risk.get().positions().len())
    }

    /// A report of `account`'s cash and position, asked for, observed and ended at `now`.
    fn report(&mut self, scope: orders::Scope, position: i64, cash: i64, now: i64) -> Outputs {
        self.report_of(scope, position, cash, &[], now, Completeness::ALL, now)
    }

    #[allow(clippy::too_many_arguments, reason = "one report, spelled out")]
    fn report_of(
        &mut self,
        scope: orders::Scope,
        position: i64,
        cash: i64,
        executions: &[Execution],
        cutoff: i64,
        complete: Completeness,
        now: i64,
    ) -> Outputs {
        let (request_id, mut outputs) = self.ask_report(scope, now);
        outputs.extend(self.answer_report(
            request_id, scope, position, cash, executions, cutoff, complete, now,
        ));
        outputs
    }

    /// The operator asks for a report of `scope`.
    fn ask_report(&mut self, scope: orders::Scope, now: i64) -> (CommandId, Outputs) {
        self.reports += 1;
        let request_id = CommandId::new(format!("report-{}", self.reports)).unwrap();
        let asked = OperatorInput {
            command_id: request_id,
            principal: OPERATOR,
            expires_at: ms(now + 50),
            command: OperatorCommand::Reconcile { scope },
        };
        (request_id, self.step(now, Input::Operator(asked)))
    }

    /// A report of `scope` that the shipped query client reads from `connector` and answers at
    /// `now`.
    fn report_from(&mut self, connector: &Connector, scope: orders::Scope, now: i64) -> Outputs {
        let (_, mut outputs) = self.ask_report(scope, now);
        let query = facts(&outputs)
            .find_map(|fact| {
                if let Fact::VenueQuery(query) = fact {
                    Some(*query)
                } else {
                    None
                }
            })
            .expect("the node asks the venue");
        for fact in connector.answer(query, ms(now)) {
            outputs.extend(self.step(now, Input::Venue(fact)));
        }
        self.finish_report(scope, now);
        outputs
    }

    /// The venue's rows and end marker of the report `request_id`.
    #[allow(clippy::too_many_arguments, reason = "one report, spelled out")]
    fn answer_report(
        &mut self,
        request_id: CommandId,
        scope: orders::Scope,
        position: i64,
        cash: i64,
        executions: &[Execution],
        cutoff: i64,
        complete: Completeness,
        now: i64,
    ) -> Outputs {
        let held = (position != 0).then(|| {
            ReconciliationRow::Position(ReportedPosition {
                instrument: instrument("ACME"),
                quantity: Decimal::from(position),
                currency: usd(),
            })
        });
        let rows: Vec<ReconciliationRow> = held
            .into_iter()
            .chain([ReconciliationRow::Cash(Balance::new(Decimal::from(cash), usd()))])
            .chain(executions.iter().cloned().map(ReconciliationRow::Execution))
            .collect();
        self.answer_rows(request_id, scope, rows, cutoff, complete, now)
    }

    /// These rows and the end marker of the report `request_id`.
    fn answer_rows(
        &mut self,
        request_id: CommandId,
        scope: orders::Scope,
        rows: Vec<ReconciliationRow>,
        cutoff: i64,
        complete: Completeness,
        now: i64,
    ) -> Outputs {
        let mut outputs = Outputs::new();
        let count = rows.len() as u64;
        for row in rows {
            let fact = VenueFact::ReconciliationRow {
                request_id,
                scope,
                row,
            };
            outputs.extend(self.step(now, Input::Venue(fact)));
        }
        let end = VenueFact::ReconciliationEnd {
            request_id,
            scope,
            rows: count,
            cutoff: ms(cutoff),
            complete,
        };
        outputs.extend(self.step(now, Input::Venue(end)));
        outputs
    }

    /// A report of the first account that lists these orders as the node holds them, and its
    /// opening cash.
    fn report_listing(&mut self, orders: &[&str], now: i64) -> CommandId {
        self.listing(orders, now).0
    }

    /// [`Self::report_listing`] with the outputs of its turns.
    fn listing(&mut self, orders: &[&str], now: i64) -> (CommandId, Outputs) {
        let mut rows: Vec<ReconciliationRow> = orders.iter().map(|id| self.order_row(id)).collect();
        rows.push(ReconciliationRow::Cash(Balance::new(Decimal::from(1_000), usd())));
        let (request_id, mut outputs) = self.ask_report(account(), now);
        outputs.extend(self.answer_rows(request_id, account(), rows, now, Completeness::ALL, now));
        (request_id, outputs)
    }

    fn order_row(&self, id: &str) -> ReconciliationRow {
        let client_order_id = ClientOrderId::new(id).unwrap();
        self.node.read(|state| {
            let execution = state.get().views().execution;
            let order = execution.get().order(&client_order_id).unwrap().order();
            ReconciliationRow::Order {
                client_order_id,
                venue_order_id: ids::VenueOrderId::new(id).unwrap(),
                quantity: order.quantity(),
                filled: order.filled(),
                phase: order.phase(),
            }
        })
    }

    fn books_comparing(&self, scope: orders::Scope) -> bool {
        self.node.read(|state| {
            let portfolio = state.get().views().portfolio;
            let report = portfolio.get().report(&scope);
            report.is_some_and(|report| report.view.is_some())
        })
    }

    /// Takes the turns the latest report asked for, one of `scope`, has left to compare.
    fn finish_report(&mut self, scope: orders::Scope, now: i64) {
        let request_id = CommandId::new(format!("report-{}", self.reports)).unwrap();
        while self.comparing() || self.books_comparing(scope) {
            let next = LifecycleInput::ReportContinue { request_id, scope };
            self.step(now, Input::Lifecycle(next));
        }
    }

    fn comparing(&self) -> bool {
        self.node.read(|state| {
            let execution = state.get().views().execution;
            execution.get().report().is_some()
        })
    }

    /// A running node with the working orders `a` and `b`.
    fn working(setup: Setup) -> Self {
        let mut run = Self::activated(setup);
        for (id, now) in [("a", 200), ("b", 210)] {
            run.propose(id, 1, now);
            run.venue_order(id, OrderEvent::Acknowledged, now + 1);
        }
        run
    }

    /// Fire the next timer due by `now`, on time.
    fn fire(&mut self, now: i64) -> Outputs {
        let Selection::Timer(fired) = self.node.select(ms(now), false) else {
            panic!("a timer is due")
        };
        let due = (fired.scheduled_at.unix_nanos() + 999_999) / 1_000_000;
        self.step(due, Input::Timer(fired))
    }

    fn trading(&self) -> TradingState {
        self.node
            .read(|state| state.get().views().controls.get().state_at(RiskScope::Node))
    }

    fn account_trading(&self) -> TradingState {
        self.node.read(|state| {
            let controls = state.get().views().controls;
            controls.get().state_at(RiskScope::Account(account()))
        })
    }

    fn holds(&self) -> Vec<HoldReason> {
        self.node.read(|state| {
            let controls = state.get().views().controls;
            controls.get().holds().map(|hold| hold.key.reason()).collect()
        })
    }

    fn status(&self, id: &str) -> Option<Status> {
        let id = ClientOrderId::new(id).unwrap();
        self.node.read(|state| {
            let execution = state.get().views().execution;
            execution.get().order(&id).map(|tracked| tracked.order().status())
        })
    }

    fn reserved(&self) -> Vec<String> {
        self.node.read(|state| {
            let risk = state.get().views().risk;
            risk.get()
                .reservations()
                .map(|held| held.order().to_string())
                .collect()
        })
    }
}

fn filled(order: &str, execution: &str, quantity: i64, at: i64) -> Execution {
    Execution {
        side: OrderSide::Buy,
        ..filled_of(order, execution, quantity, at)
    }
}

fn filled_of(order: &str, execution: &str, quantity: i64, at: i64) -> Execution {
    Execution {
        scope: account(),
        instrument: instrument("ACME"),
        client_order_id: ClientOrderId::new(order).unwrap(),
        side: OrderSide::Sell,
        fill: Fill {
            execution_id: ExecutionId::new(execution).unwrap(),
            quantity: Quantity::from_decimal(Decimal::from(quantity)).unwrap(),
            price: Price::from_decimal(Decimal::from(10)).unwrap(),
            executed_at: ms(at),
        },
        currency: usd(),
    }
}

fn commands(outputs: &Outputs) -> Vec<&CommandData> {
    outputs
        .iter()
        .filter_map(|output| match output {
            OutputData::Command(command) => Some(command),
            OutputData::Fact(_)
            | OutputData::Notice(_)
            | OutputData::StrategyRecord(_)
            | OutputData::HoldRequest(_) => None,
        })
        .collect()
}

fn facts(outputs: &Outputs) -> impl Iterator<Item = &Fact> {
    outputs.iter().filter_map(|output| match output {
        OutputData::Fact(fact) => Some(fact),
        OutputData::Command(_)
        | OutputData::Notice(_)
        | OutputData::StrategyRecord(_)
        | OutputData::HoldRequest(_) => None,
    })
}

fn notices(outputs: &Outputs) -> Vec<node::Notice> {
    outputs
        .iter()
        .filter_map(|output| match output {
            OutputData::Notice(notice) => Some(*notice),
            OutputData::Command(_)
            | OutputData::Fact(_)
            | OutputData::StrategyRecord(_)
            | OutputData::HoldRequest(_) => None,
        })
        .collect()
}

fn decisions(outputs: &Outputs) -> Vec<DecisionCode> {
    facts(outputs)
        .filter_map(|fact| match fact {
            Fact::Evidence(evidence) => Some(evidence.decision),
            Fact::Data(_)
            | Fact::Rejected(_)
            | Fact::RiskRefused { .. }
            | Fact::Breach { .. }
            | Fact::Order(_)
            | Fact::Portfolio(_)
            | Fact::Fee(_)
            | Fact::Movement(_)
            | Fact::Conversion(_)
            | Fact::Adoption(_)
            | Fact::AccountingRefused(_)
            | Fact::BookReport(_)
            | Fact::BookDifference(_)
            | Fact::TimerScheduled(_)
            | Fact::TimerCancelled(_)
            | Fact::TimerRearmed(_)
            | Fact::Hold(_)
            | Fact::Command { .. }
            | Fact::Reconciliation { .. }
            | Fact::Finding(_)
            | Fact::Approval(_)
            | Fact::ApprovalRecheckFailed { .. }
            | Fact::Unplaced { .. }
            | Fact::VenueQuery(_)
            | Fact::ReportPending { .. }
            | Fact::Sweep { .. }
            | Fact::OperatorRefused { .. } => None,
        })
        .collect()
}

fn request(outputs: &Outputs) -> ApprovalFact {
    outputs
        .iter()
        .find_map(|output| match output {
            OutputData::Fact(Fact::Approval(approval)) => Some(*approval),
            OutputData::Command(_)
            | OutputData::Fact(_)
            | OutputData::Notice(_)
            | OutputData::StrategyRecord(_)
            | OutputData::HoldRequest(_) => None,
        })
        .expect("an approval fact")
}

#[test]
fn an_order_runs_the_chain_and_its_facts_reach_the_strategy_later() {
    let mut run = Run::active();
    let outputs = run.propose("a", 5, 200);
    assert_eq!(commands(&outputs).len(), 1, "{outputs:?}");
    assert_eq!(run.status("a"), Some(Status::PendingNew));
    assert_eq!(run.reserved(), ["a"]);
    // The fact is queued; the strategy is not called again in the turn.
    assert!(run.script.0.borrow().told.is_empty());
    run.fire(201);
    assert_eq!(run.script.0.borrow().told[0].status, Status::PendingNew);

    run.fill("a", "exec-1", 5, 202);
    assert_eq!(run.status("a"), Some(Status::Filled));
    assert!(run.reserved().is_empty());
    run.quote(203);
    assert_eq!(run.script.0.borrow().attributed, Some(Decimal::from(5)));
}

#[test]
fn a_place_execution_will_not_record_releases_that_reservation_alone() {
    let mut run = Run::active();
    run.propose("first", 1, 200);
    run.propose("a", 5, 201);
    run.fill("a", "exec-1", 5, 202);
    // Execution still holds the id of the filled order.
    let outputs = run.propose("a", 5, 203);
    assert!(commands(&outputs).is_empty());
    assert!(facts(&outputs).any(|fact| matches!(fact, Fact::Unplaced { .. })));
    assert_eq!(run.reserved(), ["first"]);

    // A deadline within this millisecond has passed for a command: recorded, never sent.
    let outputs = run.propose_by("late", 5, 204 * 1_000_000 + 500_000, 204);
    assert!(commands(&outputs).is_empty(), "{outputs:?}");
    assert_eq!(run.status("late"), Some(Status::NeverSent));
    assert_eq!(run.reserved(), ["first"]);
}

#[test]
fn a_hold_raised_after_clearance_stops_the_staged_command_and_frees_it() {
    let mut run = Run::active();
    run.propose("keep", 1, 200);
    // A turn with no market data: the order is proposed on the fact of the first one.
    {
        let mut script = run.script.0.borrow_mut();
        script.next = Some(Wish {
            id: "a",
            quantity: 5,
            deadline: 9_000_000_000,
        });
        script.halt = true;
    }
    let outputs = run.fire(201);
    // Cleared and staged before the hold applied; the final barrier refuses it.
    assert!(commands(&outputs).is_empty(), "{outputs:?}");
    assert!(decisions(&outputs).contains(&DecisionCode::Held), "{outputs:?}");
    assert_eq!(run.status("a"), Some(Status::NeverSent));
    assert_eq!(run.reserved(), ["keep"]);
}

/// What the dispatch guard says of `command`, on the committed state, at `now`.
fn guarded(run: &Run, command: &CommandData, now: i64, stop_latch: bool) -> Result<(), Code> {
    guarded_by(&run.chain.chain.dispatch_guard(), run, command, now, stop_latch)
}

/// The same, asked of `guard`.
fn guarded_by(
    guard: &ProductionGuard,
    run: &Run,
    command: &CommandData,
    now: i64,
    stop_latch: bool,
) -> Result<(), Code> {
    let verdict = run
        .node
        .read(|state| guard.check(command, state.get().views(), ms(now), stop_latch));
    answered(verdict)
}

fn answered(verdict: Eligibility) -> Result<(), Code> {
    match verdict {
        Eligibility::Eligible => Ok(()),
        Eligibility::NeedsDisposition { code, .. } => Err(code),
    }
}

/// The guard of a second chain, made like the runs' own but for its `controls` and what `change`
/// makes of its state configuration.
fn guard_of(
    controls: controls_engine::Config,
    change: impl FnOnce(&mut StateConfig<ProductionChain>),
) -> ProductionGuard {
    let (controls, emitters) = controls.issue_emitters();
    let mut state = state_config(Setup::default(), controls);
    change(&mut state);
    let strategies = vec![(common::ME, Scripted::default())];
    Production::try_new(&state, emitters, strategies, None)
        .unwrap()
        .dispatch_guard()
}

/// A calendar in which ACME trades from 0 until its coverage ends at `end_ms`.
fn covering_until(end_ms: i64) -> Calendar {
    let all = Interval {
        start: ms(0),
        end: ms(end_ms),
    };
    let session = SessionId::new(1);
    let listing = Listing {
        venue: account().venue(),
        instrument: instrument("ACME"),
        session,
    };
    let sessions = vec![SessionIntervals {
        id: session,
        intervals: vec![all],
    }];
    Calendar::new(1, all, sessions, vec![listing])
        .unwrap()
        .with_phases(vec![PhaseIntervals {
            id: CONTINUOUS,
            execution: all,
            entry: all,
            cut_off: all.end,
        }])
        .unwrap()
}

/// Order `id` is still staged as committed: its place is unsent.
fn assert_staged(run: &Run, id: &str) {
    let id = ClientOrderId::new(id).unwrap();
    run.node.read(|state| {
        let execution = state.get().views().execution;
        let place = execution.get().order(&id).and_then(|tracked| tracked.place());
        assert_eq!(place.map(|issued| issued.send), Some(SendState::Staged));
    });
}

/// The one command of `outputs`.
fn command(outputs: &Outputs) -> CommandData {
    let [command] = commands(outputs)[..] else {
        panic!("one command: {outputs:?}")
    };
    command.clone()
}

#[test]
fn the_guard_passes_a_committed_place_until_the_latch_or_its_deadline() {
    let mut run = Run::active();
    let place = command(&run.propose("a", 1, 200));
    assert_eq!(guarded(&run, &place, 200, false), Ok(()));
    assert_eq!(guarded(&run, &place, 200, true), Err(Code::IngressGap));
    // The deadline is the cut-off, 5 s, or the command's time to live, whichever is first.
    assert_eq!(guarded(&run, &place, 5_199, false), Err(Code::CommandExpired));

    let late = command(&run.propose("b", 1, 4_999));
    assert_eq!(guarded(&run, &late, 4_999, false), Ok(()));
    assert_eq!(guarded(&run, &late, 5_000, false), Err(Code::CommandExpired));

    let allocated = allocation_counter::measure(|| {
        let guard = run.chain.chain.dispatch_guard();
        run.node
            .read(|state| guard.check(&late, state.get().views(), ms(4_999), false));
    });
    assert_eq!(allocated.count_total, 0);
}

#[test]
fn the_guard_holds_a_place_whose_reference_aged_out_while_it_waited() {
    let setup = Setup {
        quote_max_age_ms: Some(1_000),
        ..Setup::default()
    };
    let mut run = Run::activated(setup);
    // Against the quote of 200 ms, well before the command's own deadline.
    let place = command(&run.propose("a", 1, 200));
    assert_eq!(guarded(&run, &place, 1_199, false), Ok(()));
    assert_eq!(guarded(&run, &place, 1_300, false), Err(Code::StaleData));
}

#[test]
fn the_guard_holds_a_place_after_each_change_to_what_cleared_it() {
    let stale = Err(Code::StaleClearance);

    // A fill of another order changes the book it was cleared against.
    let mut run = Run::active();
    let first = command(&run.propose("a", 1, 200));
    let second = command(&run.propose("b", 1, 201));
    assert_eq!(guarded(&run, &second, 201, false), Ok(()));
    run.fill("a", "exec-1", 1, 202);
    assert_eq!(guarded(&run, &second, 202, false), stale);
    // The filled order's own command is no longer untouched.
    assert_eq!(guarded(&run, &first, 202, false), stale);

    // The venue already answers for it.
    let mut run = Run::active();
    let place = command(&run.propose("a", 1, 200));
    let acknowledged = VenueFact::Order {
        scope: account(),
        client_order_id: ClientOrderId::new("a").unwrap(),
        event: OrderEvent::Acknowledged,
    };
    run.step(201, Input::Venue(acknowledged));
    assert_eq!(guarded(&run, &place, 201, false), stale);

    // A halt, and then its release: the clearance is older than the restriction.
    let mut run = Run::active();
    let place = command(&run.propose("a", 1, 200));
    run.operator(OperatorCommand::Halt { scope: Scope::Node }, 201);
    assert_eq!(guarded(&run, &place, 201, false), Err(Code::TradingHalted));
    run.release(Engine::Controls, Scope::Node, Reason::Operator, 202);
    assert_eq!(run.trading(), TradingState::Active);
    assert_eq!(guarded(&run, &place, 202, false), stale);

    // The approval of an order runs out while its command waits.
    let setup = Setup {
        each_order: true,
        ..Setup::default()
    };
    let mut run = Run::activated(setup);
    let asked = request(&run.propose("a", 1, 200));
    let place = command(&run.answer(asked, true, 200));
    assert_eq!(guarded(&run, &place, 200, false), Ok(()));
    assert_eq!(guarded(&run, &place, 1_200, false), stale);
}

#[test]
fn the_guard_holds_a_place_cleared_under_another_rule_version() {
    let mut run = Run::active();
    let place = command(&run.propose("a", 1, 200));
    let later = Policies::new(8, vec![policy()], &risk_config()).unwrap();
    let guard = guard_of(controls_config_with(Setup::default(), &later), |_| {});

    assert_eq!(guarded(&run, &place, 200, false), Ok(()));
    assert_staged(&run, "a");
    assert_eq!(
        guarded_by(&guard, &run, &place, 200, false),
        Err(Code::StaleClearance)
    );
}

#[test]
fn the_guard_holds_a_place_whose_reservation_has_another_generation() {
    let mut run = Run::active();
    let place = command(&run.propose("a", 1, 200));
    assert_eq!(guarded(&run, &place, 200, false), Ok(()));
    assert_staged(&run, "a");

    let guard = run.chain.chain.dispatch_guard();
    let verdict = run.node.read(|state| {
        let mut views = state.get().views();
        // The same terms, released and reserved anew.
        let id = ClientOrderId::new("a").unwrap();
        let mut risk = RiskState::try_new(&risk_config()).unwrap();
        risk.copy_from(views.risk.get());
        let before = risk.reservation(id).unwrap().saved();
        risk.release(id).unwrap();
        risk.reserve(&NewReservation {
            order: before.order,
            owner: before.owner,
            side: before.side,
            currency: before.currency,
            quantity: before.terms.remaining.unwrap(),
            limit_price: before.terms.price,
        })
        .unwrap();
        let after = risk.reservation(id).unwrap().saved();
        assert_ne!(after.generation, before.generation);
        assert_eq!(
            SavedReservation {
                generation: before.generation,
                ..after
            },
            before
        );
        views.risk = Read::new(&risk);
        guard.check(&place, views, ms(200), false)
    });
    assert_eq!(answered(verdict), Err(Code::StaleClearance));
}

#[test]
fn the_guard_holds_a_place_its_calendar_no_longer_covers() {
    let mut run = Run::active();
    let place = command(&run.propose("a", 1, 200));
    let guard = guard_of(controls_config(Setup::default()), |state| {
        state.data.calendar = Arc::new(covering_until(1_000));
    });

    assert_eq!(guarded_by(&guard, &run, &place, 999, false), Ok(()));
    assert_staged(&run, "a");
    assert_eq!(
        guarded_by(&guard, &run, &place, 1_000, false),
        Err(Code::CalendarUnavailable)
    );
    // The deadline is still ahead: a guard whose calendar covers lets the command go.
    assert_eq!(guarded(&run, &place, 1_000, false), Ok(()));
}

#[test]
fn the_guard_holds_a_cancel_for_its_identity_and_deadline_alone() {
    let mut run = Run::active();
    run.propose("a", 1, 200);
    run.operator(OperatorCommand::Halt { scope: Scope::Node }, 201);
    let cancel = OperatorCommand::Cancel {
        client_order_id: ClientOrderId::new("a").unwrap(),
    };
    let cancel = command(&run.operator(cancel, 202));
    assert!(matches!(cancel, CommandData::Cancel { .. }));
    // Neither the halt nor the latch holds it back.
    assert_eq!(guarded(&run, &cancel, 202, true), Ok(()));
    assert_eq!(guarded(&run, &cancel, 5_202, false), Err(Code::CommandExpired));

    let CommandData::Cancel {
        client_order_id,
        deadline_ms,
        ..
    } = cancel
    else {
        unreachable!()
    };
    let other = CommandData::Cancel {
        command_id: CommandId::new("node-a-9").unwrap(),
        client_order_id,
        deadline_ms,
    };
    assert_eq!(guarded(&run, &other, 202, false), Err(Code::StaleClearance));
}

#[test]
fn every_end_of_an_approval_leaves_no_order_waiting() {
    let setup = Setup {
        each_order: true,
        ..Setup::default()
    };
    let mut run = Run::activated(setup);
    // An approved order, which none of the ends below may touch.
    let kept = request(&run.propose("keep", 1, 200));
    run.answer(kept, true, 200);
    let waiting = |run: &mut Run, id, now| {
        let outputs = run.propose(id, 5, now);
        assert!(commands(&outputs).is_empty());
        assert_eq!(run.status(id), Some(Status::WaitingForApproval));
        request(&outputs)
    };
    let closed = |run: &Run, id| {
        assert_eq!(run.status(id), Some(Status::NeverSent), "{id}");
        assert_eq!(run.reserved(), ["keep"], "{id}");
    };

    let asked = waiting(&mut run, "a", 201);
    let outputs = run.answer(asked, true, 202);
    assert_eq!(commands(&outputs).len(), 1, "{outputs:?}");
    assert_eq!(run.status("a"), Some(Status::PendingNew));
    run.fill("a", "exec-1", 5, 203);

    let asked = waiting(&mut run, "denied", 204);
    run.answer(asked, false, 205);
    closed(&run, "denied");

    waiting(&mut run, "expired", 206);
    // The strategy's notification timer is due first.
    run.fire(1_300);
    while run.status("expired") == Some(Status::WaitingForApproval) {
        run.fire(1_300);
    }
    closed(&run, "expired");

    waiting(&mut run, "cancelled", 1_301);
    let outputs = run.operator(
        OperatorCommand::Cancel {
            client_order_id: ClientOrderId::new("cancelled").unwrap(),
        },
        1_302,
    );
    assert_eq!(request(&outputs).status, ApprovalStatus::Withdrawn);
    closed(&run, "cancelled");

    // The market has left the collar by the time it is approved: risk's recheck fails.
    let asked = waiting(&mut run, "moved", 1_303);
    run.quote_at("200", 1_304);
    let outputs = run.answer(asked, true, 1_305);
    assert!(commands(&outputs).is_empty());
    assert!(facts(&outputs).any(|fact| matches!(fact, Fact::ApprovalRecheckFailed { .. })));
    closed(&run, "moved");
}

fn risk_refusal(outputs: &Outputs) -> RuleRefusal {
    facts(outputs)
        .find_map(|fact| {
            if let Fact::RiskRefused { refusal, .. } = fact {
                Some(*refusal)
            } else {
                None
            }
        })
        .expect("a risk refusal")
}

#[test]
fn a_recheck_risk_cannot_judge_rolls_the_turn_back_under_its_own_code() {
    let setup = Setup {
        each_order: true,
        ..Setup::default()
    };
    let mut run = Run::activated(setup);
    let asked = request(&run.propose("a", 1, 200));

    // The same node, with a saved risk partition that has lost the order's reservation.
    let text = String::from_utf8(document(&run.node)).unwrap();
    let (head, tail) = text.split_once("\"reservations\":[").expect("the list");
    let (_, tail) = tail.split_once("],\"positions\"").expect("the next field");
    let bytes = format!("{head}\"reservations\":[],\"positions\"{tail}").into_bytes();
    let mut scratch = vec![0; bytes.len()];
    let snapshot = decode_snapshot::<node::NodeData<ProductionChain>>(codec(), &bytes, &mut scratch).unwrap();
    run.node.restore(SAVED_STREAM, SAVED_MANIFEST, &snapshot).unwrap();

    let approval = Approval {
        request_id: asked.request_id,
        approved: true,
        scope: asked.scope,
        principal: APPROVER,
        expires_at: ms(700),
    };
    let (outputs, disposition) = run.apply(SourceTag::new(1), 201, Input::Approval(approval));
    assert_ne!(disposition, Disposition::Applied);
    assert!(commands(&outputs).is_empty());
    assert!(
        outputs.iter().any(|output| matches!(
            output,
            OutputData::HoldRequest(hold) if *hold == HoldRequest::fault(Code::RiskState)
        ) || matches!(
            output,
            OutputData::Fact(Fact::Rejected(error)) if error.code == Code::RiskState
        )),
        "{outputs:?}"
    );
    assert_eq!(run.status("a"), Some(Status::WaitingForApproval));
}

#[test]
fn a_rule_refusal_at_a_recheck_is_committed_with_its_limit() {
    let setup = Setup {
        each_order: true,
        ..Setup::default()
    };
    let mut run = Run::activated(setup);
    let asked = request(&run.propose("a", 1, 200));

    // The market leaves the collar before the approval arrives.
    run.quote_at("200", 201);
    // `answer` asserts that the turn is committed.
    let outputs = run.answer(asked, true, 202);

    assert!(commands(&outputs).is_empty());
    assert!(facts(&outputs).any(|fact| matches!(fact, Fact::ApprovalRecheckFailed { .. })));
    let refusal = risk_refusal(&outputs);
    assert_eq!(
        (refusal.check, refusal.rule, refusal.scope),
        (Check::PriceCollar, Some(RuleId(1)), Some(RiskScope::Node))
    );
    let found = refusal.measurement.expect("a measured value");
    assert_eq!(
        (found.measured, found.cap),
        (Decimal::from(190), Decimal::from(50))
    );
    assert_eq!(run.status("a"), Some(Status::NeverSent));
    assert!(run.reserved().is_empty());
}

#[test]
fn the_chain_enforces_the_limit_its_policies_were_checked_with() {
    let setup = Setup {
        max_order_quantity: Some(3),
        ..Setup::default()
    };
    let mut run = Run::activated(setup);

    let outputs = run.propose("over", 4, 200);
    assert!(commands(&outputs).is_empty());
    let refusal = risk_refusal(&outputs);
    assert_eq!((refusal.check, refusal.rule), (Check::OrderSize, Some(RuleId(1))));
    assert_eq!(refusal.measurement.map(|found| found.cap), Some(Decimal::from(3)));

    assert_eq!(commands(&run.propose("at", 3, 201)).len(), 1);
}

#[test]
fn a_registration_without_a_node_or_account_rule_does_not_start() {
    let mut policy = common::policy(1);
    policy.scope = RiskScope::Strategy(common::ME);
    let mut config = risk_config();
    config.windows[0].scope = policy.scope;
    let narrow = Policies::new(7, vec![policy], &config).unwrap();
    let (controls, emitters) = controls_config_with(Setup::default(), &narrow).issue_emitters();
    let state = state_config(Setup::default(), controls);
    let strategies = vec![(common::ME, Scripted::default())];
    let refused = Production::try_new(&state, emitters, strategies, None);
    assert!(
        matches!(
            refused,
            Err(ProductionError::NoBaselinePolicy { account: of, instrument: id })
                if of == account() && id == instrument("ACME")
        ),
        "{refused:?}"
    );
}

#[test]
fn a_kill_sweeps_by_itself_through_a_failed_turn_and_a_restart() {
    let mut run = Run::active();
    for (id, now) in [("a", 200), ("b", 201), ("c", 202)] {
        run.propose(id, 1, now);
    }
    assert_eq!(run.node.continuation(&run.chain), None);
    let outputs = run.operator(OperatorCommand::Kill { scope: Scope::Node }, 300);
    assert!(commands(&outputs).is_empty());
    assert!(facts(&outputs).any(|fact| matches!(fact, Fact::Sweep { due: 3 })));

    let sweep = |run: &mut Run, now| {
        assert_eq!(
            run.node.continuation(&run.chain),
            Some(LifecycleInput::SweepContinue)
        );
        run.step(now, Input::Lifecycle(LifecycleInput::SweepContinue))
    };
    assert_eq!(commands(&sweep(&mut run, 301)).len(), 1);

    run.fail(Fail::Sweep, 302, Input::Lifecycle(LifecycleInput::SweepContinue));
    assert_eq!(commands(&sweep(&mut run, 303)).len(), 1);

    // The process stops in the middle of the sweep.
    let mut run = run.restart();
    run.step(400, Input::Lifecycle(LifecycleInput::Start));
    assert_eq!(commands(&sweep(&mut run, 401)).len(), 1);
    assert_eq!(run.node.continuation(&run.chain), None);
}

#[test]
fn activation_needs_a_watched_and_healthy_audit_log() {
    let setup = Setup {
        audit: true,
        ..Setup::default()
    };
    let mut run = Run::new(setup);
    run.start(100);
    let outputs = run.activate(110);
    assert!(
        decisions(&outputs).contains(&DecisionCode::ReleaseStartupAuditLog),
        "{outputs:?}"
    );
    assert_eq!(run.holds(), [HoldReason::Startup, HoldReason::AuditLog]);

    // A healthy reading lifts that hold and no other.
    run.audit(true, 120);
    assert_eq!(run.holds(), [HoldReason::Startup]);
    run.release_startup(121);
    assert_eq!(run.trading(), TradingState::Active);

    run.audit(false, 130);
    assert_eq!(run.trading(), TradingState::Halted);
    assert!(commands(&run.propose("a", 1, 131)).is_empty());
    run.audit(true, 132);
    assert_eq!(run.trading(), TradingState::Active);
}

/// A bought position of 10 at 10.
fn holding() -> Run {
    let mut run = Run::active();
    run.propose("a", 10, 200);
    run.fill("a", "exec-1", 10, 201);
    run
}

fn breach(outputs: &Outputs) -> Option<BreachCause> {
    outputs.iter().find_map(|output| match output {
        OutputData::Fact(Fact::Breach { cause, .. }) => Some(*cause),
        OutputData::Command(_)
        | OutputData::Fact(_)
        | OutputData::Notice(_)
        | OutputData::StrategyRecord(_)
        | OutputData::HoldRequest(_) => None,
    })
}

fn fee(id: &str, execution: &str, amount: i64, effective: i64) -> Input {
    let fee = ExecutionFee::new(
        account(),
        ids::FeeId::new(id).unwrap(),
        ExecutionId::new(execution).unwrap(),
        Balance::new(Decimal::from(amount), usd()),
        ms(effective),
        ids::EvidenceId::new("statement-1").unwrap(),
    )
    .unwrap();
    Input::Accounting(AccountingInput::Fee(fee))
}

#[test]
fn a_mark_and_a_fee_break_a_limit_and_leave_the_account_reducing_only() {
    let mut run = holding();
    assert_eq!(run.account_trading(), TradingState::Active);
    // 10 at 600 is over the exposure cap of 5000.
    let outputs = run.quote_at("600", 300);
    assert_eq!(breach(&outputs), Some(BreachCause::Mark), "{outputs:?}");
    assert_eq!(run.trading(), TradingState::ReduceOnly);

    let mut run = holding();
    let outputs = run.step(300, fee("fee-1", "exec-9", 2_000, 299));
    assert_eq!(breach(&outputs), Some(BreachCause::Fee), "{outputs:?}");
    assert_eq!(run.account_trading(), TradingState::ReduceOnly);
}

#[test]
fn an_overdue_fee_is_released_only_on_the_books_own_evidence() {
    let mut run = holding();
    run.propose("b", 1, 250);
    run.step(300, fee("fee-1", "exec-2", 1, 299));
    run.fire(300 + GRACE_MS);
    while run.account_trading() != TradingState::Halted {
        run.fire(300 + GRACE_MS);
    }
    // Whether the fee's hold stands after the operator asked, and what controls decided.
    let release = |run: &mut Run, now| {
        let overdue = Reason::Fault(Code::FeeExecutionOverdue);
        let outputs = run.release(Engine::Controls, Scope::Account(account()), overdue, now);
        let stands = run.holds().contains(&HoldReason::FeeOverdue);
        (stands, decisions(&outputs))
    };
    let refused = |run: &mut Run, why: DecisionCode, now| {
        let (stands, decided) = release(run, now);
        assert!(stands && decided.contains(&why), "at {now}: {decided:?}");
    };
    use DecisionCode::{ReleaseAccountNotReconciled as Unreconciled, ReleaseFeesUnresolved as Unresolved};
    // The fee is still overdue.
    refused(&mut run, Unresolved, 410);
    // The second order's fill is the execution the fee names; the halt still stands.
    let outputs = run.fill("b", "exec-2", 1, 411);
    assert!(
        facts(&outputs).any(|fact| matches!(fact, Fact::Fee(_))),
        "{outputs:?}"
    );
    refused(&mut run, Unreconciled, 412);
    let executions = [filled("a", "exec-1", 10, 201), filled("b", "exec-2", 1, 411)];
    let cash = 1_000 - 100 - 10 - 1;
    // Incomplete, unaligned, another account's and different reports release nothing.
    run.report_of(
        account(),
        11,
        cash,
        &executions,
        420,
        Completeness::default(),
        420,
    );
    refused(&mut run, Unreconciled, 421);
    run.report_of(account(), 11, cash, &executions, 250, Completeness::ALL, 430);
    refused(&mut run, Unreconciled, 431);
    run.report(other_account(), 0, 1_000, 440);
    refused(&mut run, Unreconciled, 441);
    run.report_of(account(), 11, cash + 5, &executions, 450, Completeness::ALL, 450);
    refused(&mut run, Unreconciled, 451);
    // A good one, made out of date by a later input.
    run.report_of(account(), 11, cash, &executions, 460, Completeness::ALL, 460);
    run.step(461, fee("fee-2", "exec-1", 1, 459));
    refused(&mut run, Unreconciled, 462);
    run.report_of(account(), 11, cash - 1, &executions, 470, Completeness::ALL, 470);
    let (stands, decided) = release(&mut run, 471);
    assert!(
        !stands && decided.contains(&DecisionCode::HoldReleased),
        "{decided:?}"
    );
}

#[test]
fn an_emitter_of_another_bundle_places_no_hold() {
    let (_, other) = controls_config(Setup::default()).issue_emitters();
    let (node, chain, script) = build(Setup::default(), Some(other));
    let mut run = Run {
        node,
        chain,
        script,
        ..Run::new(Setup::default())
    };
    run.start(100);
    // The audit log is off and nothing asks for a hold until an engine does: a refused record.
    let quote = data::quote(1, 90 * 1_000_000, "10", "10");
    let (_, disposition) = run.apply(
        SourceTag::new(1),
        120,
        Input::Market(MarketData::Observation(quote)),
    );
    assert_eq!(disposition, Disposition::NotApplied);
}

#[test]
fn an_execution_made_by_hand_counts_for_execution_and_is_the_books_to_judge() {
    let by_hand = |run: &mut Run, now| {
        let rows = vec![
            ReconciliationRow::Cash(Balance::new(Decimal::from(1_000), usd())),
            ReconciliationRow::UnattributedExecution {
                execution_id: ExecutionId::new("by-hand-1").unwrap(),
                executed_at: ms(now),
            },
        ];
        let (request_id, mut outputs) = run.ask_report(account(), now);
        outputs.extend(run.answer_rows(request_id, account(), rows, now, Completeness::ALL, now));
        run.finish_report(account(), now);
        outputs
    };
    for classified in [false, true] {
        let mut run = Run::new(Setup {
            foreign_evidence: true,
            ..Setup::default()
        });
        run.start(100);
        if classified {
            let evidence = Classification {
                scope: account(),
                execution: ExecutionId::new("by-hand-1").unwrap(),
                class: ForeignClass::Excluded,
                evidence: EvidenceId::new("record-1").unwrap(),
            };
            run.step(105, Input::Accounting(AccountingInput::Classification(evidence)));
        }
        let outputs = by_hand(&mut run, 110);
        // Execution has every row the marker counts and nothing of its own to compare.
        assert!(
            facts(&outputs).any(|fact| matches!(
                fact,
                Fact::Reconciliation {
                    result: ReconciliationResult::Agreed,
                    ..
                }
            )),
            "{outputs:?}"
        );
        let differs = format!("{outputs:?}").contains("Differs");
        assert_eq!(differs, !classified, "{outputs:?}");
        run.report(other_account(), 0, 1_000, 111);
        run.finish_report(other_account(), 111);
        let released = run.release_startup(112);
        if classified {
            assert_eq!(run.trading(), TradingState::Active);
        } else {
            refused_with(&released, DecisionCode::ReleaseStartupNotReconciled);
        }
        run.assert_restarts_alike();
    }
}

fn refused_with(outputs: &Outputs, why: DecisionCode) {
    assert!(decisions(outputs).contains(&why), "{outputs:?}");
}

/// A restarted node whose second account the connector has reported.
fn reconciling(mut run: Run, connector: &Connector) -> Run {
    run = run.restart();
    run.start(400);
    connector.cash("A2", 1_000);
    run.report_from(connector, other_account(), 405);
    run
}

#[test]
fn a_start_up_hold_needs_positions_and_cash_read_whole() {
    let refused = DecisionCode::ReleaseStartupNotReconciled;
    // The venue holds a position the empty book does not.
    let connector = Connector::start();
    let mut run = reconciling(Run::active(), &connector);
    connector.cash("A1", 1_000);
    connector.position("A1", 3);
    let outputs = format!("{:?}", run.report_from(&connector, account(), 410));
    assert!(outputs.contains("Differs"), "{outputs}");
    refused_with(&run.release_startup(411), refused);
    run.assert_restarts_alike();

    // A route that fails says nothing by omitting its rows, though no row differs.
    for path in ["/v1/positions", "/v1/account"] {
        let connector = Connector::start();
        let mut run = reconciling(Run::active(), &connector);
        connector.cash("A1", 1_000);
        connector.fail(path);
        run.report_from(&connector, account(), 410);
        refused_with(&run.release_startup(411), refused);
        run.assert_restarts_alike();
        // Read whole the next time, the same books agree.
        run.report_from(&connector, account(), 420);
        run.release_startup(421);
        assert_eq!(run.trading(), TradingState::Active, "{path}");
    }
}

fn left_out() -> portfolio::LeftOut {
    portfolio::LeftOut {
        conid: 2002,
        currency: usd(),
        quantity: Decimal::from(-1_000_000),
    }
}

proptest::proptest! {
    /// Each proposal reaches the orders port directly and after approval. Either
    /// path fails this test if the place names an unmapped instrument or a different
    /// instrument from the one proposed. The connector test checks the contract id.
    #[test]
    fn no_place_at_the_orders_port_names_a_left_out_contract(
        other in proptest::bool::ANY, sell in proptest::bool::ANY, size in 1_i64..=40
    ) {
        let mapped = [instrument("ACME"), instrument("OTHER")];
        let proposed = mapped[usize::from(other)];
        for each_order in [false, true] {
            let mut process = harness::Process::activated(Setup {
                each_order, second: true, sessions: true, left_out: Some(left_out()), ..Setup::default()
            });
            let bid = if sell { harness::SELL_SIZE } else { harness::BUY_SIZE };
            let header = market_data::Header::new(proposed, harness::FEED, ms(200), ms(200));
            let level = (data::price(bid), Quantity::from_decimal(Decimal::from(size)).unwrap());
            let quote = market_data::Quote::new(header, Some(level), data::level("10"));
            let observed = data::record(data_engine::Value::Quote(quote), 7, 2);
            let outputs = process.step(200, Input::Market(MarketData::Observation(observed)));
            if each_order {
                let asked = request(&outputs);
                process.step(210, Input::Approval(Approval {
                    request_id: asked.request_id, scope: asked.scope, approved: true,
                    principal: APPROVER, expires_at: ms(700),
                }));
            }
            assert!(matches!(process.dispatch(), node_runtime::Dispatched::Sent { .. }), "{outputs:?}");
            assert_eq!(process.dispatch(), node_runtime::Dispatched::Idle);
            let sent = &process.runner.release_mut().port_mut().sent;
            let [CommandData::Place { instrument, .. }] = sent.as_slice() else { panic!("{sent:?}") };
            proptest::prop_assert!(mapped.contains(instrument), "unmapped place: {:?}", instrument);
            proptest::prop_assert_eq!(*instrument, proposed);
        }
    }
}

#[test]
fn left_out_observations_are_checked_by_the_books_and_never_booked() {
    use portfolio_engine::{Difference, ReportResult};
    for (quantity, currency, traded, finding) in [
        (-1_000_000, "USD", false, None),
        (-999_999, "USD", false, Some(Difference::LeftOutMismatch)),
        (-1_000_000, "EUR", false, Some(Difference::LeftOutMismatch)),
        (0, "USD", false, Some(Difference::LeftOutMismatch)),
        (-1_000_000, "USD", true, Some(Difference::LeftOutTraded)),
    ] {
        let mut connector = Connector::start();
        connector.leave_out(left_out());
        connector.cash("A1", 1_000);
        if quantity != 0 {
            connector.holding("A1", 2002, currency, quantity);
        }
        let mut run = Run::new(Setup {
            left_out: Some(left_out()),
            foreign_evidence: true,
            ..Setup::default()
        });
        run.start(100);
        if traded {
            connector.trade("A1", "other", "trade-1", 1, "1970-01-01T00:00:00.101Z", 2002);
            run.step(
                105,
                Input::Accounting(AccountingInput::Classification(Classification {
                    scope: account(),
                    execution: ExecutionId::new("trade-1").unwrap(),
                    class: ForeignClass::Excluded,
                    evidence: EvidenceId::new("record-1").unwrap(),
                })),
            );
        }
        let outputs = run.report_from(&connector, account(), 110);
        let differences = facts(&outputs)
            .filter_map(|fact| {
                if let Fact::BookDifference(row) = fact {
                    Some(row.difference)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(
            differences,
            finding.into_iter().collect::<Vec<_>>(),
            "{outputs:?}"
        );
        let result = if finding.is_some() {
            ReportResult::Differs
        } else {
            ReportResult::Agreed
        };
        assert!(
            facts(&outputs).any(
                |fact| matches!(fact, Fact::BookReport(row) if row.result == result && row.excluded == 0)
            ),
            "{outputs:?}"
        );
        assert_eq!(position_of(&run), Decimal::ZERO);
        assert_eq!(
            run.node
                .read(|state| state.get().views().portfolio.get().revision(&account())),
            Some(0)
        );
        run.assert_restarts_alike();
    }
}

#[test]
fn only_a_left_out_trade_outlasts_a_later_matching_report() {
    use portfolio_engine::{Difference, ReportResult};
    for traded in [false, true] {
        let mut run = Run::new(Setup {
            left_out: Some(left_out()),
            ..Setup::default()
        });
        run.start(100);
        let report = |run: &mut Run, now, first| {
            let (id, _) = run.ask_report(account(), now);
            let mut row = left_out();
            if first && !traded {
                row.quantity = Decimal::ONE;
            }
            let mut rows = vec![
                ReconciliationRow::LeftOut(row),
                ReconciliationRow::Cash(Balance::new(Decimal::from(1_000), usd())),
            ];
            if first && traded {
                rows.push(ReconciliationRow::LeftOutTraded);
            }
            run.answer_rows(id, account(), rows, now, Completeness::ALL, now)
        };
        let first = report(&mut run, 110, true);
        let expected = if traded {
            Difference::LeftOutTraded
        } else {
            Difference::LeftOutMismatch
        };
        assert!(
            facts(&first).any(|fact| matches!(fact, Fact::BookDifference(row) if row.difference == expected))
        );
        let hold = facts(&first)
            .find_map(|fact| {
                let Fact::Hold(change) = fact else { return None };
                (change.placed && change.hold.scope == Scope::Account(account())).then_some(change.hold)
            })
            .unwrap();
        let Reason::Finding {
            number: Some(number), ..
        } = hold.reason
        else {
            panic!("{hold:?}")
        };
        let held = |run: &Run| run.holds().contains(&HoldReason::Finding(number));
        let release = |run: &mut Run, now| run.release(hold.source, hold.scope, hold.reason, now);
        let refused = DecisionCode::ReleaseAccountNotReconciled;
        refused_with(&release(&mut run, 111), refused);
        assert!(held(&run));
        let mut run = run.restart();
        let later = report(&mut run, 120, false);
        assert!(!facts(&later).any(|fact| matches!(fact, Fact::BookDifference(_))));
        let result = if traded {
            ReportResult::Differs
        } else {
            ReportResult::Agreed
        };
        assert!(facts(&later).any(|fact| matches!(fact, Fact::BookReport(row) if row.result == result)));
        assert_eq!(
            run.node.read(|state| state
                .get()
                .views()
                .portfolio
                .get()
                .reconciled_since(&account(), ms(110))),
            !traded
        );
        refused_with(
            &release(&mut run, 121),
            if traded {
                refused
            } else {
                DecisionCode::HoldReleased
            },
        );
        assert_eq!(held(&run), traded);
        if traded {
            // The old trade must not silence a new mismatch.
            let missing = run.report(account(), 0, 1_000, 130);
            assert!(facts(&missing).any(|fact| matches!(fact, Fact::Hold(change)
                if change.placed && change.hold.scope == hold.scope && change.hold.reason != hold.reason)));
        }
        run.assert_restarts_alike();
    }
}

#[test]
fn left_out_holdings_do_not_change_attribution_reduce_only_or_exposure() {
    let measure = |holding| {
        let mut run = Run::new(Setup {
            left_out: holding,
            ..Setup::default()
        });
        run.start(100);
        let outputs = run.step(
            105,
            adoption_of(account(), "holding-1", Some(common::ME), &[lot(600, 10)]),
        );
        let exposure = facts(&outputs).find_map(|fact| {
            if let Fact::Breach { breach, .. } = fact {
                (breach.cap == Decimal::from(5_000)).then_some(breach.measured)
            } else {
                None
            }
        });
        let mut connector = Connector::start();
        if let Some(held) = holding {
            connector.leave_out(held);
            connector.holding("A1", held.conid, "USD", -1_000_000);
        }
        connector.cash("A1", 1_000);
        connector.position("A1", 600);
        run.report_from(&connector, account(), 120);
        run.report(other_account(), 0, 1_000, 121);
        run.finish_report(other_account(), 121);
        run.release_startup(122);
        assert_eq!(run.trading(), TradingState::ReduceOnly);
        run.quote(150);
        let attributed = run.script.0.borrow().attributed;
        let buy = commands(&run.propose("buy-1", 1, 200)).len();
        let sell = commands(&run.propose("sell-1", -4, 201)).len();
        // The extra observation advances the journal by a turn. Compare the saved
        // portfolio itself, independently of the journal position.
        let saved_book = run.node.read(|state| json(state.get().views().portfolio.get()));
        ((attributed, exposure, buy, sell), saved_book)
    };
    let baseline = measure(None);
    assert_eq!(
        baseline.0,
        (Some(Decimal::from(600)), Some(Decimal::from(6_000)), 0, 1)
    );
    assert_eq!(measure(Some(left_out())), baseline);
}

#[test]
fn a_funded_book_agrees_with_the_query_clients_report() {
    let connector = Connector::start();
    // The book bought 10 at 10 of its 1000.
    let mut run = reconciling(holding(), &connector);
    connector.cash("A1", 900);
    connector.position("A1", 10);
    connector.execution("A1", "a", "exec-1", 10, "1970-01-01T00:00:00.201Z");
    let outputs = format!("{:?}", run.report_from(&connector, account(), 410));
    assert!(!outputs.contains("Differs"), "{outputs}");
    run.release_startup(411);
    assert_eq!(run.trading(), TradingState::Active);
    run.assert_restarts_alike();
}

#[test]
fn cash_in_two_currencies_agrees_and_a_changed_balance_is_a_difference_with_both_figures() {
    let setup = Setup {
        euro_cash: true,
        ..Setup::default()
    };
    let both = [("USD", "1000"), ("EUR", "500")];

    let connector = Connector::start();
    let mut run = Run::new(setup);
    run.start(100);
    connector.ledger("A1", &both);
    let outputs = format!("{:?}", run.report_from(&connector, account(), 410));
    assert!(!outputs.contains("Differs"), "{outputs}");
    assert!(outputs.contains("Agreed"), "{outputs}");

    // One balance changed, and finer than the currency's unit: exact, not refused or rounded.
    let connector = Connector::start();
    let mut run = Run::new(setup);
    run.start(100);
    connector.ledger("A1", &[("USD", "1000"), ("EUR", "499.995")]);
    let outputs = format!("{:?}", run.report_from(&connector, account(), 410));
    assert!(outputs.contains("Differs"), "{outputs}");
    assert!(outputs.contains("Cash"), "{outputs}");
    assert!(
        outputs.contains("499.995") && outputs.contains("500"),
        "{outputs}"
    );
    assert!(!outputs.contains("ReportIncomplete"), "{outputs}");
}

#[test]
fn a_report_from_before_a_restart_releases_no_start_up_hold() {
    let mut run = Run::active().restart();
    assert_eq!(run.trading(), TradingState::Active);
    run.start(400);
    // The replayed reports agreed, and are older than the hold.
    let outputs = run.release_startup(401);
    refused_with(&outputs, DecisionCode::ReleaseStartupNotReconciled);
    // One account is not enough.
    run.report(account(), 0, 1_000, 410);
    let outputs = run.release_startup(411);
    refused_with(&outputs, DecisionCode::ReleaseStartupNotReconciled);
    run.report(other_account(), 0, 1_000, 420);
    run.release_startup(421);
    assert_eq!(run.trading(), TradingState::Active);
}

#[test]
fn an_exhausted_hold_id_still_publishes_the_original_fault_as_halted() {
    let mut run = Run::active();
    let mut saved: serde_json::Value = serde_json::from_slice(&document(&run.node)).unwrap();
    saved["state"]["controls"]["state"]["holds"]["next_id"] = u64::MAX.into();
    let snapshot = serde_json::from_str(&saved.to_string()).unwrap();
    run.node.restore(SAVED_STREAM, SAVED_MANIFEST, &snapshot).unwrap();

    let code = Code::InvalidInput;
    let input = Input::Lifecycle(LifecycleInput::InputFault {
        source: SourceTag::new(1),
        code,
    });
    let outputs = run.step(200, input);
    let expected = Fact::Hold(node::HoldChange {
        hold: HoldRequest::fault(code),
        placed: false,
        state: node::TradingState::Halted,
    });
    assert!(facts(&outputs).any(|fact| *fact == expected));
    assert!(
        notices(&outputs)
            .iter()
            .any(|notice| notice.code == Code::HoldPlaced && notice.hold_reason == Some(Reason::Fault(code)))
    );
}

#[test]
fn a_fault_hold_needs_a_new_report_and_no_order_of_unknown_outcome() {
    let mut run = Run::active();
    run.propose("a", 5, 200);
    let quote = run.quote_input(300);
    run.fail(Fail::Data, 300, quote);
    // The reports of the activation agreed, before the fault.
    let outputs = run.release_fault(301);
    refused_with(&outputs, DecisionCode::ReleaseFaultNotReconciled);

    run.report(account(), 0, 1_000, 310);
    run.report(other_account(), 0, 1_000, 320);
    // The place has had no answer: its outcome is unknown.
    assert_eq!(run.status("a"), Some(Status::PendingNew));
    let outputs = run.release_fault(321);
    refused_with(&outputs, DecisionCode::ReleaseFaultNotReconciled);

    let acknowledged = VenueFact::Order {
        scope: account(),
        client_order_id: ClientOrderId::new("a").unwrap(),
        event: OrderEvent::Acknowledged,
    };
    run.step(330, Input::Venue(acknowledged));
    // A working order is not unknown. A report that does not list it differs.
    run.report_listing(&["a"], 340);
    let outputs = run.release_fault(341);
    refused_with(&outputs, DecisionCode::HoldReleased);
    assert_eq!(run.trading(), TradingState::Active);
}

/// The two holds that need execution's own order report.
#[derive(Debug, Clone, Copy)]
enum Held {
    Startup,
    Fault,
}

impl Held {
    fn place(self, run: &mut Run, now: i64) {
        match self {
            Self::Startup => run.start(now),
            Self::Fault => {
                let quote = run.quote_input(now);
                run.fail(Fail::Data, now, quote);
            }
        }
    }

    fn release(self, run: &mut Run, now: i64) -> Outputs {
        match self {
            Self::Startup => run.release_startup(now),
            Self::Fault => run.release_fault(now),
        }
    }
}

#[test]
fn no_hold_is_released_while_executions_comparison_is_pending() {
    for held in [Held::Startup, Held::Fault] {
        let setup = Setup {
            report_step: Some(1),
            ..Setup::default()
        };
        let mut run = Run::working(setup);
        held.place(&mut run, 300);
        run.report(other_account(), 0, 1_000, 310);
        let request_id = run.report_listing(&["a", "b"], 320);
        // The books agree already; execution has more of the report to compare.
        assert!(run.comparing());
        refused_with(
            &held.release(&mut run, 321),
            DecisionCode::ReleaseOrderReportNotAgreed,
        );
        run.assert_restarts_alike();

        while run.comparing() {
            let scope = account();
            let next = LifecycleInput::ReportContinue { request_id, scope };
            run.step(330, Input::Lifecycle(next));
        }
        refused_with(&held.release(&mut run, 331), DecisionCode::HoldReleased);
        assert_eq!(run.trading(), TradingState::Active, "{held:?}");
        run.assert_restarts_alike();
    }
}

#[test]
fn a_report_with_dropped_rows_releases_no_hold_though_the_books_agree() {
    for held in [Held::Startup, Held::Fault] {
        let setup = Setup {
            report_rows: Some(1),
            ..Setup::default()
        };
        let mut run = Run::working(setup);
        held.place(&mut run, 300);
        run.report(other_account(), 0, 1_000, 310);
        run.report_listing(&["a", "b"], 320);
        assert!(!run.comparing());
        refused_with(
            &held.release(&mut run, 321),
            DecisionCode::ReleaseOrderReportNotAgreed,
        );
        run.assert_restarts_alike();

        // With one order left the report fits.
        run.venue_order("b", OrderEvent::Cancelled, 330);
        run.report_listing(&["a"], 340);
        refused_with(&held.release(&mut run, 341), DecisionCode::HoldReleased);
        assert_eq!(run.trading(), TradingState::Active, "{held:?}");
        run.assert_restarts_alike();
    }
}

#[test]
fn halves_of_two_reports_release_no_hold() {
    for held in [Held::Startup, Held::Fault] {
        let setup = Setup {
            report_rows: Some(1),
            comparison_step: Some(1),
            ..Setup::default()
        };
        let mut run = Run::working(setup);
        held.place(&mut run, 300);
        run.report(other_account(), 0, 1_000, 310);
        run.finish_report(other_account(), 310);
        // The first report agrees with the books and overflows execution.
        run.report_listing(&["a", "b"], 320);
        run.finish_report(account(), 321);
        refused_with(
            &held.release(&mut run, 322),
            DecisionCode::ReleaseOrderReportNotAgreed,
        );

        // The second one ends execution's comparison while its book comparison is pending.
        run.venue_order("b", OrderEvent::Cancelled, 330);
        run.report_listing(&["a"], 340);
        assert!(!run.comparing());
        assert!(run.books_comparing(account()));
        refused_with(
            &held.release(&mut run, 341),
            DecisionCode::ReleaseOrderReportNotAgreed,
        );
        run.assert_restarts_alike();

        run.finish_report(account(), 350);
        refused_with(&held.release(&mut run, 351), DecisionCode::HoldReleased);
        assert_eq!(run.trading(), TradingState::Active, "{held:?}");
        run.assert_restarts_alike();
    }
}

#[test]
fn a_failed_input_stays_unresolved_until_a_report_asked_for_after_it() {
    let mut run = Run::active();
    let (earlier, _) = run.ask_report(account(), 290);
    Held::Fault.place(&mut run, 300);
    // Its cutoff is after the fault, but it was asked for before.
    run.answer_report(earlier, account(), 0, 1_000, &[], 305, Completeness::ALL, 305);
    run.report(other_account(), 0, 1_000, 310);
    refused_with(
        &run.release_fault(311),
        DecisionCode::ReleaseFaultInputsUnresolved,
    );
    run.assert_restarts_alike();

    run.report(account(), 0, 1_000, 320);
    refused_with(&run.release_fault(321), DecisionCode::HoldReleased);
    assert_eq!(run.trading(), TradingState::Active);
    run.assert_restarts_alike();
}

fn rearmed(outputs: &Outputs) -> Vec<TimerFired> {
    facts(outputs)
        .filter_map(|fact| {
            if let Fact::TimerRearmed(armed) = fact {
                return Some(*armed);
            }
            None
        })
        .collect()
}

#[test]
fn a_reconciliation_rearms_the_data_timer_and_the_fault_hold_is_released() {
    let setup = Setup {
        quote_max_age_ms: Some(1_000),
        ..Setup::default()
    };
    let mut run = Run::activated(setup);
    run.quote(200);
    let failed = run.fail_timer(Fail::Data, 1_201);
    assert_eq!(failed.scheduled_at, ms(1_200));
    // A quote while the timer is suspended asks for a deadline the timer refuses.
    run.quote(1_210);
    refused_with(&run.release_fault(1_220), DecisionCode::ReleaseFaultNotReconciled);

    let armed = run.reconcile_listing(&[], 1_300);
    let [armed] = armed[..] else {
        panic!("one timer is armed again: {armed:?}")
    };
    assert_eq!(armed.timer_id, failed.timer_id);
    assert_ne!(armed.generation, failed.generation);
    // From the current time, not from the deadline it missed.
    assert!(armed.scheduled_at > ms(1_301));
    assert_eq!(run.suspended(), []);
    refused_with(&run.release_fault(1_320), DecisionCode::HoldReleased);
    assert_eq!(run.trading(), TradingState::Active);

    // It fires once, then follows the quote of 1210 ms to its expiry.
    run.step(1_330, Input::Timer(armed));
    assert_eq!(run.trading(), TradingState::Active);
    let Selection::Timer(next) = run.node.select(ms(2_300), false) else {
        panic!("the staleness timer is armed")
    };
    assert_eq!((next.timer_id, next.scheduled_at), (failed.timer_id, ms(2_210)));
    let outputs = run.step(2_300, Input::Timer(next));
    assert!(
        outputs.iter().any(|output| matches!(
            output,
            OutputData::HoldRequest(request)
                if request.source == Engine::Data && request.reason == Reason::Fault(Code::StaleData)
        )),
        "{outputs:?}"
    );
    run.assert_restarts_alike();
}

#[test]
fn a_rearmed_approval_timer_expires_the_request_it_missed() {
    let setup = Setup {
        each_order: true,
        ..Setup::default()
    };
    let mut run = Run::activated(setup);
    let asked = request(&run.propose("a", 1, 200));
    let due = asked.expires_at.unix_nanos() / 1_000_000;
    // Earlier timers, if any, run on time.
    while let Selection::Timer(fired) = run.node.select(ms(due - 1), false) {
        run.step(due - 1, Input::Timer(fired));
    }
    run.fail_timer(Fail::Controls, due);
    let armed = run.reconcile_listing(&[], due + 100);
    assert_eq!(armed.len(), 1);
    let outputs = run.step(due + 110, Input::Timer(armed[0]));
    assert!(
        facts(&outputs).any(|fact| matches!(fact, Fact::Approval(approval)
            if approval.request_id == asked.request_id && approval.status != ApprovalStatus::Pending)),
        "{outputs:?}"
    );
    run.assert_restarts_alike();
}

#[test]
fn a_rearmed_notification_timer_tells_the_strategy_what_waited() {
    let mut run = Run::working(Setup::default());
    run.venue_order("a", OrderEvent::Cancelled, 300);
    let told = run.script.0.borrow().told.len();
    run.fail_timer(Fail::Strategy, 301);
    let armed = run.reconcile_listing(&["b"], 310);
    assert_eq!(armed.len(), 1);
    run.step(320, Input::Timer(armed[0]));
    assert!(run.script.0.borrow().told.len() > told);
    run.assert_restarts_alike();
}

#[test]
fn each_activation_needs_the_approved_activation() {
    for audit in [false, true] {
        let setup = Setup {
            each_activation: true,
            audit,
            ..Setup::default()
        };
        let mut run = Run::new(setup);
        let mut outputs = run.step(100, Input::Lifecycle(LifecycleInput::Start));
        outputs.extend(run.session(100));
        outputs.extend(run.quote(100));
        if audit {
            outputs.extend(run.audit(true, 105));
        }
        let refused = run.activate(110);
        refused_with(&refused, DecisionCode::ReleaseStartupNotApproved);
        assert_eq!(run.trading(), TradingState::Halted, "audit {audit}");
        outputs.extend(refused);

        let asked = facts(&outputs)
            .filter_map(|fact| {
                if let Fact::Approval(approval) = fact
                    && approval.status == ApprovalStatus::Pending
                {
                    return Some(*approval);
                }
                None
            })
            .last()
            .expect("an activation request");
        run.answer(asked, true, 120);
        run.release_startup(121);
        assert_eq!(run.trading(), TradingState::Active, "audit {audit}");
    }
}

#[test]
fn a_release_names_one_hold_and_leaves_the_others() {
    let setup = Setup {
        detector: true,
        ..Setup::default()
    };
    let mut run = Run::activated(setup);
    let scope = Scope::Instrument(instrument("ACME"));
    run.operator(OperatorCommand::Halt { scope }, 200);
    let finding = HoldReason::Finding(3);
    let both = run.holds();
    assert!(
        both.contains(&HoldReason::Operator) && both.contains(&finding),
        "{both:?}"
    );

    // A reason that names no hold releases none.
    let outputs = run.release(Engine::Controls, scope, Reason::Kill, 201);
    assert!(
        facts(&outputs).any(|fact| matches!(fact, Fact::Rejected(_))),
        "{outputs:?}"
    );
    assert_eq!(run.holds(), both);

    run.release(Engine::Controls, scope, Reason::Operator, 202);
    assert_eq!(run.holds(), [finding]);
    let found = Reason::Finding {
        control: 20,
        number: Some(3),
    };
    run.release(Engine::Controls, scope, found, 203);
    assert!(run.holds().is_empty());
}

#[test]
fn a_second_venue_is_refused_and_another_venues_session_does_not_count() {
    let (controls, emitters) = controls_config(Setup::default()).issue_emitters();
    let mut state = state_config(Setup::default(), controls);
    let mut book = state.portfolio.books[0].clone();
    book.venue = ids::VenueId::new("V2").unwrap();
    state.portfolio.books.push(book);
    let strategies = vec![(common::ME, Scripted::default())];
    let refused = Production::try_new(&state, emitters, strategies, None);
    assert!(matches!(refused, Err(ProductionError::TooManyVenues)));

    let mut run = Run::new(Setup::default());
    run.step(100, Input::Lifecycle(LifecycleInput::Start));
    for (venue, connected) in [("V1", false), ("V2", true)] {
        let venue = ids::VenueId::new(venue).unwrap();
        let status = VenueFact::SessionStatus { venue, connected };
        run.step(100, Input::Venue(status));
    }
    run.quote(100);
    let outputs = run.activate(110);
    refused_with(&outputs, DecisionCode::ReleaseStartupSessionUnusable);
}

/// Each node built has its own emitter partition number, which is no part of what a turn does.
/// The state a partition saves, which leaves out its scratch buffers.
fn saved<S: Persist>(partition: &S) -> String
where
    S::Data: std::fmt::Debug,
{
    let mut data = partition.empty_data();
    partition.save(&mut data);
    format!("{data:?}")
}

/// What each of the six partitions holds.
fn partitions(run: &Run) -> [String; 6] {
    run.node.read(|state| {
        let views = state.get().views();
        [
            saved(views.data.get()),
            saved(views.strategy.get()),
            saved(views.risk.get()),
            saved(views.controls.get()),
            saved(views.execution.get()),
            saved(views.portfolio.get()),
        ]
    })
}

#[test]
fn a_failed_turn_leaves_all_six_partitions_as_committed() {
    const NAMES: [&str; 6] = ["data", "strategy", "risk", "controls", "execution", "portfolio"];
    // Each case: what is run first, the input of the turn, where it fails before it has changed
    // anything and where it fails once it has done its work.
    type Case = (fn() -> Run, fn(&mut Run) -> Input, Fail, Fail);
    let cases: [Case; 3] = [
        // An order is proposed, reserved, cleared and staged.
        (
            Run::active,
            |run| {
                run.script.0.borrow_mut().next = Some(Wish {
                    id: "a",
                    quantity: 5,
                    deadline: 9_000_000_000,
                });
                run.quote_input(300)
            },
            Fail::Data,
            Fail::Permit,
        ),
        // A fill is booked, its reservation consumed and the limits judged.
        (
            || {
                let mut run = Run::active();
                run.propose("a", 5, 200);
                run
            },
            |_| Input::Venue(VenueFact::Execution(filled("a", "exec-1", 5, 300))),
            Fail::Fill,
            Fail::Breaches,
        ),
        // An operator's halt is placed and execution hears of it.
        (
            Run::active,
            |_| {
                Input::Operator(OperatorInput {
                    command_id: CommandId::new("halt").unwrap(),
                    principal: OPERATOR,
                    expires_at: clock::Timestamp::from_unix_nanos(3_000_000_000_000),
                    command: OperatorCommand::Halt { scope: Scope::Node },
                })
            },
            Fail::Controls,
            Fail::Execution,
        ),
    ];
    let mut touched = [false; 6];
    for (prepare, input, early, late) in cases {
        let failed_at = |at| {
            let mut run = prepare();
            let input = input(&mut run);
            run.fail(at, 300, input);
            partitions(&run)
        };
        // The same turn failed before and after its work leaves the same state: the fault's own
        // hold and nothing of the turn.
        let (before, after) = (failed_at(early), failed_at(late));
        for ((name, before), after) in NAMES.iter().zip(&before).zip(&after) {
            assert_eq!(before, after, "{name} after {late:?}");
        }
        // And the comparison sees what the turn does when it is applied.
        let mut run = prepare();
        let unchanged = partitions(&run);
        let input = input(&mut run);
        run.step(300, input);
        let applied = partitions(&run);
        for ((touched, unchanged), applied) in touched.iter_mut().zip(&unchanged).zip(&applied) {
            *touched |= unchanged != applied;
        }
    }
    assert_eq!(touched, [true; 6]);
}

#[test]
fn a_whole_order_turn_allocates_nothing() {
    let mut run = Run::active();
    run.propose("a", 1, 200);
    run.script.0.borrow_mut().next = Some(Wish {
        id: "b",
        quantity: 1,
        deadline: 9_000_000_000,
    });
    let quote = data::quote(run.quotes + 1, 201 * 1_000_000, "10", "10");
    let received = ReceivedInput {
        turn: TurnId::new(RecordSeq::BEFORE_FIRST.checked_add(100_000).unwrap()).unwrap(),
        now: ms(201),
        source: SourceTag::new(1),
        source_key: None,
        input: Input::Market(MarketData::Observation(quote)),
    };
    let allocated = allocation_counter::measure(|| {
        let candidate = run.node.step(&received, &mut run.chain);
        assert_eq!(candidate.disposition(), Disposition::Applied);
        candidate.commit();
    });
    assert_eq!(allocated.count_total, 0);
    assert_eq!(run.status("b"), Some(Status::PendingNew));
}

const SAVED_STREAM: StreamId = StreamId::new([1; 16]);
const SAVED_MANIFEST: ManifestId = ManifestId::new([2; 16]);

/// A node with something in every risk and controls table: reservations, a booked fill, usage,
/// a detector's finding and its hold, a granted and a pending approval and a released hold.
fn busy() -> (Setup, Run) {
    let setup = Setup {
        each_order: true,
        detector: true,
        ..Setup::default()
    };
    let mut run = Run::activated(setup);
    // The detector halted the instrument at the first hold it heard of.
    run.release(
        Engine::Controls,
        Scope::Instrument(instrument("ACME")),
        Reason::Finding {
            control: 20,
            number: Some(3),
        },
        150,
    );
    let first = request(&run.propose("a", 5, 200));
    run.answer(first, true, 201);
    run.fill("a", "exec-1", 2, 202);
    run.propose("b", 1, 203);
    // Of the other account, so that the pending request stays.
    let scope = Scope::Account(other_account());
    run.operator(OperatorCommand::Halt { scope }, 204);
    (setup, run)
}

fn codec() -> Codec {
    Codec::new(Limits::new(64, 64 * 1024, 256 * 1024).unwrap())
}

fn document(node: &Node<ProductionChain>) -> Vec<u8> {
    let mut data = node.empty_data();
    let snapshot = node.snapshot(SAVED_STREAM, SAVED_MANIFEST, &mut data).unwrap();
    let mut bytes = vec![0; codec().limits().snapshot_bytes()];
    let len = codec().encode_snapshot(&snapshot, &mut bytes).unwrap();
    bytes.truncate(len);
    bytes
}

fn json<S: Persist>(partition: &S) -> serde_json::Value {
    let mut data = partition.empty_data();
    partition.save(&mut data);
    serde_json::to_value(&data).unwrap()
}

/// Whether `partition` takes `saved`, which must at least not read back as something else.
fn takes<S: Persist>(partition: &mut S, saved: &serde_json::Value) -> bool {
    serde_json::from_str::<S::Data>(&saved.to_string()).is_ok_and(|data| partition.restore(&data).is_ok())
}

/// A partition's `Debug` text without its identity and the buffers it only works in.
fn tables(partition: &ControlsState) -> String {
    let text = format!("{partition:?}");
    let (head, tail) = text.split_once("partition: ").expect("the field");
    let (_, rest) = tail.split_once(", ").expect("a field after it");
    let (kept, _) = rest.split_once("outcomes: ").expect("the scratch buffer");
    let (_, counter) = rest.split_once("next_finding: ").expect("the counter");
    let (counter, _) = counter.split_once(", ").expect("a field after it");
    format!("{head}{kept}{counter}")
}

fn fresh_risk() -> RiskState {
    RiskState::try_new(&risk_config()).unwrap()
}

fn fresh_controls(setup: Setup) -> ControlsState {
    let (config, _) = controls_config(setup).issue_emitters();
    ControlsState::try_new(&config).unwrap()
}

#[test]
fn a_restored_partition_equals_the_saved_one_in_every_table() {
    let (setup, run) = busy();
    run.node.read(|state| {
        let views = state.get().views();
        let (risk, controls) = (views.risk.get(), views.controls.get());
        assert!(risk.reservations().len() == 2 && risk.positions().len() == 1);
        assert!(controls.approvals().count() == 2 && controls.holds().count() == 1);

        let mut restored = fresh_risk();
        let mut data = risk.empty_data();
        risk.save(&mut data);
        let read = serde_json::from_str(&serde_json::to_string(&data).unwrap()).unwrap();
        let allocated = allocation_counter::measure(|| {
            risk.save(&mut data);
            Persist::restore(&mut restored, &read).unwrap();
        });
        assert_eq!(allocated.count_total, 0);
        assert_eq!(format!("{restored:?}"), format!("{risk:?}"));

        let mut restored = fresh_controls(setup);
        let mut data = controls.empty_data();
        controls.save(&mut data);
        let read = serde_json::from_str(&serde_json::to_string(&data).unwrap()).unwrap();
        let allocated = allocation_counter::measure(|| {
            controls.save(&mut data);
            Persist::restore(&mut restored, &read).unwrap();
        });
        assert_eq!(allocated.count_total, 0);
        assert_eq!(tables(&restored), tables(controls));
    });
}

#[test]
fn equal_states_save_to_equal_bytes() {
    // Two processes: their emitters have different identities, which are not saved.
    let (_, first) = busy();
    let (_, second) = busy();
    assert_eq!(document(&first.node), document(&second.node));
}

#[test]
fn a_restored_partition_takes_its_own_configurations_emitters_alone() {
    let (config, mut own) = controls_config(Setup::default()).issue_emitters();
    let (_, mut other) = controls_config(Setup::default()).issue_emitters();
    let (own, other) = (own.take_strategy().unwrap(), other.take_strategy().unwrap());
    let ask = |emitter: &controls_engine::Emitter| {
        emitter.request(
            RiskScope::Node,
            HoldReason::Strategy,
            Restriction::Halt,
            ReleaseRule::Operator,
        )
    };
    let mut saved_from = ControlsState::try_new(&config).unwrap();
    saved_from.place(&own, ask(&own), ms(1)).unwrap();
    let mut restored = ControlsState::try_new(&config).unwrap();
    assert!(takes(&mut restored, &json(&saved_from)));
    assert_eq!(
        restored.place(&other, ask(&other), ms(2)),
        Err(PlaceError::ForeignEmitter)
    );
    assert!(restored.place(&own, ask(&own), ms(2)).is_ok());
}

/// A name for a change to a saved document, and the change.
type Change<'a> = (&'a str, &'a dyn Fn(&mut serde_json::Value));

/// Each change must be refused; the unchanged document is taken.
fn all_refused<S: Persist>(saved: &serde_json::Value, mut fresh: impl FnMut() -> S, changes: &[Change<'_>]) {
    assert!(takes(&mut fresh(), saved));
    for (what, change) in changes {
        let mut changed = saved.clone();
        change(&mut changed);
        assert!(!takes(&mut fresh(), &changed), "{what}");
    }
}

fn items(value: &mut serde_json::Value) -> &mut Vec<serde_json::Value> {
    value.as_array_mut().expect("a list")
}

/// Repeats the first item until there are `len`.
fn grow(value: &mut serde_json::Value, len: usize) {
    let list = items(value);
    let first = list[0].clone();
    list.resize(len, first);
}

#[test]
fn a_saved_risk_state_of_another_version_shape_or_size_is_refused() {
    let (_, run) = busy();
    let saved = run.node.read(|state| json(state.get().views().risk.get()));
    all_refused(
        &saved,
        fresh_risk,
        &[
            ("unknown version", &|v| v["version"] = 2.into()),
            ("unknown field", &|v| v["extra"] = 1.into()),
            ("missing field", &|v| {
                v.as_object_mut().unwrap().remove("positions");
            }),
            ("no window", &|v| items(&mut v["windows"]).clear()),
            ("another window", &|v| {
                v["windows"][0]["scope"] = serde_json::json!({"strategy": 1});
            }),
            ("reservations", &|v| grow(&mut v["reservations"], 9)),
            ("totals", &|v| grow(&mut v["positions"], 9)),
            ("admissions", &|v| grow(&mut v["windows"][0]["entries"], 33)),
            ("a repeated order", &|v| grow(&mut v["reservations"], 3)),
            ("a generation not given out", &|v| v["next_generation"] = 0.into()),
        ],
    );
}

#[test]
fn a_saved_controls_state_of_another_version_shape_or_size_is_refused() {
    let (setup, run) = busy();
    let saved = run.node.read(|state| json(state.get().views().controls.get()));
    all_refused(
        &saved,
        || fresh_controls(setup),
        &[
            ("unknown version", &|v| v["version"] = 4.into()),
            ("the version before the stream remembered its start", &|v| {
                v["version"] = 1.into()
            }),
            ("the version before the commands taken", &|v| {
                v["version"] = 2.into()
            }),
            ("missing commands", &|v| {
                v["state"].as_object_mut().unwrap().remove("commands");
            }),
            ("commands", &|v| grow(&mut v["state"]["commands"], 65)),
            ("unknown field", &|v| v["state"]["extra"] = 1.into()),
            ("missing start-up release", &|v| {
                v["state"].as_object_mut().unwrap().remove("startup_released");
            }),
            ("missing field", &|v| {
                v["state"].as_object_mut().unwrap().remove("approvals");
            }),
            ("a control short", &|v| {
                items(&mut v["state"]["last_runs"]).pop();
            }),
            ("holds", &|v| grow(&mut v["state"]["holds"]["slots"], 11)),
            ("approvals", &|v| grow(&mut v["state"]["approvals"], 5)),
            ("detector bytes", &|v| {
                grow(&mut v["state"]["detectors"][0]["state"], 2)
            }),
            ("a repeated approval", &|v| {
                let first = v["state"]["approvals"][0].clone();
                v["state"]["approvals"][1] = first;
            }),
            ("a number not given out", &|v| {
                v["state"]["next_approval"] = 0.into()
            }),
        ],
    );
}

#[test]
fn a_restored_node_goes_on_alike_and_allocates_nothing_in_a_turn() {
    let (setup, mut live) = busy();
    let bytes = document(&live.node);
    let mut scratch = vec![0; bytes.len()];
    let snapshot = decode_snapshot::<node::NodeData<ProductionChain>>(codec(), &bytes, &mut scratch).unwrap();
    let mut restored = Run {
        turns: live.turns,
        quotes: live.quotes,
        reports: live.reports,
        commands: live.commands,
        ..Run::new(setup)
    };
    let allocated = allocation_counter::measure(|| {
        restored
            .node
            .restore(SAVED_STREAM, SAVED_MANIFEST, &snapshot)
            .unwrap();
    });
    assert_eq!(allocated.count_total, 0);
    assert_eq!(document(&restored.node), bytes);

    let inputs = [
        Input::Lifecycle(LifecycleInput::Start),
        live.quote_input(301),
        Input::Operator(OperatorInput {
            command_id: CommandId::new("op-2").unwrap(),
            principal: OPERATOR,
            expires_at: clock::Timestamp::from_unix_nanos(3_000_000_000_000),
            command: OperatorCommand::Kill { scope: Scope::Node },
        }),
        Input::Lifecycle(LifecycleInput::SweepContinue),
    ];
    for (at, input) in (300..).zip(inputs) {
        let turn = restored.turns + 1;
        let received = ReceivedInput {
            turn: TurnId::new(RecordSeq::BEFORE_FIRST.checked_add(turn * 100).unwrap()).unwrap(),
            now: ms(at),
            source: SourceTag::new(1),
            source_key: None,
            input: input.clone(),
        };
        let allocated = allocation_counter::measure(|| {
            restored.node.step(&received, &mut restored.chain).commit();
        });
        assert_eq!(allocated.count_total, 0, "{input:?}");
        restored.turns = turn;
        live.apply(SourceTag::new(1), at, input);
    }
    assert_eq!(document(&restored.node), document(&live.node));
}

/// The two interruptions a started node halts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Interruption {
    Session,
    Gap,
}

impl Interruption {
    fn reason(self) -> Reason {
        match self {
            Self::Session => Reason::SessionLost,
            Self::Gap => Reason::IngressGap,
        }
    }

    fn strike(self, run: &mut Run, now: i64) -> Outputs {
        match self {
            Self::Session => run.venue_session("V1", false, now),
            Self::Gap => {
                let source = SourceTag::new(1);
                run.step(now, Input::Lifecycle(LifecycleInput::IngressGap { source }))
            }
        }
    }

    fn release(self, run: &mut Run, now: i64) -> Outputs {
        run.release(Engine::Kernel, Scope::Node, self.reason(), now)
    }
}

impl Run {
    fn venue_session(&mut self, venue: &str, connected: bool, now: i64) -> Outputs {
        let venue = ids::VenueId::new(venue).unwrap();
        self.step(now, Input::Venue(VenueFact::SessionStatus { venue, connected }))
    }

    fn reconcile(&mut self, now: i64) {
        self.report(account(), 0, 1_000, now);
        self.report(other_account(), 0, 1_000, now + 1);
    }

    fn venue_order(&mut self, id: &str, event: OrderEvent, now: i64) {
        let fact = VenueFact::Order {
            scope: account(),
            client_order_id: ClientOrderId::new(id).unwrap(),
            event,
        };
        self.step(now, Input::Venue(fact));
    }

    /// The timer due at `now`, whose turn is made to fail at `at`; it stays suspended.
    fn fail_timer(&mut self, at: Fail, now: i64) -> TimerFired {
        let Selection::Timer(fired) = self.node.select(ms(now), false) else {
            panic!("a timer is due")
        };
        self.fail(at, now, Input::Timer(fired));
        assert_eq!(self.suspended(), [fired.timer_id]);
        fired
    }

    fn suspended(&self) -> Vec<TimerId> {
        self.node.read(|state| {
            let views = state.get().views();
            let held = views.kernel.get().timers.iter().filter(|entry| entry.suspended);
            held.map(|entry| entry.timer.timer_id).collect()
        })
    }

    /// Both accounts reconciled at `now`; the firings the turns armed again.
    fn reconcile_listing(&mut self, listed: &[&str], now: i64) -> Vec<TimerFired> {
        let mut outputs = self.report(other_account(), 0, 1_000, now);
        assert_eq!(rearmed(&outputs), [], "one account is not enough");
        outputs = self.listing(listed, now + 1).1;
        rearmed(&outputs)
    }

    /// A restart from genesis, and one from a snapshot at every turn end, reach this state.
    fn assert_restarts_alike(&self) {
        let expected = document(&self.node);
        assert_eq!(document(&self.restart().node), expected);
        for end in 1..=self.log.len() {
            let mut before = Run::new(self.setup);
            before.log = self.log[..end].to_vec();
            let bytes = document(&before.restart().node);
            let mut scratch = vec![0; bytes.len()];
            let snapshot =
                decode_snapshot::<node::NodeData<ProductionChain>>(codec(), &bytes, &mut scratch).unwrap();
            let mut after = Run::new(self.setup);
            after.turns = u64::try_from(end).unwrap();
            after
                .node
                .restore(SAVED_STREAM, SAVED_MANIFEST, &snapshot)
                .unwrap();
            for (now, source, input, wish, fail) in &self.log[end..] {
                after.script.0.borrow_mut().next = *wish;
                after.chain.fail = *fail;
                after.apply(*source, *now, input.clone());
            }
            assert_eq!(document(&after.node), expected, "snapshot after turn {end}");
        }
    }
}

fn halted_for(run: &Run, interruption: Interruption) -> bool {
    let reason = match interruption {
        Interruption::Session => HoldReason::SessionLost,
        Interruption::Gap => HoldReason::IngressGap,
    };
    run.trading() == TradingState::Halted && run.holds().contains(&reason)
}

#[test]
fn a_lost_session_or_a_gap_halts_new_exposure_and_lets_a_cancel_pass() {
    for interruption in [Interruption::Session, Interruption::Gap] {
        let mut run = Run::active();
        let place = command(&run.propose("a", 1, 200));
        assert_eq!(guarded(&run, &place, 200, false), Ok(()));

        interruption.strike(&mut run, 205);
        assert!(halted_for(&run, interruption), "{interruption:?}");
        assert_eq!(guarded(&run, &place, 205, false), Err(Code::TradingHalted));
        let proposed = run.propose("b", 1, 210);
        assert!(commands(&proposed).is_empty(), "{proposed:?}");
        let cancel = OperatorCommand::Cancel {
            client_order_id: ClientOrderId::new("a").unwrap(),
        };
        let cancel = command(&run.operator(cancel, 215));
        assert!(matches!(cancel, CommandData::Cancel { .. }));
        assert_eq!(guarded(&run, &cancel, 215, false), Ok(()));
        run.assert_restarts_alike();
    }
}

#[test]
fn a_lost_session_is_released_only_on_a_reconciliation_asked_for_after_the_reconnect() {
    let session = Interruption::Session;
    let mut run = Run::active();
    let place = command(&run.propose("a", 1, 200));
    session.strike(&mut run, 205);
    run.venue_order("a", OrderEvent::Acknowledged, 206);

    // Neither another venue's session nor the audit log's says anything of this one.
    run.venue_session("V2", true, 207);
    run.audit(true, 208);
    // Reconciliation alone is not enough without the session.
    run.reconcile(210);
    refused_with(
        &session.release(&mut run, 212),
        DecisionCode::ReleaseSessionNotRestored,
    );

    // Asked for before the reconnect, though observed and ended after it.
    let (first, _) = run.ask_report(account(), 220);
    let (second, _) = run.ask_report(other_account(), 220);
    run.venue_session("V1", true, 221);
    // A reconnect alone releases nothing.
    let refused = DecisionCode::ReleaseInterruptionNotReconciled;
    refused_with(&session.release(&mut run, 222), refused);
    run.answer_report(first, account(), 0, 1_000, &[], 223, Completeness::ALL, 223);
    run.answer_report(
        second,
        other_account(),
        0,
        1_000,
        &[],
        223,
        Completeness::ALL,
        223,
    );
    refused_with(&session.release(&mut run, 224), refused);

    // A second loss after the reconnect starts over.
    run.reconcile(230);
    session.strike(&mut run, 240);
    refused_with(
        &session.release(&mut run, 241),
        DecisionCode::ReleaseSessionNotRestored,
    );
    run.venue_session("V1", true, 242);
    refused_with(&session.release(&mut run, 243), refused);
    // Another venue's loss does not.
    run.reconcile(250);
    run.venue_session("V2", false, 252);
    assert!(halted_for(&run, session));
    run.assert_restarts_alike();

    refused_with(&session.release(&mut run, 260), DecisionCode::HoldReleased);
    assert_eq!(run.trading(), TradingState::Active);
    assert_eq!(guarded(&run, &place, 260, false), Err(Code::StaleClearance));
    run.assert_restarts_alike();
}

#[test]
fn a_gap_is_released_only_on_a_reconciliation_asked_for_after_the_last_gap() {
    let gap = Interruption::Gap;
    let refused = DecisionCode::ReleaseInterruptionNotReconciled;
    let mut run = Run::active();
    run.propose("a", 1, 200);
    let (first, _) = run.ask_report(account(), 201);
    let (second, _) = run.ask_report(other_account(), 201);
    gap.strike(&mut run, 205);
    run.answer_report(first, account(), 0, 1_000, &[], 206, Completeness::ALL, 206);
    run.answer_report(
        second,
        other_account(),
        0,
        1_000,
        &[],
        206,
        Completeness::ALL,
        206,
    );
    run.venue_session("V1", true, 207);
    run.venue_session("V2", true, 207);
    refused_with(&gap.release(&mut run, 208), refused);

    // The place has had no answer: its outcome is unknown.
    run.reconcile(210);
    refused_with(&gap.release(&mut run, 212), refused);
    run.venue_order("a", OrderEvent::Acknowledged, 213);

    run.reconcile(220);
    gap.strike(&mut run, 230);
    refused_with(&gap.release(&mut run, 231), refused);
    run.reconcile(240);
    run.assert_restarts_alike();

    refused_with(&gap.release(&mut run, 250), DecisionCode::HoldReleased);
    assert_eq!(run.trading(), TradingState::Active);
    run.assert_restarts_alike();
}

#[test]
fn a_reconciliation_asked_for_at_the_reading_of_the_interruption_does_not_count() {
    for interruption in [Interruption::Session, Interruption::Gap] {
        let mut run = Run::active();
        interruption.strike(&mut run, 200);
        if interruption == Interruption::Session {
            run.venue_session("V1", true, 200);
        }
        // Asked for at that reading, in later turns, and answered at the next one.
        let (first, _) = run.ask_report(account(), 200);
        let (second, _) = run.ask_report(other_account(), 200);
        run.answer_report(first, account(), 0, 1_000, &[], 201, Completeness::ALL, 201);
        run.answer_report(
            second,
            other_account(),
            0,
            1_000,
            &[],
            201,
            Completeness::ALL,
            201,
        );
        refused_with(
            &interruption.release(&mut run, 201),
            DecisionCode::ReleaseInterruptionNotReconciled,
        );

        run.report(account(), 0, 1_000, 201);
        run.report(other_account(), 0, 1_000, 201);
        refused_with(&interruption.release(&mut run, 202), DecisionCode::HoldReleased);
        assert_eq!(run.trading(), TradingState::Active, "{interruption:?}");
    }
}

#[test]
fn a_restart_keeps_the_hold_and_forgets_the_reconnect() {
    let session = Interruption::Session;
    let mut run = Run::active();
    session.strike(&mut run, 200);
    run.venue_session("V1", true, 201);
    run.reconcile(210);

    let mut run = run.restart();
    run.step(300, Input::Lifecycle(LifecycleInput::Start));
    assert!(halted_for(&run, session));
    refused_with(
        &session.release(&mut run, 301),
        DecisionCode::ReleaseSessionNotRestored,
    );
}

/// One command of `principal`, and the record of its refusal if there is one.
fn command_by(
    run: &mut Run,
    principal: PrincipalTag,
    command: OperatorCommand,
    now: i64,
) -> (Outputs, Option<RequiredRole>) {
    let command_id = CommandId::new(format!("by-{now}")).unwrap();
    let input = OperatorInput {
        command_id,
        principal,
        expires_at: clock::Timestamp::from_unix_nanos(3_000_000_000_000),
        command,
    };
    let outputs = run.step(now, Input::Operator(input));
    let refusals: Vec<RequiredRole> = facts(&outputs)
        .filter_map(|fact| {
            let Fact::OperatorRefused {
                refusal: OperatorRefusal::MissingRole(missing),
                ..
            } = fact
            else {
                return None;
            };
            let record = Fact::OperatorRefused {
                command_id,
                principal,
                command,
                refusal: OperatorRefusal::MissingRole(*missing),
            };
            assert_eq!(fact, &record);
            Some(*missing)
        })
        .collect();
    assert!(refusals.len() <= 1, "{outputs:?}");
    (outputs, refusals.first().copied())
}

#[test]
fn a_cancel_needs_the_halt_and_cancel_role_in_its_orders_scope() {
    let mut run = Run::active();
    run.propose("a", 1, 200);
    let cancel = |id| OperatorCommand::Cancel {
        client_order_id: ClientOrderId::new(id).unwrap(),
    };
    let before = run.status("a");
    // No role at all, the wrong role in scope, the role elsewhere, and nobody.
    for (principal, now) in [
        (APPROVER, 201),
        (DESK, 202),
        (ELSEWHERE, 203),
        (PrincipalTag(99), 204),
    ] {
        let (outputs, refused) = command_by(&mut run, principal, cancel("a"), now);
        assert_eq!(refused, Some(RequiredRole::HaltCancel), "{principal:?}");
        assert!(commands(&outputs).is_empty(), "{principal:?}");
        assert_eq!(run.status("a"), before);
    }
    // An order nobody knows is in no narrower scope than the node.
    let (_, refused) = command_by(&mut run, HALTER, cancel("unknown"), 205);
    assert_eq!(refused, Some(RequiredRole::HaltCancel));

    let (outputs, refused) = command_by(&mut run, HALTER, cancel("a"), 206);
    assert_eq!(refused, None);
    assert!(matches!(commands(&outputs)[..], [CommandData::Cancel { .. }]));
}

#[test]
fn a_reconciliation_needs_a_release_or_halt_role_at_its_account() {
    let mut run = Run::active();
    let reconcile = |scope| OperatorCommand::Reconcile { scope };
    let asked = |outputs: &Outputs| facts(outputs).any(|fact| matches!(fact, Fact::VenueQuery(_)));
    for (principal, now) in [(APPROVER, 201), (DESK, 202), (HALTER, 203), (ELSEWHERE, 204)] {
        let (outputs, refused) = command_by(&mut run, principal, reconcile(account()), now);
        assert_eq!(
            refused,
            Some(RequiredRole::ReleaseHoldOrHaltCancel),
            "{principal:?}"
        );
        assert!(!asked(&outputs), "{principal:?}: {outputs:?}");
    }
    // The release role outside its account.
    let (outputs, refused) = command_by(&mut run, RELEASER, reconcile(other_account()), 205);
    assert_eq!(refused, Some(RequiredRole::ReleaseHoldOrHaltCancel));
    assert!(!asked(&outputs), "{outputs:?}");
    // Either role alone, at its account.
    for (principal, scope, now) in [(ELSEWHERE, other_account(), 206), (RELEASER, account(), 207)] {
        let (outputs, refused) = command_by(&mut run, principal, reconcile(scope), now);
        assert_eq!(refused, None, "{principal:?}");
        assert!(asked(&outputs), "{principal:?}: {outputs:?}");
    }
}

#[test]
fn halts_kills_and_releases_record_the_role_that_was_missing() {
    let mut run = Run::active();
    let acme = Scope::Instrument(instrument("ACME"));
    let halt = |scope| OperatorCommand::Halt { scope };
    let kill = |scope| OperatorCommand::Kill { scope };
    let release = |scope| OperatorCommand::ReleaseHold {
        source: Engine::Controls,
        scope,
        reason: Reason::Operator,
    };
    let held = |run: &Run| {
        run.node.read(|state| {
            let controls = state.get().views().controls;
            controls.get().holds().count()
        })
    };
    let none = held(&run);
    let refusals = [
        (DESK, halt(acme), RequiredRole::HaltCancel),
        (HALTER, halt(Scope::Node), RequiredRole::HaltCancel),
        (DESK, kill(acme), RequiredRole::HaltCancel),
        (HALTER, kill(Scope::Node), RequiredRole::HaltCancel),
    ];
    for ((principal, command, missing), now) in refusals.into_iter().zip(201..) {
        let (_, refused) = command_by(&mut run, principal, command, now);
        assert_eq!(refused, Some(missing), "{principal:?} {command:?}");
        assert_eq!(held(&run), none);
    }

    assert_eq!(command_by(&mut run, HALTER, kill(acme), 210).1, None);
    assert_eq!(command_by(&mut run, HALTER, halt(acme), 211).1, None);
    assert_eq!(held(&run), none + 2);

    // The halt's release: the role elsewhere, no release role, then the release role in scope.
    for (principal, scope, now) in [(HALTER, acme, 212), (DESK, Scope::Node, 213)] {
        let (_, refused) = command_by(&mut run, principal, release(scope), now);
        assert_eq!(refused, Some(RequiredRole::ReleaseHold), "{principal:?}");
        assert_eq!(held(&run), none + 2);
    }
    assert_eq!(command_by(&mut run, DESK, release(acme), 214).1, None);
    assert_eq!(held(&run), none + 1);
}

impl Run {
    /// The trading state at ACME.
    fn instrument_trading(&self) -> TradingState {
        self.node.read(|state| {
            let controls = state.get().views().controls;
            controls.get().state_at(RiskScope::Instrument(instrument("ACME")))
        })
    }

    /// No input arrives until `now`: every timer due by then fires on time.
    fn silent_until(&mut self, now: i64) -> Outputs {
        let mut outputs = Outputs::new();
        while let Selection::Timer(fired) = self.node.select(ms(now), false) {
            let due = (fired.scheduled_at.unix_nanos() + 999_999) / 1_000_000;
            outputs.extend(self.step(due, Input::Timer(fired)));
        }
        outputs
    }

    /// The next bar of ACME from `source`, closing at `close`.
    fn bar(&mut self, source: u16, sequence: u64, close: i64) -> Outputs {
        self.step_from(
            SourceTag::new(source),
            close,
            Input::Market(MarketData::Observation(bar(source, 1, sequence, close))),
        )
    }
}

fn bar(source: u16, generation: u32, sequence: u64, close: i64) -> data_engine::Observation {
    let at = close * 1_000_000;
    let price = data::price("10");
    let bar = market_data::Bar::new(
        data::header(source, at, at),
        data::at((close - chain::BAR_MS) * 1_000_000),
        price,
        price,
        price,
        price,
        money::Size::ZERO,
    );
    let value = data_engine::Value::Bar(bar, data_engine::BarInterval(1));
    data::record(value, generation, sequence)
}

/// Quotes that age out after 300 ms, in the calendar that closes from 3000 to 6000.
fn short_lived() -> Setup {
    Setup {
        sessions: true,
        quote_max_age_ms: Some(300),
        ..Setup::default()
    }
}

fn released_by_condition(outputs: &Outputs) -> bool {
    decisions(outputs).contains(&DecisionCode::HoldReleased)
}

#[test]
fn a_stale_quote_halts_its_instrument_and_the_next_eligible_quote_clears_it() {
    let mut run = Run::activated(short_lived());
    run.silent_until(500);
    assert_eq!(run.instrument_trading(), TradingState::Halted);

    // The release is in the turn of the quote that caused it.
    let cleared = run.quote(600);
    assert!(released_by_condition(&cleared), "{cleared:?}");
    assert!(
        facts(&cleared).any(|fact| matches!(fact, Fact::Data(node::DataFact::Admitted(_)))),
        "{cleared:?}"
    );
    assert_eq!(run.instrument_trading(), TradingState::Active);
    run.assert_restarts_alike();
}

#[test]
fn a_closed_session_clears_a_stale_hold_and_reopening_judges_the_age_again() {
    let mut run = Run::activated(short_lived());
    run.silent_until(500);
    assert_eq!(run.instrument_trading(), TradingState::Halted);

    let closing = run.silent_until(3_000);
    assert!(released_by_condition(&closing), "{closing:?}");
    assert_eq!(run.instrument_trading(), TradingState::Active);

    run.silent_until(6_000);
    assert_eq!(run.instrument_trading(), TradingState::Halted);
    run.quote(6_100);
    assert_eq!(run.instrument_trading(), TradingState::Active);
    run.assert_restarts_alike();
}

#[test]
fn a_gap_or_a_conflict_hold_outlasts_good_quotes_and_a_closed_session() {
    for conflict in [false, true] {
        let mut run = Run::activated(short_lived());
        if conflict {
            // The last accepted sequence again, with another price.
            let other = data::quote(run.quotes, 200 * 1_000_000, "11", "11");
            run.step(200, Input::Market(MarketData::Observation(other)));
        } else {
            run.quotes += 5;
            run.quote(200);
        }
        assert_eq!(run.instrument_trading(), TradingState::Halted);
        let held = run.holds();

        let next = run.quote(300);
        assert!(!released_by_condition(&next), "{next:?}");
        assert_eq!(run.holds(), held, "conflict: {conflict}");
        run.silent_until(3_000);
        assert_eq!(run.holds(), held, "conflict: {conflict}");
        assert_eq!(run.instrument_trading(), TradingState::Halted);
        run.assert_restarts_alike();
    }
}

#[test]
fn a_missed_bar_hold_outlasts_later_bars_a_recovery_and_a_close_until_an_operator_releases_it() {
    let setup = Setup {
        sessions: true,
        bars: true,
        ..Setup::default()
    };
    let mut run = Run::activated(setup);
    let [first, second] = chain::BARS;
    run.bar(first, 1, 500);
    run.bar(second, 1, 500);
    run.bar(second, 2, 1_000);
    let missed = run.silent_until(1_000 + chain::BAR_GRACE_MS);
    assert_eq!(run.instrument_trading(), TradingState::Halted);
    let held = run.holds();
    let named = facts(&missed)
        .find_map(|fact| {
            if let Fact::Hold(change) = fact {
                return Some(change.hold);
            }
            None
        })
        .unwrap();

    // The late bar, the one after it and a recovery release nothing.
    run.bar(first, 2, 1_000);
    run.bar(first, 3, 1_500);
    run.bar(second, 3, 1_500);
    run.bar(second, 4, 2_000);
    let recovered = run.step_from(
        SourceTag::new(first),
        2_000,
        Input::Market(MarketData::Recovery(bar(first, 2, 1, 2_000))),
    );
    assert!(!released_by_condition(&recovered), "{recovered:?}");
    assert_eq!(run.holds(), held);
    let closing = run.silent_until(3_000);
    assert!(!released_by_condition(&closing), "{closing:?}");
    assert_eq!(run.instrument_trading(), TradingState::Halted);

    let release = OperatorCommand::ReleaseHold {
        source: named.source,
        scope: named.scope,
        reason: named.reason,
    };
    assert_eq!(command_by(&mut run, DESK, release, 3_100).1, None);
    assert_eq!(run.instrument_trading(), TradingState::Active);
    run.assert_restarts_alike();
}

/// A bar of ACME that closed at `close` and reached the node at `received`, both in milliseconds.
fn late_bar(
    source: u16,
    generation: u32,
    sequence: u64,
    close: i64,
    received: i64,
) -> data_engine::Observation {
    let mut observation = bar(source, generation, sequence, close);
    let data_engine::Value::Bar(held, interval) = observation.value else {
        unreachable!("a bar");
    };
    let header = data::header(source, close * 1_000_000, received * 1_000_000);
    observation.value = data_engine::Value::Bar(
        market_data::Bar::new(
            header,
            held.open_time,
            held.open,
            held.high,
            held.low,
            held.close,
            held.volume,
        ),
        interval,
    );
    observation
}

fn bars_setup() -> Setup {
    Setup {
        sessions: true,
        bars: true,
        ..Setup::default()
    }
}

#[test]
fn a_missed_bar_during_startup_gives_one_notice_until_the_hold_is_released() {
    let mut run = Run::new(bars_setup());
    run.start(100);
    let [source, other] = chain::BARS;
    run.bar(source, 1, 500);
    run.bar(other, 1, 500);
    run.bar(other, 2, 1_000);
    assert_eq!(run.trading(), TradingState::Halted);
    let missed = run.silent_until(1_000 + chain::BAR_GRACE_MS);
    let reason = Reason::Finding {
        control: 4,
        number: Some(3),
    };
    let scope = Scope::Instrument(instrument("ACME"));
    let placed = node::Notice {
        source: Engine::Controls,
        severity: node::Severity::Critical,
        code: Code::HoldPlaced,
        hold_reason: Some(reason),
        scope,
        correlation: node::Correlation::default(),
    };
    assert_eq!(notices(&missed), [placed]);

    // Repair the stream so a second miss requests the same, still active hold.
    let recovery = Input::Market(MarketData::Recovery(late_bar(source, 2, 2, 1_000, 1_300)));
    let repaired = run.step_from(SourceTag::new(source), 1_300, recovery);
    assert_eq!(cleared(&repaired), [data_engine::Defects::MISSING_BAR]);
    run.bar(other, 3, 1_500);
    let again = run.silent_until(1_500 + chain::BAR_GRACE_MS);
    assert!(facts(&again).any(|fact| matches!(fact, Fact::Hold(_))));
    assert!(notices(&again).is_empty(), "{again:?}");
    let released = run.release(Engine::Controls, scope, reason, 1_700);
    assert_eq!(
        notices(&released),
        [node::Notice {
            code: Code::HoldReleased,
            severity: node::Severity::Info,
            ..placed
        }]
    );
    assert_eq!(run.trading(), TradingState::Halted);
    assert_eq!(run.restart().emitted, run.emitted);
}

/// What a recovery cleared, from the facts of its turn.
fn cleared(outputs: &Outputs) -> Vec<data_engine::Defects> {
    facts(outputs)
        .filter_map(|fact| {
            if let Fact::Data(node::DataFact::Recovered(recovered)) = fact {
                return Some(recovered.cleared);
            }
            None
        })
        .collect()
}

#[test]
fn a_stream_that_starts_with_history_hands_the_strategy_bars_that_are_not_current_and_then_a_current_one() {
    // The node starts after three expected bars have closed.
    let mut run = Run::new(bars_setup());
    run.start(1_600);
    run.activate(1_610);
    let held = run.holds();
    let (source, now) = (chain::BARS[0], 1_700);
    let at = SourceTag::new(source);

    // What the client sends: the bars the stream lacks, oldest first, the newest as the
    // recovery of the next generation, all received at the start; then the next bar when it is
    // due, in that generation.
    for (sequence, close) in [(1, 500), (2, 1_000)] {
        let input = Input::Market(MarketData::Observation(late_bar(source, 1, sequence, close, now)));
        run.step_from(at, now, input);
    }
    let recovery = Input::Market(MarketData::Recovery(late_bar(source, 2, 3, 1_500, now)));
    let recovered = run.step_from(at, now, recovery);
    let next = Input::Market(MarketData::Observation(late_bar(source, 2, 4, 2_000, 2_000)));
    run.step_from(at, 2_000, next);

    use data_engine::Freshness::{Current, Stale};
    assert_eq!(run.script.0.borrow().bars_seen, [Stale, Stale, Current, Current]);
    // A strategy with a window takes every admitted bar into it, and its first decision, on the
    // first current bar, is made from the window the history filled; nothing was decided before.
    let ms = |close: i64| close * 1_000_000;
    assert_eq!(
        run.script.0.borrow().decided,
        [
            vec![ms(500), ms(1_000), ms(1_500)],
            vec![ms(500), ms(1_000), ms(1_500), ms(2_000)]
        ]
    );
    // The recovery cleared the missed bars; the hold they placed is the operator's to release.
    assert_eq!(cleared(&recovered), [data_engine::Defects::MISSING_BAR]);
    assert_eq!(run.instrument_trading(), TradingState::Halted);
    assert_eq!(run.holds(), held);
    run.assert_restarts_alike();
}

#[test]
fn a_bar_repaired_before_the_next_one_clears_the_stream_and_leaves_the_hold() {
    let mut run = Run::activated(bars_setup());
    let (source, other) = (chain::BARS[0], chain::BARS[1]);
    let at = SourceTag::new(source);
    run.bar(source, 1, 500);
    run.bar(other, 1, 500);
    // The bar closing at 1000 is not delivered: the stream is defective and held.
    run.bar(other, 2, 1_000);
    run.silent_until(1_000 + chain::BAR_GRACE_MS);
    assert_eq!(run.instrument_trading(), TradingState::Halted);
    let held = run.holds();

    // Before the bar of 1500 the client sends the missed one as the next generation's baseline,
    // then the bar of 1500 in that generation.
    let baseline = Input::Market(MarketData::Recovery(late_bar(source, 2, 2, 1_000, 1_550)));
    let repaired = run.step_from(at, 1_550, baseline);
    let next = Input::Market(MarketData::Observation(late_bar(source, 2, 3, 1_500, 1_600)));
    run.step_from(at, 1_600, next);

    // The repaired bar arrives before a later one reaches its close plus grace, so it is
    // current, and so is the live bar after it.
    let seen = run.script.0.borrow().bars_seen.clone();
    assert_eq!(
        seen.iter().rev().take(2).collect::<Vec<_>>(),
        [&data_engine::Freshness::Current, &data_engine::Freshness::Current]
    );
    assert_eq!(cleared(&repaired), [data_engine::Defects::MISSING_BAR]);
    assert_eq!(run.holds(), held);
    assert_eq!(run.instrument_trading(), TradingState::Halted);
    run.assert_restarts_alike();
}

fn lot(quantity: i64, cost: i64) -> AdoptedLot {
    AdoptedLot {
        quantity: Decimal::from(quantity),
        cost: Price::from_decimal(Decimal::from(cost)).unwrap(),
        opened_at: None,
    }
}

fn adoption_of(
    scope: orders::Scope,
    evidence: &str,
    owner: Option<ids::StrategyTag>,
    lots: &[AdoptedLot],
) -> Input {
    let evidence = ids::EvidenceId::new(evidence).unwrap();
    Input::Accounting(AccountingInput::Adoption(
        Adoption::new(scope, instrument("ACME"), evidence, owner, lots).unwrap(),
    ))
}

/// The two lots of 6 and 4 that account A1 held before the stream.
fn adopt_held(evidence: &str) -> Input {
    adoption_of(
        account(),
        evidence,
        Some(common::ME),
        &[
            lot(6, 10),
            AdoptedLot {
                opened_at: Some(ns(7)),
                ..lot(4, 11)
            },
        ],
    )
}

fn adopted(outputs: &Outputs) -> Vec<node::AdoptionChange> {
    facts(outputs)
        .filter_map(|fact| {
            if let Fact::Adoption(change) = fact {
                Some(*change)
            } else {
                None
            }
        })
        .collect()
}

fn refusals(outputs: &Outputs) -> Vec<Code> {
    facts(outputs)
        .filter_map(|fact| {
            if let Fact::AccountingRefused(refused) = fact {
                Some(node::accounting_code(refused.reason))
            } else {
                None
            }
        })
        .collect()
}

fn position_of(run: &Run) -> Decimal {
    run.node.read(|state| {
        let views = state.get().views();
        let book = views.portfolio.get().book(&account()).unwrap();
        book.position(&instrument("ACME"))
            .map_or(Decimal::ZERO, portfolio::Position::quantity)
    })
}

/// A node that has started and has adopted 10 of ACME for its account A1.
fn adopting() -> Run {
    let mut run = Run::new(Setup::default());
    run.start(100);
    let outputs = run.step(105, adopt_held("holding-1"));
    assert_eq!(adopted(&outputs).len(), 1, "{outputs:?}");
    assert_eq!(position_of(&run), Decimal::from(10));
    run
}

/// Both accounts reported and reconciled, A1 with `position` of ACME, then the operator's
/// release of the start-up hold.
fn release_with(run: &mut Run, position: i64, now: i64) -> Outputs {
    run.report(account(), position, 1_000, now);
    run.finish_report(account(), now);
    run.report(other_account(), 0, 1_000, now + 1);
    run.finish_report(other_account(), now + 1);
    run.release_startup(now + 2)
}

#[test]
fn a_strategy_reads_adopted_and_filled_lots_with_their_opening_times() {
    let mut run = adopting();
    release_with(&mut run, 10, 120);
    run.propose("a", 5, 200);
    let mut execution = filled("a", "exec-1", 5, 201);
    execution.fill.executed_at = ns(201_000_007);
    run.step(202, Input::Venue(VenueFact::Execution(execution)));
    run.quote(203);
    assert_eq!(
        run.script.0.borrow().lots,
        [
            (Decimal::from(6), data::price("10"), None),
            (Decimal::from(4), data::price("11"), Some(ns(7))),
            (Decimal::from(5), data::price("10"), Some(ns(201_000_007))),
        ]
    );
    let saved: serde_json::Value = serde_json::from_slice(&document(&run.node)).unwrap();
    let lots = &saved["state"]["portfolio"]["books"][0]["contents"]["lots"];
    assert_eq!(lots[0].get("opened_at"), Some(&serde_json::Value::Null));
    assert_eq!(lots[1]["opened_at"], 7);
    assert_eq!(lots[2]["opened_at"], 201_000_007);
    run.assert_restarts_alike();
}

#[test]
fn an_account_adopts_its_positions_and_the_start_up_hold_follows_the_venue() {
    let mut run = adopting();
    let outputs = run.step(106, adopt_held("holding-1"));
    assert_eq!(refusals(&outputs), [Code::DuplicateAccounting]);
    let outputs = run.step(
        107,
        adoption_of(account(), "holding-1", Some(common::ME), &[lot(10, 10)]),
    );
    assert_eq!(refusals(&outputs), [Code::AccountingConflict]);
    // Nothing is traded, so the adopted position is the book's whatever the venue says.
    assert_eq!(position_of(&run), Decimal::from(10));
    run.assert_restarts_alike();

    // The venue holds less: the books differ and the hold stays.
    let outputs = release_with(&mut run, 3, 120);
    refused_with(&outputs, DecisionCode::ReleaseStartupNotReconciled);
    assert_eq!(run.trading(), TradingState::Halted);
    // The venue agrees later, and the hold is released.
    release_with(&mut run, 10, 140);
    assert_eq!(run.trading(), TradingState::Active);
    run.assert_restarts_alike();
}

/// A node that adopted 600 of ACME for A1, over the exposure cap, so that the breach leaves it
/// reducing only; its start-up hold is released.
fn reducing_only_with(owner: Option<ids::StrategyTag>) -> Run {
    let mut run = Run::new(Setup::default());
    run.start(100);
    let outputs = run.step(105, adoption_of(account(), "holding-1", owner, &[lot(600, 10)]));
    assert_eq!(breach(&outputs), Some(BreachCause::Adoption), "{outputs:?}");
    release_with(&mut run, 600, 120);
    assert_eq!(run.trading(), TradingState::ReduceOnly);
    run.quote(150);
    run
}

#[test]
fn under_reduce_only_the_owner_of_an_adopted_position_sells_it_and_nothing_else_passes() {
    let mut run = reducing_only_with(Some(common::ME));
    assert_eq!(run.attributed_in_risk(), Decimal::from(600));
    let outputs = run.propose("buy-1", 1, 200);
    assert!(commands(&outputs).is_empty(), "{outputs:?}");
    let outputs = run.propose("sell-1", -4, 201);
    assert_eq!(commands(&outputs).len(), 1, "{outputs:?}");
    run.fill_sell("sell-1", "exec-1", 4, 202);
    assert_eq!(position_of(&run), Decimal::from(596));
    assert_eq!(run.attributed_in_risk(), Decimal::from(596));
    run.assert_restarts_alike();
}

#[test]
fn under_reduce_only_an_adoption_without_an_owner_is_reduced_by_no_strategy() {
    let mut run = reducing_only_with(None);
    assert_eq!(run.attributed_in_risk(), Decimal::ZERO);
    assert_eq!(run.attributed_positions(), 0);
    let outputs = run.propose("sell-1", -4, 200);
    assert!(commands(&outputs).is_empty(), "{outputs:?}");
}

#[test]
fn two_adoptions_of_one_account_add_up_to_the_owners_position() {
    let mut run = adopting();
    let outputs = run.step(
        106,
        adoption_of(account(), "holding-2", Some(common::ME), &[lot(5, 12)]),
    );
    assert_eq!(adopted(&outputs).len(), 1, "{outputs:?}");
    assert_eq!(position_of(&run), Decimal::from(15));
    assert_eq!(run.attributed_in_risk(), Decimal::from(15));
    run.assert_restarts_alike();
}

#[test]
fn an_adoption_is_refused_once_the_start_up_hold_was_released_also_after_a_restart() {
    let mut run = adopting();
    release_with(&mut run, 10, 120);
    assert_eq!(run.trading(), TradingState::Active);

    let outputs = run.step(
        130,
        adoption_of(other_account(), "holding-2", None, &[lot(1, 10)]),
    );
    assert_eq!(refusals(&outputs), [Code::AdoptionOutsideOpening]);
    assert!(adopted(&outputs).is_empty());

    // The restarted node places the start-up hold again; the stream's opening stays over.
    let mut run = run.restart();
    run.start(400);
    assert_eq!(run.trading(), TradingState::Halted);
    let outputs = run.step(
        410,
        adoption_of(other_account(), "holding-3", None, &[lot(1, 10)]),
    );
    assert_eq!(refusals(&outputs), [Code::AdoptionOutsideOpening]);
    run.assert_restarts_alike();
}

#[test]
fn a_further_adoption_of_an_instrument_appends_and_one_of_another_owner_or_too_many_lots_changes_nothing() {
    let mut run = adopting();
    // A second step of the same owner appends its lot after the two adopted.
    let more = adoption_of(account(), "holding-2", Some(common::ME), &[lot(3, 12)]);
    let outputs = run.step(108, more);
    assert_eq!(adopted(&outputs).len(), 1, "{outputs:?}");
    assert_eq!(position_of(&run), Decimal::from(13));
    let before = partitions(&run)[5].clone();
    // Another owner than the first adoption's.
    let outputs = run.step(110, adoption_of(account(), "holding-3", None, &[lot(1, 10)]));
    assert_eq!(refusals(&outputs), [Code::InvalidInput]);
    // The other sign.
    let outputs = run.step(
        110,
        adoption_of(account(), "holding-4", Some(common::ME), &[lot(-1, 10)]),
    );
    assert_eq!(refusals(&outputs), [Code::InvalidInput]);
    // Three lots are held and four allowed: two more do not fit and the turn fails.
    let (_, disposition) = run.apply(
        SourceTag::new(1),
        111,
        adoption_of(
            account(),
            "holding-5",
            Some(common::ME),
            &[lot(1, 10), lot(1, 10)],
        ),
    );
    assert_eq!(disposition, Disposition::NotApplied);
    assert_eq!(partitions(&run)[5], before);
}

#[test]
fn a_stranger_a_wrong_lot_or_too_many_lots_changes_nothing() {
    let mut run = adopting();
    let before = partitions(&run)[5].clone();
    // A source the book does not bind for adoption.
    let (outputs, _) = run.apply(
        SourceTag::new(9),
        111,
        adoption_of(other_account(), "holding-3", None, &[lot(1, 10)]),
    );
    assert_eq!(refusals(&outputs), [Code::AccountingEvidenceMissing]);
    // An owner that is not registered for the account.
    let outputs = run.step(
        112,
        adoption_of(other_account(), "holding-4", Some(common::ME), &[lot(1, 10)]),
    );
    assert_eq!(refusals(&outputs), [Code::StrategyScope]);
    // Both signs.
    let outputs = run.step(
        113,
        adoption_of(other_account(), "holding-5", None, &[lot(1, 10), lot(-1, 10)]),
    );
    assert_eq!(refusals(&outputs), [Code::InvalidInput]);
    // A quantity off the lot grid.
    let off_grid = AdoptedLot {
        quantity: Decimal::new(15, 1),
        cost: Price::from_decimal(Decimal::TEN).unwrap(),
        opened_at: None,
    };
    let outputs = run.step(113, adoption_of(other_account(), "holding-7", None, &[off_grid]));
    assert_eq!(refusals(&outputs), [Code::InvalidInput]);
    // The book holds four lots at most: the turn fails and nothing is kept.
    let five = [lot(1, 10), lot(1, 10), lot(1, 10), lot(1, 10), lot(1, 10)];
    let (_, disposition) = run.apply(
        SourceTag::new(1),
        114,
        adoption_of(other_account(), "holding-6", None, &five),
    );
    assert_eq!(disposition, Disposition::NotApplied);
    assert_eq!(position_of(&run), Decimal::from(10));
    assert_eq!(partitions(&run)[5], before, "no refusal touched the books");
}

#[test]
fn an_instrument_the_selected_revision_does_not_have_is_refused() {
    let mut run = adopting();
    let before = partitions(&run)[5].clone();
    let evidence = ids::EvidenceId::new("holding-8").unwrap();
    let unknown = Adoption::new(other_account(), instrument("NOPE"), evidence, None, &[lot(1, 10)]).unwrap();
    let outputs = run.step(115, Input::Accounting(AccountingInput::Adoption(unknown)));
    assert_eq!(refusals(&outputs), [Code::UnknownInstrument]);
    assert_eq!(partitions(&run)[5], before);
}

#[test]
fn an_adoption_that_alone_breaks_a_limit_is_published_with_its_cause_and_asks_for_reduce_only() {
    let mut run = Run::new(Setup::default());
    run.start(100);
    // The quote is 10: 600 units are 6000, over the exposure cap of 5000.
    let outputs = run.step(105, adoption_of(account(), "holding-1", None, &[lot(600, 10)]));
    assert_eq!(adopted(&outputs).len(), 1, "{outputs:?}");
    assert_eq!(breach(&outputs), Some(BreachCause::Adoption), "{outputs:?}");
    let breach_hold = run.node.read(|state| {
        let controls = state.get().views().controls;
        controls
            .get()
            .holds()
            .find(|hold| matches!(hold.key.reason(), HoldReason::Breach))
            .map(|hold| (hold.key.scope(), hold.restriction))
    });
    assert_eq!(breach_hold, Some((RiskScope::Node, Restriction::ReduceOnly)));
    let placed = notices(&outputs);
    assert!(matches!(
        placed.as_slice(),
        [node::Notice {
            code: Code::HoldPlaced,
            severity: node::Severity::Warning,
            scope: Scope::Node,
            hold_reason: Some(Reason::Breach { .. }),
            ..
        }]
    ));

    // At 5 the exposure is below the cap again.
    run.quote_at("5", 106);
    let reason = placed[0].hold_reason.unwrap();
    let released = run.release(Engine::Risk, Scope::Node, reason, 107);
    assert_eq!(
        notices(&released),
        [node::Notice {
            code: Code::HoldReleased,
            severity: node::Severity::Info,
            ..placed[0]
        }]
    );
}

#[test]
fn an_adoption_turn_allocates_nothing() {
    let mut run = Run::new(Setup::default());
    run.start(100);
    run.turns += 1;
    let received = ReceivedInput {
        turn: TurnId::new(RecordSeq::BEFORE_FIRST.checked_add(run.turns * 100).unwrap()).unwrap(),
        now: ms(105),
        source: SourceTag::new(1),
        source_key: None,
        input: adopt_held("holding-1"),
    };
    let allocated = allocation_counter::measure(|| {
        let candidate = run.node.step(&received, &mut run.chain);
        assert_eq!(candidate.disposition(), Disposition::Applied);
        candidate.commit();
    });
    assert_eq!(allocated.count_total, 0);
    assert_eq!(position_of(&run), Decimal::from(10));
}

// Operator commands are carried out while fresh, and a reconcile or a release once.

fn operator_refusals(outputs: &Outputs) -> Vec<OperatorRefusal> {
    facts(outputs)
        .filter_map(|fact| {
            let Fact::OperatorRefused { refusal, .. } = fact else {
                return None;
            };
            Some(*refusal)
        })
        .collect()
}

fn asks_the_venue(outputs: &Outputs) -> usize {
    facts(outputs)
        .filter(|fact| matches!(fact, Fact::VenueQuery(_)))
        .count()
}

fn rejected_with(outputs: &Outputs, code: Code) -> bool {
    facts(outputs).any(|fact| matches!(fact, Fact::Rejected(error) if error.code == code))
}

fn operator_halt() -> OperatorCommand {
    OperatorCommand::Halt {
        scope: Scope::Instrument(instrument("ACME")),
    }
}

fn operator_release() -> OperatorCommand {
    OperatorCommand::ReleaseHold {
        source: Engine::Controls,
        scope: Scope::Instrument(instrument("ACME")),
        reason: Reason::Operator,
    }
}

/// What each kind of command does, read back from the node.
type Effect = fn(&Run, &Outputs) -> bool;

fn reconcile_asks_the_venue(_: &Run, outputs: &Outputs) -> bool {
    asks_the_venue(outputs) == 1
}

fn release_frees_the_hold(run: &Run, _: &Outputs) -> bool {
    !run.holds().contains(&HoldReason::Operator)
}

fn kill_is_held(run: &Run, _: &Outputs) -> bool {
    run.holds().contains(&HoldReason::Kill)
}

fn halt_is_held(run: &Run, _: &Outputs) -> bool {
    run.holds().contains(&HoldReason::Operator)
}

fn cancel_is_sent(_: &Run, outputs: &Outputs) -> bool {
    outputs
        .iter()
        .any(|output| matches!(output, OutputData::Command(_)))
}

fn cancel_of_a() -> OperatorCommand {
    OperatorCommand::Cancel {
        client_order_id: ClientOrderId::new("a").unwrap(),
    }
}

#[test]
fn a_reconcile_and_a_release_are_carried_out_before_their_expiry_and_refused_after_it() {
    let cases: [(&str, OperatorCommand, Effect); 2] = [
        (
            "reconcile",
            OperatorCommand::Reconcile { scope: account() },
            reconcile_asks_the_venue,
        ),
        ("release", operator_release(), release_frees_the_hold),
    ];
    for (name, command, took_effect) in cases {
        for (at, fresh) in [(300, true), (400, false), (5_000, false)] {
            let mut run = Run::working(Setup::default());
            if name == "release" {
                // The hold to release is placed first, under another id.
                run.command("held", 10_000, operator_halt(), 250);
                assert!(run.holds().contains(&HoldReason::Operator));
            }
            // Valid until 400 ms: the turn at 300 is in time, the one at 400 is not.
            let outputs = run.command("c-1", 400, command, at);
            assert_eq!(took_effect(&run, &outputs), fresh, "{name} at {at}");
            let expected: &[OperatorRefusal] = if fresh { &[] } else { &[OperatorRefusal::Expired] };
            assert_eq!(operator_refusals(&outputs), expected, "{name} at {at}");
        }
    }
}

#[test]
fn a_halt_a_kill_and_a_cancel_are_carried_out_whenever_they_arrive() {
    // The endpoint has already answered that they were published: a late one that takes effect is
    // seen and can be released, one dropped silently would not be.
    let cases: [(&str, OperatorCommand, Effect); 3] = [
        ("halt", operator_halt(), halt_is_held),
        (
            "kill",
            OperatorCommand::Kill {
                scope: Scope::Instrument(instrument("ACME")),
            },
            kill_is_held,
        ),
        ("cancel", cancel_of_a(), cancel_is_sent),
    ];
    for (name, command, took_effect) in cases {
        // Valid until 400 ms; the turns are at 300, at 400 and long after.
        for at in [300, 400, 5_000] {
            let mut run = Run::working(Setup::default());
            let outputs = run.command("c-1", 400, command, at);
            assert!(took_effect(&run, &outputs), "{name} at {at}");
            assert_eq!(operator_refusals(&outputs), [], "{name} at {at}");
        }
    }
}

#[test]
fn a_release_of_the_same_id_twice_releases_once() {
    let mut run = Run::activated(Setup::default());
    run.command("halt-1", 10_000, operator_halt(), 200);
    let first = run.command("release-1", 10_000, operator_release(), 201);
    assert!(operator_refusals(&first).is_empty());
    assert!(!run.holds().contains(&HoldReason::Operator));

    // A hold of the same key, placed in between, is not the one the command named.
    run.command("halt-2", 10_000, operator_halt(), 202);
    let again = run.command("release-1", 10_000, operator_release(), 203);
    assert_eq!(operator_refusals(&again), [OperatorRefusal::Duplicate]);
    assert!(run.holds().contains(&HoldReason::Operator));
}

#[test]
fn the_same_id_with_another_content_is_a_conflict() {
    let mut run = Run::activated(Setup::default());
    run.command("halt-1", 10_000, operator_halt(), 200);
    run.command("release-1", 10_000, operator_release(), 201);
    run.command("halt-2", 10_000, operator_halt(), 202);
    let other = OperatorCommand::ReleaseHold {
        source: Engine::Controls,
        scope: Scope::Instrument(instrument("ACME")),
        reason: Reason::Kill,
    };
    let outputs = run.command("release-1", 10_000, other, 203);
    assert_eq!(operator_refusals(&outputs), [OperatorRefusal::Conflict]);
    assert!(rejected_with(&outputs, Code::DuplicateConflict));
    assert!(run.holds().contains(&HoldReason::Operator));
}

#[test]
fn the_same_id_with_another_expiry_is_a_conflict_until_the_first_has_expired() {
    let mut run = Run::activated(Setup::default());
    run.command("halt-1", 10_000, operator_halt(), 200);
    run.command("release-1", 1_000, operator_release(), 201);
    run.command("halt-2", 10_000, operator_halt(), 202);

    // Signed again with a later expiry while the first is valid: refused, nothing released.
    let outputs = run.command("release-1", 2_000, operator_release(), 203);
    assert_eq!(operator_refusals(&outputs), [OperatorRefusal::Conflict]);
    assert!(rejected_with(&outputs, Code::DuplicateConflict));
    assert!(run.holds().contains(&HoldReason::Operator));

    // From the first one's expiry it is a new command, and it is taken: it releases the hold that
    // was placed in between.
    let outputs = run.command("release-1", 2_000, operator_release(), 1_000);
    assert_eq!(operator_refusals(&outputs), []);
    assert!(!run.holds().contains(&HoldReason::Operator));
}

#[test]
fn a_command_without_an_effect_is_still_remembered() {
    let mut run = Run::activated(Setup::default());
    // No hold of its key yet: the release names nothing and is rejected.
    let first = run.command("release-1", 10_000, operator_release(), 200);
    assert!(rejected_with(&first, Code::InvalidInput));
    assert_eq!(operator_refusals(&first), []);

    // The same command again judges nothing, even though a hold of the key now exists: a late
    // copy must not release at a time its signer did not choose.
    run.command("halt-1", 10_000, operator_halt(), 201);
    let again = run.command("release-1", 10_000, operator_release(), 202);
    assert_eq!(operator_refusals(&again), [OperatorRefusal::Duplicate]);
    assert!(run.holds().contains(&HoldReason::Operator));
}

#[test]
fn a_reconcile_of_the_same_id_twice_starts_one_report() {
    let mut run = Run::activated(Setup::default());
    let reconcile = OperatorCommand::Reconcile { scope: account() };
    let first = run.command("report-x", 10_000, reconcile, 200);
    let again = run.command("report-x", 10_000, reconcile, 201);
    assert_eq!((asks_the_venue(&first), asks_the_venue(&again)), (1, 0));
    assert_eq!(operator_refusals(&again), [OperatorRefusal::Duplicate]);
}

#[test]
fn a_reconcile_or_a_release_valid_for_longer_than_an_hour_is_refused_and_not_remembered() {
    let setup = Setup {
        commands: Some(3),
        ..Setup::default()
    };
    let mut run = Run::activated(setup);
    // Memory for three: were the long ones remembered, the fourth would be refused for room. The
    // turns are at 200 ms; an hour is 3 600 000 ms.
    let reconcile = OperatorCommand::Reconcile { scope: account() };
    let too_far = [200 + 3_600_001, 200 + 7_200_000, 1 << 40, i64::MAX / 1_000_000];
    for (n, expires) in too_far.into_iter().enumerate() {
        let outputs = run.command(&format!("report-{n}"), expires, reconcile, 200);
        assert_eq!(operator_refusals(&outputs), [OperatorRefusal::LifetimeTooLong]);
        assert!(rejected_with(&outputs, Code::InvalidInput));
        assert_eq!(asks_the_venue(&outputs), 0);
    }
    run.command("halt-1", 10_000, operator_halt(), 201);
    let released = run.command("release-1", 201 + 3_600_000, operator_release(), 201);
    assert_eq!(operator_refusals(&released), []);
    assert!(!run.holds().contains(&HoldReason::Operator));

    // A halt, a kill and a cancel are not judged by it.
    let far = i64::MAX / 1_000_000;
    let halted = run.command("halt-2", far, operator_halt(), 202);
    assert_eq!(operator_refusals(&halted), []);
    assert!(run.holds().contains(&HoldReason::Operator));
}

#[test]
fn with_the_memory_full_a_release_is_refused_and_a_halt_a_kill_and_a_cancel_are_carried_out() {
    let setup = Setup {
        commands: Some(3),
        ..Setup::default()
    };
    let mut run = Run::working(setup);
    // Fill the memory, whatever the activation left in it.
    let mut at = 300;
    let reconcile = OperatorCommand::Reconcile { scope: account() };
    loop {
        at += 1;
        let outputs = run.command(&format!("fill-{at}"), at + 10_000, reconcile, at);
        if operator_refusals(&outputs) == [OperatorRefusal::CapacityReached] {
            assert!(rejected_with(&outputs, Code::CapacityReached));
            break;
        }
        assert!(at < 310, "the memory never filled");
    }
    at += 1;
    let released = run.command("release-full", at + 10_000, operator_release(), at);
    assert_eq!(operator_refusals(&released), [OperatorRefusal::CapacityReached]);

    // A halt places its hold, a kill its own, and a cancel reaches the venue.
    assert!(!run.holds().contains(&HoldReason::Operator));
    at += 1;
    let halted = run.command("halt-full", at + 10_000, operator_halt(), at);
    assert_eq!(operator_refusals(&halted), []);
    assert!(halt_is_held(&run, &halted));
    at += 1;
    let cancelled = run.command("cancel-full", at + 10_000, cancel_of_a(), at);
    assert_eq!(operator_refusals(&cancelled), []);
    assert!(cancel_is_sent(&run, &cancelled));
    at += 1;
    let kill = OperatorCommand::Kill { scope: Scope::Node };
    let killed = run.command("kill-full", at + 10_000, kill, at);
    assert_eq!(operator_refusals(&killed), []);
    assert!(kill_is_held(&run, &killed));
}

#[test]
fn an_id_is_forgotten_after_its_expiry() {
    let setup = Setup {
        commands: Some(4),
        ..Setup::default()
    };
    let mut run = Run::activated(setup);
    run.command("halt-1", 10_000, operator_halt(), 200);
    run.command("release-1", 300, operator_release(), 201);
    // Valid until 300 ms; at 300 the id is gone, and so is its room. Another expiry is another
    // command from then on, which is taken.
    run.command("halt-2", 10_000, operator_halt(), 299);
    let outputs = run.command("release-1", 10_000, operator_release(), 300);
    assert!(operator_refusals(&outputs).is_empty(), "{outputs:?}");
    assert!(!run.holds().contains(&HoldReason::Operator));
}

/// A history with a command of each refusal in it: a release taken, one expired, a duplicate, a
/// conflict, a reconcile too long, and, with the memory of two full, one with no room.
fn history_with_refusals(run: &mut Run) {
    let reconcile = OperatorCommand::Reconcile { scope: account() };
    run.command("halt-1", 10_000, operator_halt(), 200);
    run.command("release-1", 10_000, operator_release(), 201);
    run.command("halt-2", 10_000, operator_halt(), 202);
    run.command("release-1", 10_000, operator_release(), 203);
    run.command("release-1", 11_000, operator_release(), 204);
    run.command("release-2", 100, operator_release(), 205);
    run.command("report-far", 206 + 3_600_001, reconcile, 206);
    run.command("report-1", 10_000, reconcile, 207);
    run.command("report-2", 10_000, reconcile, 208);
    run.command("report-late", 10_000, reconcile, 209);
}

#[test]
fn the_commands_taken_survive_a_replay_from_genesis_and_a_restore_from_a_snapshot() {
    let setup = Setup {
        commands: Some(3),
        ..Setup::default()
    };
    // Each refusal is in the history, so that the comparison below has them to compare.
    let mut live = Run::new(setup);
    live.start(100);
    live.activate(110);
    history_with_refusals(&mut live);
    let refusals: Vec<_> = live.emitted.iter().flat_map(operator_refusals).collect();
    for kind in [
        OperatorRefusal::Expired,
        OperatorRefusal::Duplicate,
        OperatorRefusal::Conflict,
        OperatorRefusal::LifetimeTooLong,
        OperatorRefusal::CapacityReached,
    ] {
        assert!(refusals.contains(&kind), "{kind:?} is not in {refusals:?}");
    }

    // The replay puts out, turn by turn, what the live run put out.
    let mut replayed = live.restart();
    assert_eq!(replayed.emitted, live.emitted);
    let bytes = document(&live.node);
    assert_eq!(document(&replayed.node), bytes);

    let mut scratch = vec![0; bytes.len()];
    let snapshot = decode_snapshot::<node::NodeData<ProductionChain>>(codec(), &bytes, &mut scratch).unwrap();
    let mut restored = Run {
        turns: live.turns,
        quotes: live.quotes,
        reports: live.reports,
        commands: live.commands,
        ..Run::new(live.setup)
    };
    restored
        .node
        .restore(SAVED_STREAM, SAVED_MANIFEST, &snapshot)
        .unwrap();
    assert_eq!(document(&restored.node), bytes);

    // All three judge a copy alike: the same command again is a duplicate, and what has been
    // refused for room still is.
    let mut next = Vec::new();
    for run in [&mut live, &mut replayed, &mut restored] {
        let again = run.command("release-1", 10_000, operator_release(), 212);
        let full = run.command(
            "report-3",
            10_000,
            OperatorCommand::Reconcile { scope: account() },
            213,
        );
        next.push((again, full));
    }
    assert_eq!(operator_refusals(&next[0].0), [OperatorRefusal::Duplicate]);
    assert_eq!(operator_refusals(&next[0].1), [OperatorRefusal::CapacityReached]);
    assert_eq!(next[1], next[0]);
    assert_eq!(next[2], next[0]);
}

#[test]
fn a_refusal_is_written_as_the_changelog_says() {
    let written = |refusal| {
        let fact = Fact::OperatorRefused {
            command_id: CommandId::new("c-1").unwrap(),
            principal: OPERATOR,
            command: operator_release(),
            refusal,
        };
        serde_json::to_value(OutputData::<CommandData>::Fact(fact)).unwrap()
    };
    for (refusal, text) in [
        (OperatorRefusal::Expired, "expired"),
        (OperatorRefusal::Duplicate, "duplicate"),
        (OperatorRefusal::Conflict, "conflict"),
        (OperatorRefusal::LifetimeTooLong, "lifetime_too_long"),
        (OperatorRefusal::CapacityReached, "capacity_reached"),
    ] {
        let value = written(refusal);
        assert_eq!(
            value
                .pointer("/fact/operator_refused/refusal")
                .or_else(|| value.pointer("/Fact/operator_refused/refusal")),
            Some(&serde_json::json!(text)),
            "{value}"
        );
    }
    let value = written(OperatorRefusal::MissingRole(RequiredRole::HaltCancel));
    assert!(
        value.to_string().contains(r#"{"missing_role":"halt_cancel"}"#),
        "{value}"
    );
}
