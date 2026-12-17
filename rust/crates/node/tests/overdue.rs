//! Accounting seen by the other engines in whole turns, with the real risk, controls, execution,
//! portfolio and strategy partitions: risk's available cash before and after a fee is booked, the
//! strategy's fee and movement facts, the account hold of an overdue fee and its release, and
//! execution's confirmation of an execution its ledger has dropped. Risk's report of a broken
//! limit and the reduce-only restriction it asks for are here too.

#![allow(
    unreachable_pub,
    dead_code,
    reason = "the test engines are shared with other tests, as separate crates would be"
)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "tests fail by panicking and use small invented numbers"
)]
#![allow(
    clippy::result_large_err,
    reason = "the trait returns a fixed-size turn error"
)]

#[path = "../../controls-engine/tests/common/mod.rs"]
mod common;
#[allow(dead_code, reason = "shared with the data tests; this file uses some of it")]
#[path = "../../data-engine/tests/common/mod.rs"]
mod data;
mod engines;
#[path = "../../controls-engine/tests/common/market.rs"]
mod market;

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use cache::{Read, State, Write};
use clock::Timestamp;
use common::{account, instrument, policies};
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use controls_engine::{
    AccountAccounting, Approvals, Control, ControlId, ControlsState, Emitter, Enforcer, Market,
    Reason as HoldReason, ReleaseError, ReleaseRule, Restriction, SubmitError, Submitted, TradingState,
    Trigger,
};
use data_engine::{DataConfig, DataState, admit};
use engines::Counter;
use execution_engine::{Command, ExecutionState, Settings};
use ids::StrategyTag;
use instruments::{InstrumentSpec, PriceSign};
use journal::{Disposition, RecordSeq, TurnId};
use market::{CONTINUOUS, milliseconds, ns};
use market_data::SourceTag;
use money::{Currency, Notional, Price, Quantity, Size};
use node::{
    AccountingInput, BookAccounting, Books, BreachCause, Chain, Code, ControlsEmitter, ControlsViews,
    DataEmitter, DataFact, DataViews, Engine, Engines, Event, ExecutionEmitter, ExecutionViews, Fact,
    FillViews, HoldRequest, Input, MarketData, Node, NodeConfig, OperatorCommand, OperatorInput, OutputData,
    Partitions, PortfolioEmitter, PortfolioViews, ReceivedInput, ReconciliationRow, RiskEmitter, RiskViews,
    Scope, Selection, StandingLimits, StateConfig, StrategyEmitter, StrategyViews, Subscriptions, Tag,
    TurnError, VenueFact, Verdict, account_end, account_row, breach_hold, confirmation, execution_code,
    fee_owner, fill_code, overdue_fee_account, overdue_fees_resolved, portfolio_timer_book, submit_code,
};
use orders::{Execution, Fill, Status};
use portfolio::{
    Balance, CashConversion, CashMovement, ExecutionFee, FeeStatus, MovementKind, ReportedPosition,
};
use portfolio_engine::PortfolioState;
use risk_engine::{
    Check, CurrencyCaps, Denial, Excess, Mark, Measure, PassedOrder, Policies, RiskScope, RiskState, RuleId,
    View,
};
use rust_decimal::Decimal;
use strategy_engine::{
    Context, Emitter as StrategyOut, Inputs, Proposal, Strategy, StrategyFault, StrategyState, Trading, Views,
};

/// The control that halts an account for an overdue fee.
const FEE_CONTROL: ControlId = ControlId(20);
/// The control in whose name an account is held for its cash.
const CASH_CONTROL: ControlId = ControlId(21);
/// The fee grace.
const GRACE_MS: i64 = 100;
/// A second strategy of the same account, which owns no order.
const OTHER: StrategyTag = StrategyTag(2);

/// `millis` milliseconds in: command deadlines are whole milliseconds.
fn ms(millis: i64) -> Timestamp {
    ns(millis * 1_000_000)
}

fn usd() -> Currency {
    Currency::new("USD", 2).unwrap()
}

#[derive(Debug)]
struct Wanted;

impl From<strategy_engine::Intent> for Wanted {
    fn from(_: strategy_engine::Intent) -> Self {
        Self
    }
}

struct Test;

impl Chain for Test {
    type Intent = Wanted;
    type Passed = PassedOrder;
    type Cleared = Submitted;
    type Command = Command;

    fn is_cancel(command: &Command) -> bool {
        command.is_cancel()
    }

    fn command_id(command: &Command) -> CommandId {
        command.command_id()
    }
}

impl Partitions for Test {
    type Data = Counter;
    type Strategy = StrategyState;
    type Risk = RiskState;
    type Controls = ControlsState;
    type Execution = ExecutionState;
    type Portfolio = PortfolioState;
}

/// Counts the fee facts by status, and the movements, in its state.
struct Watcher;

const WAITING: usize = 0;
const OVERDUE: usize = 1;
const APPLIED: usize = 2;
const MOVEMENTS: usize = 3;

impl Strategy for Watcher {
    fn on_event<O: strategy_engine::Output>(
        &self,
        context: &Context<'_>,
        state: &mut [u8],
        _: &mut StrategyOut<'_, O>,
    ) -> Result<(), StrategyFault> {
        let at = match context.event {
            strategy_engine::Event::Fee { change, .. } => match change.status {
                FeeStatus::Waiting => WAITING,
                FeeStatus::Overdue => OVERDUE,
                FeeStatus::Applied => APPLIED,
            },
            strategy_engine::Event::Movement(_) | strategy_engine::Event::Conversion(_) => MOVEMENTS,
            strategy_engine::Event::Observation(_)
            | strategy_engine::Event::Timer { .. }
            | strategy_engine::Event::Order(_) => return Ok(()),
        };
        state[at] += 1;
        Ok(())
    }
}

fn failed(code: Code) -> TurnError {
    TurnError {
        code,
        scope: Scope::Node,
        correlation: node::Correlation::default(),
    }
}

fn report_id() -> CommandId {
    CommandId::new("report-1").unwrap()
}

/// An order to propose, or only to ask risk about.
#[derive(Clone, Copy)]
struct Wish {
    account: orders::Scope,
    id: &'static str,
    quantity: i64,
    probe: bool,
}

struct Composed {
    data: DataState,
    calendar: timers::Calendar,
    policies: Policies,
    fees: Emitter,
    next: Wish,
    /// Whether risk admitted the last probe, or the check that refused it.
    probed: Option<Result<(), Check>>,
    /// The halts the last turn asked for.
    halts: usize,
    released: Option<Result<(), ReleaseError>>,
    /// The reference price of `ACME`.
    mark: i64,
    /// What the last turn's judgment of the limits found.
    excesses: Vec<(BreachCause, Excess)>,
    /// The emitter of risk rule 1, and that of the control that holds for cash.
    limit: Emitter,
    cash: Emitter,
    /// When set, the order a fee's change is made to name before its owner is looked up.
    renamed: Option<Option<ClientOrderId>>,
}

impl Composed {
    fn marks(&self) -> [Mark; 1] {
        [Mark {
            instrument: instrument("ACME"),
            currency: usd(),
            revision: 1,
            reference: Some(Price::from_decimal(Decimal::from(self.mark)).unwrap()),
            closed: false,
        }]
    }

    fn admit(
        &self,
        state: &mut RiskState,
        views: &RiskViews<'_, Test>,
        now: Timestamp,
        proposal: &Proposal,
    ) -> Result<PassedOrder, Denial> {
        let spec = InstrumentSpec::new(
            Decimal::new(1, 2),
            Decimal::ONE,
            Decimal::ZERO,
            usd(),
            PriceSign::Positive,
        )
        .unwrap();
        let marks = [Mark {
            instrument: instrument("ACME"),
            currency: usd(),
            revision: 1,
            reference: Some(Price::from_decimal(Decimal::from(self.mark)).unwrap()),
            closed: false,
        }];
        let book = views.portfolio.get().book(&proposal.account).unwrap();
        state.admit(
            &self.policies,
            &View {
                now,
                spec,
                spec_revision: 1,
                marks: &marks,
                books: &[book],
            },
            common::ME,
            proposal,
        )
    }
}

impl Engines<Test> for Composed {
    fn data(
        &mut self,
        _: &ReceivedInput,
        event: Event<'_>,
        _: Write<'_, Counter>,
        _: DataViews<'_, Test>,
        mut out: DataEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        if let Event::Input(Input::Market(record)) = event {
            out.data(DataFact::Accepted(*record)).unwrap();
        }
        Ok(())
    }

    fn breaches(
        &mut self,
        _: &ReceivedInput,
        cause: BreachCause,
        state: Read<'_, RiskState>,
        views: RiskViews<'_, Test>,
        mut out: RiskEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        let marks = self.marks();
        let books = views.portfolio.get();
        let books = [
            books.book(&account()).unwrap(),
            books.book(&other_account()).unwrap(),
        ];
        let mut full = false;
        state
            .get()
            .breaches(&self.policies, &marks, &books, |excess| {
                self.excesses.push((cause, excess));
                full |= out.excess(cause, excess, views.controls.get()).is_err();
            })
            .map_err(|_| failed(Code::ArithmeticOverflow))?;
        if full {
            return Err(failed(Code::CapacityReached));
        }
        Ok(())
    }

    fn risk(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        mut state: Write<'_, RiskState>,
        views: RiskViews<'_, Test>,
        mut out: RiskEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        let state = state.get_mut();
        match event {
            // The operator input stands in for a strategy's intent, unless it asks for a report.
            Event::Input(Input::Operator(OperatorInput {
                command_id,
                command: OperatorCommand::Reconcile { .. },
                ..
            })) if *command_id != report_id() => {
                let wish = self.next;
                let proposal = Proposal {
                    client_order_id: ClientOrderId::new(wish.id).unwrap(),
                    account: wish.account,
                    instrument: instrument("ACME"),
                    side: if wish.quantity < 0 {
                        OrderSide::Sell
                    } else {
                        OrderSide::Buy
                    },
                    quantity: Quantity::from_decimal(Decimal::from(wish.quantity.abs())).unwrap(),
                    limit: Price::from_decimal(Decimal::from(100)).unwrap(),
                    phase: CONTINUOUS,
                    deadline: ns(9_000_000_000),
                };
                let passed = self.admit(state, &views, received.now, &proposal);
                if wish.probe {
                    self.probed = Some(match &passed {
                        Ok(_) => Ok(()),
                        Err(Denial::Rule(refusal)) => Err(refusal.check),
                        Err(Denial::State(other)) => panic!("{other}"),
                    });
                    state.release(proposal.client_order_id).unwrap();
                } else {
                    out.passed(passed.expect("admitted")).unwrap();
                }
            }
            Event::Input(Input::Venue(VenueFact::Execution(execution))) => {
                state
                    .apply_fill(execution.client_order_id, execution.fill.quantity)
                    .unwrap();
            }
            Event::Fact(Fact::Order(change))
                if matches!(change.status, Status::Filled | Status::NeverSent) =>
            {
                state.release(change.client_order_id).unwrap();
            }
            Event::Input(_) | Event::Fact(_) => {}
        }
        Ok(())
    }

    fn strategy(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        mut state: Write<'_, StrategyState>,
        views: StrategyViews<'_, Test>,
        mut out: StrategyEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        let event = match event {
            Event::Fact(Fact::Fee(change)) => {
                let mut named = *change;
                named.order = self.renamed.unwrap_or(change.order);
                strategy_engine::Event::Fee {
                    change,
                    owner: fee_owner(views.execution.get(), &named),
                }
            }
            Event::Fact(Fact::Movement(change)) => strategy_engine::Event::Movement(change),
            Event::Fact(Fact::Conversion(change)) => strategy_engine::Event::Conversion(change),
            Event::Input(_) | Event::Fact(_) => return Ok(()),
        };
        let inputs = Inputs {
            now: received.now,
            trading: Trading::Open,
            data: &self.data,
            views: Views::default(),
        };
        for tag in [common::ME, OTHER] {
            strategy_engine::deliver(state.get_mut(), tag, &Watcher, &inputs, event, &mut out)
                .map_err(|_| failed(Code::InvariantViolation))?;
        }
        Ok(())
    }

    fn controls(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        mut state: Write<'_, ControlsState>,
        views: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        let state = state.get_mut();
        let Event::Input(Input::Operator(input)) = event else {
            return Ok(());
        };
        match input.command {
            OperatorCommand::ReleaseHold {
                source: Engine::Controls,
                ..
            } => {
                let id = state
                    .holds()
                    .find(|hold| hold.key.reason() == HoldReason::FeeOverdue)
                    .map(|hold| hold.id)
                    .unwrap();
                let accounting = BookAccounting(views.portfolio.get());
                let decision = state.release_overdue_fees(id, input.principal, &accounting, received.now);
                self.released = Some(decision.result.map(drop));
            }
            OperatorCommand::ReleaseHold {
                source: Engine::Risk,
                scope,
                ..
            } => {
                let scope = node::risk_scope(scope);
                let id = state
                    .holds()
                    .find(|hold| hold.key.reason() == HoldReason::Breach && hold.key.scope() == scope)
                    .map(|hold| hold.id)
                    .unwrap();
                let marks = self.marks();
                let books = views.portfolio.get();
                let books = [
                    books.book(&account()).unwrap(),
                    books.book(&other_account()).unwrap(),
                ];
                let limits = StandingLimits {
                    state: views.risk.get(),
                    policies: &self.policies,
                    marks: &marks,
                    books: &books,
                };
                let decision = state.release_breach(id, input.principal, &limits, received.now);
                self.released = Some(decision.result.map(drop));
            }
            OperatorCommand::ReleaseHold { .. } => {
                common::ready(state);
                let id = common::startup_id(state);
                assert!(
                    state
                        .release_by_operator(id, input.principal, received.now)
                        .result
                        .is_ok()
                );
            }
            OperatorCommand::Halt { .. }
            | OperatorCommand::Kill { .. }
            | OperatorCommand::Cancel { .. }
            | OperatorCommand::Reconcile { .. } => {}
        }
        Ok(())
    }

    fn portfolio(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        mut state: Write<'_, PortfolioState>,
        views: PortfolioViews<'_, Test>,
        mut out: PortfolioEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        let result = match event {
            Event::Input(Input::Accounting(input)) => portfolio_engine::accounting(
                state.get_mut(),
                input,
                received.source,
                received.now,
                views.execution.get().ledger(),
                portfolio_engine::AdoptionTerms::default(),
                &mut out,
            ),
            Event::Input(Input::Timer(fired)) => match portfolio_timer_book(fired.timer_id) {
                Some(book) => portfolio_engine::fee_timer(state.get_mut(), book, received.now, &mut out),
                None => Ok(()),
            },
            Event::Input(_) | Event::Fact(_) => Ok(()),
        };
        result.map_err(|_| failed(Code::InvariantViolation))?;
        let (state, now) = (state.get_mut(), received.now);
        let reported = match event {
            // The operator input stands in for execution's question for the venue.
            Event::Input(Input::Operator(OperatorInput {
                command_id,
                command: OperatorCommand::Reconcile { scope },
                ..
            })) if *command_id == report_id() => {
                portfolio_engine::report_begin(state, *command_id, *scope, now, &mut out)
            }
            Event::Input(Input::Venue(VenueFact::ReconciliationRow {
                request_id,
                scope,
                row,
            })) => portfolio_engine::report_row(state, *request_id, *scope, account_row(row), &mut out),
            Event::Input(Input::Venue(VenueFact::ReconciliationEnd {
                request_id,
                scope,
                rows,
                cutoff,
                complete,
            })) => portfolio_engine::report_end(
                state,
                *request_id,
                *scope,
                account_end(*rows, *cutoff, *complete),
                now,
                views.execution.get().ledger(),
                &mut out,
            ),
            Event::Input(_) | Event::Fact(_) => Ok(()),
        };
        reported.map_err(|_| failed(Code::InvariantViolation))
    }

    fn check(
        &mut self,
        _: &ReceivedInput,
        _: Wanted,
        _: Write<'_, RiskState>,
        _: RiskViews<'_, Test>,
        _: RiskEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn clear(
        &mut self,
        received: &ReceivedInput,
        order: PassedOrder,
        mut state: Write<'_, ControlsState>,
        views: ControlsViews<'_, Test>,
        mut out: ControlsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        let ttl = views.execution.get().command_ttl();
        let market = Market {
            calendar: &self.calendar,
            data: &self.data,
        };
        match state.get_mut().submit(order, market, ttl, received.now, &mut out) {
            Ok((submitted, _)) => out.cleared(submitted).unwrap(),
            Err((_, SubmitError::Refused(_))) => {}
            Err((_, error)) => return Err(failed(submit_code(&error).unwrap())),
        }
        Ok(())
    }

    fn place(
        &mut self,
        received: &ReceivedInput,
        order: Submitted,
        mut state: Write<'_, ExecutionState>,
        _: ExecutionViews<'_, Test>,
        mut out: ExecutionEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        let Submitted::Cleared(cleared) = order else {
            panic!("nothing waits for approval")
        };
        state
            .get_mut()
            .place(cleared, received.now, &mut out)
            .map_err(|error| failed(execution_code(&error)))
    }

    fn fill(
        &mut self,
        received: &ReceivedInput,
        execution: &Execution,
        mut state: Write<'_, ExecutionState>,
        books: Books<'_, PortfolioState>,
        _: FillViews<'_, Test>,
        mut out: ExecutionEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        state
            .get_mut()
            .fill(execution, received.now, books, &mut out)
            .map_err(|error| failed(fill_code(&error)))
    }

    fn apply_hold(
        &mut self,
        received: &ReceivedInput,
        request: HoldRequest,
        mut state: Write<'_, ControlsState>,
        _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        if let Some(breach) = breach_hold(&request) {
            // The register of these tests has rule 1; cash is no rule's.
            let emitter = match breach.rule {
                Some(_) => &self.limit,
                None => &self.cash,
            };
            let hold = emitter.request(
                breach.scope,
                HoldReason::Breach,
                breach.restriction,
                ReleaseRule::Operator,
            );
            state
                .get_mut()
                .place(emitter, hold, received.now)
                .map_err(|_| failed(Code::CapacityReached))?;
        }
        if let Some(account) = overdue_fee_account(&request) {
            let hold = self.fees.request(
                RiskScope::Account(account),
                HoldReason::FeeOverdue,
                Restriction::Halt,
                ReleaseRule::Operator,
            );
            state
                .get_mut()
                .place(&self.fees, hold, received.now)
                .map_err(|_| failed(Code::CapacityReached))?;
        }
        Ok(())
    }

    fn preventative(
        &mut self,
        _: &ReceivedInput,
        _: Write<'_, ControlsState>,
        _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn permit(
        &mut self,
        _: &ReceivedInput,
        _: &Command,
        _: Read<'_, ControlsState>,
        _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>,
    ) -> Result<Verdict, TurnError> {
        Ok(Verdict::Permit)
    }
}

fn controls_config() -> controls_engine::Config {
    let mut list = common::controls();
    list.push(Control {
        enforcer: Enforcer::Risk,
        trigger: Trigger::OnFact,
        ..common::control(CASH_CONTROL.0)
    });
    list.push(Control {
        enforcer: Enforcer::Portfolio,
        trigger: Trigger::OnFact,
        ..common::control(FEE_CONTROL.0)
    });
    controls_engine::Config::new(
        Arc::new(controls_engine::Register::new(list).unwrap()),
        Arc::new(common::principals()),
        NonZeroUsize::new(4).unwrap(),
        &policies(&[1]),
    )
    .unwrap()
    .with_approvals(Approvals::none())
}

fn node(orders: usize) -> Node<Test> {
    let execution: Settings = serde_json::from_value(serde_json::json!({
        "id_namespace": "node-a",
        "command_ttl": 5_000_000,
        "capacity": {"orders": orders, "report_rows": 8, "report_step": 8, "sweep_step": 1},
        // Executions older than 200 ms are dropped at the next one.
        "ledger": {"capacity": 8, "retention": 200_000_000}
    }))
    .unwrap();
    let portfolio: portfolio_engine::Settings = serde_json::from_value(serde_json::json!({
        "books": [{
            "venue": "V1", "account": "A2",
            "opening_cash": [{"currency": "USD", "scale": 2, "amount": "500"}],
            "limits": {"positions": 2, "lots_per_position": 4, "currencies": 1},
            "accounting_sources": [{"source": 1, "kinds": ["deposit"]}]
        }, {
            "venue": "V1", "account": "A1",
            "opening_cash": [
                {"currency": "USD", "scale": 2, "amount": "1000"},
                {"currency": "EUR", "scale": 2, "amount": "0"}
            ],
            "limits": {"positions": 2, "lots_per_position": 4, "currencies": 2},
            "accounting_sources": [
                {"source": 1, "kinds": ["fee", "deposit", "withdrawal", "conversion"]},
                {"source": 2, "kinds": ["confirmation"]}
            ]
        }],
        "accounting_capacity": 4,
        "waiting_fee_capacity": 2,
        "fee_execution_grace": GRACE_MS * 1_000_000,
        "report_max_age": 1000000000,
        "capacity": {"report_rows": 8, "comparison_step": 8, "foreign_evidence": 4}
    }))
    .unwrap();
    let strategy: strategy_engine::Settings = serde_json::from_value(serde_json::json!({
        "registrations": [{
            "tag": OTHER.0, "implementation": "watcher", "version": 1, "state_schema_version": 1,
            "accounts": [{"venue": "V1", "account": "A1"}], "instruments": ["ACME"],
            "capacity": {"state_bytes": 4, "pending": 4, "timers": 1, "emissions": 1}
        }, {
            "tag": common::ME.0, "implementation": "watcher", "version": 1, "state_schema_version": 1,
            "accounts": [{"venue": "V1", "account": "A1"}], "instruments": ["ACME"],
            "capacity": {"state_bytes": 4, "pending": 4, "timers": 1, "emissions": 1}
        }]
    }))
    .unwrap();
    let risk = risk_engine::Config {
        reservations: NonZeroUsize::new(8).unwrap(),
        positions: NonZeroUsize::new(8).unwrap(),
        windows: vec![risk_engine::WindowConfig {
            scope: RiskScope::Node,
            retention: Duration::from_secs(100),
            entries: NonZeroUsize::new(32).unwrap(),
        }],
    };
    let mut subscriptions = Subscriptions::new();
    for (tag, engine) in [
        (Tag::OperatorInput, Engine::Risk),
        (Tag::OperatorInput, Engine::Controls),
        (Tag::VenueInput, Engine::Risk),
        (Tag::OperatorInput, Engine::Portfolio),
        (Tag::VenueInput, Engine::Portfolio),
        (Tag::OrderFact, Engine::Risk),
        (Tag::AccountingInput, Engine::Portfolio),
        (Tag::TimerInput, Engine::Portfolio),
        (Tag::MarketInput, Engine::Data),
        (Tag::FeeFact, Engine::Strategy),
        (Tag::MovementFact, Engine::Strategy),
        (Tag::ConversionFact, Engine::Strategy),
    ] {
        subscriptions.subscribe(tag, engine).unwrap();
    }
    Node::try_new(NodeConfig {
        messages: 32,
        outputs: 32,
        timer_burst_limit: None,
        timer_late_after: Duration::from_secs(1),
        subscriptions,
        state: StateConfig {
            timers: 4,
            calendars: Vec::new().into(),
            data: (),
            strategy,
            risk,
            controls: controls_config(),
            execution,
            portfolio,
        },
    })
    .unwrap()
}

/// A quote that stays current for the whole run, which controls needs to clear a purchase.
fn current_quote() -> DataState {
    let settings = data::SETTINGS.replace("\"max_age\": 1000", "\"max_age\": 20000000000");
    let all = || data::span(0, 20_000_000_000);
    let calendar = timers::Calendar::new(
        1,
        all(),
        vec![timers::SessionIntervals {
            id: data::SESSION,
            intervals: vec![all()],
        }],
        vec![timers::Listing {
            venue: ids::VenueId::new("XTST").unwrap(),
            instrument: data::acme(),
            session: data::SESSION,
        }],
    )
    .unwrap()
    .with_bars(vec![timers::BarIntervals {
        id: timers::BarScheduleId::new(1),
        session: data::SESSION,
        intervals: vec![data::span(0, 10)],
    }])
    .unwrap();
    let config = DataConfig {
        calendar: Arc::new(calendar),
        ..data::config_of(serde_json::from_str(&settings).unwrap())
    };
    let mut state = DataState::try_new(&config).unwrap();
    let quote = data::quote(101, 500, "10.00", "10.02");
    admit(
        Write::new(&mut state),
        SourceTag::new(1),
        ns(500),
        &quote,
        &mut data::Sink(Vec::new()),
    )
    .unwrap();
    state
}

struct Run {
    node: Node<Test>,
    composed: Composed,
    turns: u64,
    /// The breach reports the last turn published, and all its outputs.
    reports: usize,
    outputs: usize,
}

impl Run {
    /// A node whose startup hold is released.
    fn new() -> Self {
        Self::holding(8)
    }

    /// The same, with a partition of `orders` orders.
    fn holding(orders: usize) -> Self {
        let (_, mut emitters) = ControlsState::new(&controls_config()).unwrap();
        let mut run = Self {
            node: node(orders),
            composed: Composed {
                data: current_quote(),
                calendar: milliseconds(),
                policies: policies(&[1]),
                fees: emitters.take_control(FEE_CONTROL).unwrap(),
                next: Wish {
                    account: account(),
                    id: "a",
                    quantity: 1,
                    probe: false,
                },
                probed: None,
                halts: 0,
                released: None,
                renamed: None,
                mark: 100,
                excesses: Vec::new(),
                limit: emitters.take_rule(RuleId(1)).unwrap(),
                cash: emitters.take_control(CASH_CONTROL).unwrap(),
            },
            turns: 0,
            reports: 0,
            outputs: 0,
        };
        run.release(Engine::Kernel, 500);
        run
    }

    /// Run one turn and return how many commands it sent.
    fn step(&mut self, now: i64, input: Input) -> usize {
        self.turns += 1;
        self.composed.excesses.clear();
        // A source that confirms reports nothing else.
        let source = if matches!(input, Input::Accounting(AccountingInput::Confirmation(_))) {
            2
        } else {
            1
        };
        let received = ReceivedInput {
            turn: TurnId::new(RecordSeq::BEFORE_FIRST.checked_add(self.turns * 100).unwrap()).unwrap(),
            now: ms(now),
            source: SourceTag::new(source),
            source_key: None,
            input,
        };
        let candidate = self.node.step(&received, &mut self.composed);
        assert_eq!(
            candidate.disposition(),
            Disposition::Applied,
            "{:?}",
            candidate.fault()
        );
        let commands = candidate
            .outputs()
            .iter()
            .filter(|envelope| matches!(envelope.output(), node::Output::Command(_)))
            .count();
        self.composed.halts = candidate
            .outputs()
            .iter()
            .filter(|envelope| matches!(envelope.output(), node::Output::HoldRequest(_)))
            .count();
        self.reports = candidate
            .outputs()
            .iter()
            .filter(|envelope| matches!(envelope.output(), node::Output::Fact(Fact::Breach { .. })))
            .count();
        self.outputs = candidate.outputs().len();
        candidate.commit();
        commands
    }

    /// A complete report of `account`'s cash, and of its position of `ACME` if it has one, asked
    /// for, observed and ended at `now`. Returns how many halts the turns asked for.
    fn report(&mut self, scope: orders::Scope, position: i64, cash: i64, now: i64) -> usize {
        let request_id = report_id();
        let asked = OperatorInput {
            command_id: request_id,
            principal: common::OPERATOR,
            expires_at: clock::Timestamp::from_unix_nanos(3_000_000_000_000),
            command: OperatorCommand::Reconcile { scope },
        };
        self.step(now, Input::Operator(asked));
        let held = (position != 0).then(|| {
            ReconciliationRow::Position(ReportedPosition {
                instrument: instrument("ACME"),
                quantity: dec(position),
                currency: usd(),
            })
        });
        let rows = held
            .into_iter()
            .chain([ReconciliationRow::Cash(Balance::new(dec(cash), usd()))]);
        let (mut count, mut halts) = (0, 0);
        for row in rows {
            let fact = VenueFact::ReconciliationRow {
                request_id,
                scope,
                row,
            };
            self.step(now, Input::Venue(fact));
            halts += self.composed.halts;
            count += 1;
        }
        let end = VenueFact::ReconciliationEnd {
            request_id,
            scope,
            rows: count,
            cutoff: ms(now),
            complete: node::Completeness::ALL,
        };
        self.step(now, Input::Venue(end));
        halts + self.composed.halts
    }

    fn operator(&mut self, command: OperatorCommand, now: i64) -> usize {
        let input = OperatorInput {
            command_id: CommandId::new("op-1").unwrap(),
            principal: common::OPERATOR,
            expires_at: clock::Timestamp::from_unix_nanos(3_000_000_000_000),
            command,
        };
        self.step(now, Input::Operator(input))
    }

    fn release(&mut self, source: Engine, now: i64) -> Option<Result<(), ReleaseError>> {
        let scope = Scope::Account(account());
        self.operator(
            OperatorCommand::ReleaseHold {
                source,
                scope,
                // The test engine picks its hold by the source.
                reason: node::Reason::Operator,
            },
            now,
        );
        self.composed.released.take()
    }

    fn propose(&mut self, id: &'static str, quantity: i64, now: i64) -> usize {
        self.propose_for(account(), id, quantity, now)
    }

    fn propose_for(&mut self, scope: orders::Scope, id: &'static str, quantity: i64, now: i64) -> usize {
        self.composed.next = Wish {
            account: scope,
            id,
            quantity,
            probe: false,
        };
        self.operator(OperatorCommand::Reconcile { scope: account() }, now)
    }

    /// What risk says to a purchase of `quantity` at 100, which reserves nothing.
    fn probe(&mut self, quantity: i64, now: i64) -> Result<(), Check> {
        self.composed.next = Wish {
            account: account(),
            id: "probe",
            quantity,
            probe: true,
        };
        self.operator(OperatorCommand::Reconcile { scope: account() }, now);
        self.composed.probed.take().unwrap()
    }

    /// An operator asks to lift the breach's hold at `scope`.
    fn lift(&mut self, scope: Scope, now: i64) -> Result<(), ReleaseError> {
        let source = Engine::Risk;
        self.operator(
            OperatorCommand::ReleaseHold {
                source,
                scope,
                // The test engine picks its hold by the source.
                reason: node::Reason::Operator,
            },
            now,
        );
        self.composed.released.take().unwrap()
    }

    /// The scope, restriction and request count of each breach's hold in force.
    fn breach_holds(&self) -> Vec<(RiskScope, Restriction, u64)> {
        self.node.read(|state| {
            let controls = state.get().views().controls;
            controls
                .get()
                .holds()
                .filter(|hold| hold.key.reason() == HoldReason::Breach)
                .map(|hold| (hold.key.scope(), hold.restriction, hold.occurrences))
                .collect()
        })
    }

    /// A fee effective at 500.
    fn fee(&mut self, id: &str, execution: &str, amount: i64, now: i64) {
        self.fee_at(id, execution, amount, 500, now);
    }

    fn fee_at(&mut self, id: &str, execution: &str, amount: i64, effective_at: i64, now: i64) {
        let fee = ExecutionFee::new(
            account(),
            ids::FeeId::new(id).unwrap(),
            ExecutionId::new(execution).unwrap(),
            Balance::new(Decimal::from(amount), usd()),
            ms(effective_at),
            ids::EvidenceId::new("statement-1").unwrap(),
        )
        .unwrap();
        self.step(now, Input::Accounting(AccountingInput::Fee(fee)));
    }

    fn fill(&mut self, execution: &Execution, now: i64) {
        self.step(now, Input::Venue(VenueFact::Execution(execution.clone())));
    }

    /// Fire the fee grace timer, due at `now`.
    fn expire(&mut self, now: i64) {
        let Selection::Timer(fired) = self.node.select(ms(now), false) else {
            panic!("the grace timer is due")
        };
        self.step(now, Input::Timer(fired));
    }

    fn trading(&self) -> TradingState {
        self.node.read(|state| {
            let controls = state.get().views().controls;
            controls.get().state_at(RiskScope::Account(account()))
        })
    }

    /// The cash of A1, which a report of it lists.
    fn booked_cash(&self) -> i64 {
        i64::try_from(self.cash().0).unwrap()
    }

    /// Cash and waiting fees.
    fn cash(&self) -> (Decimal, Decimal) {
        self.node.read(|state| {
            let books = state.get().views().portfolio;
            let book = books.get().book(&account()).unwrap();
            (
                book.cash().iter().map(|cash| cash.amount()).sum(),
                book.waiting_amount(usd()).unwrap().amount(),
            )
        })
    }

    /// The facts a strategy was told: waiting, overdue and applied fees, and movements.
    fn told_to(&self, tag: StrategyTag) -> [u8; 4] {
        self.node.read(|state| {
            let strategies = state.get().views().strategy;
            let view = strategies
                .get()
                .strategies()
                .find(|view| view.tag == tag)
                .unwrap();
            view.state.try_into().unwrap()
        })
    }

    /// What the owner of the orders was told.
    fn told(&self) -> [u8; 4] {
        self.told_to(common::ME)
    }

    fn reconciled_since(&self, account: &orders::Scope, since: i64) -> bool {
        self.node.read(|state| {
            let books = state.get().views().portfolio;
            BookAccounting(books.get()).reconciled_since(account, ms(since))
        })
    }

    fn fees_resolved(&self, account: &orders::Scope) -> bool {
        self.node.read(|state| {
            let books = state.get().views().portfolio;
            overdue_fees_resolved(books.get(), account)
        })
    }
}

fn execution(id: &str, quantity: i64, at: i64) -> Execution {
    Execution {
        scope: account(),
        instrument: instrument("ACME"),
        client_order_id: ClientOrderId::new("a").unwrap(),
        side: OrderSide::Buy,
        fill: Fill {
            execution_id: ExecutionId::new(id).unwrap(),
            quantity: Quantity::from_decimal(Decimal::from(quantity)).unwrap(),
            price: Price::from_decimal(Decimal::from(100)).unwrap(),
            executed_at: ms(at),
        },
        currency: usd(),
    }
}

fn dec(value: i64) -> Decimal {
    Decimal::from(value)
}

#[test]
fn risk_deducts_a_waiting_fee_and_then_its_booked_debit_once() {
    let mut run = Run::new();
    // 1000 of cash, 500 of it reserved by the working order.
    assert_eq!(run.propose("a", 5, 600), 1);
    assert_eq!(run.probe(5, 601), Ok(()));

    run.fee("fee-1", "exec-1", 100, 602);
    assert_eq!(run.cash(), (dec(1000), dec(100)));
    assert_eq!(run.probe(4, 603), Ok(()));
    assert_eq!(run.probe(5, 604), Err(Check::CashLimit));

    // The fill books 500 and the fee: 400 stays available, as before.
    run.fill(&execution("exec-1", 5, 605), 605);
    assert_eq!(run.cash(), (dec(400), dec(0)));
    assert_eq!(run.probe(4, 606), Ok(()));
    assert_eq!(run.probe(5, 607), Err(Check::CashLimit));
    assert_eq!(run.told(), [1, 0, 1, 0]);

    let deposit = CashMovement::new(
        account(),
        ids::MovementId::new("move-1").unwrap(),
        MovementKind::Deposit,
        Balance::new(dec(100), usd()),
        ms(500),
        ids::EvidenceId::new("statement-1").unwrap(),
    )
    .unwrap();
    run.step(608, Input::Accounting(AccountingInput::Movement(deposit)));
    assert_eq!(run.probe(5, 609), Ok(()));
    assert_eq!(run.told(), [1, 0, 1, 1]);
    // The applied fee is the order owner's alone; the rest is the account's.
    assert_eq!(run.told_to(OTHER), [1, 0, 0, 1]);
}

#[test]
fn a_closed_orders_fee_reaches_its_owner_until_the_order_is_reclaimed() {
    let mut run = Run::holding(1);
    assert_eq!(run.propose("a", 5, 600), 1);
    let first = execution("exec-1", 2, 601);
    let last = execution("exec-2", 3, 602);
    run.fill(&first, 601);
    run.fill(&last, 602);
    run.fee("fee-1", "exec-1", 7, 603);
    assert_eq!(run.cash(), (dec(493), dec(0)));
    assert_eq!(run.told(), [0, 0, 1, 0]);
    assert_eq!(run.told_to(OTHER), [0, 0, 0, 0]);

    // Past the retention, a new order takes the only place.
    assert_eq!(run.propose("b", 1, 900), 1);
    let association = run.node.read(|state| {
        let execution = state.get().views().execution;
        execution.get().association(&last)
    });
    assert_eq!(association, None);
    run.fee("fee-2", "exec-2", 9, 901);
    run.expire(901 + GRACE_MS);
    assert_eq!(run.cash(), (dec(493), dec(9)));
    // Waiting, then overdue, and never applied: only the first fee was.
    assert_eq!(run.told(), [1, 1, 1, 0]);
    assert_eq!(run.told_to(OTHER), [1, 1, 0, 0]);
}

#[test]
fn an_applied_fee_without_a_known_owner_reaches_no_strategy() {
    // The change names no order, or one the execution partition does not hold.
    for named in [None, Some(ClientOrderId::new("gone").unwrap())] {
        let mut run = Run::new();
        run.composed.renamed = Some(named);
        assert_eq!(run.propose("a", 5, 600), 1);
        run.fee("fee-1", "exec-1", 100, 601);
        run.fill(&execution("exec-1", 5, 602), 602);
        assert_eq!(run.cash(), (dec(400), dec(0)));
        // Both are registered for the account and were told of the waiting fee.
        assert_eq!(run.told(), [1, 0, 0, 0]);
        assert_eq!(run.told_to(OTHER), [1, 0, 0, 0]);
    }
}

#[test]
fn an_overdue_fee_holds_its_account_until_every_fee_reconciliation_and_an_operator() {
    let mut run = Run::new();
    // A second account, with no fee and so none overdue.
    let other = orders::Scope::new("V1", "A2").unwrap();
    assert_eq!(run.propose("a", 5, 600), 1);
    run.fee("fee-1", "exec-1", 1, 601);
    run.fee("fee-2", "exec-2", 1, 602);
    run.expire(601 + GRACE_MS);
    assert_eq!(run.trading(), TradingState::Halted);
    run.expire(602 + GRACE_MS);
    // The hold is up: nothing new is sent.
    assert_eq!(run.propose("b", 1, 710), 0);
    // The other account's resolved fees say nothing of this one's.
    assert!(run.fees_resolved(&other));
    assert_eq!(
        run.release(Engine::Controls, 711),
        Some(Err(ReleaseError::FeesUnresolved))
    );

    // Late fills book their fees and release nothing, and one fee of two is not enough.
    run.fill(&execution("exec-1", 2, 712), 712);
    assert_eq!(run.trading(), TradingState::Halted);
    assert_eq!(
        run.release(Engine::Controls, 714),
        Some(Err(ReleaseError::FeesUnresolved))
    );
    run.fill(&execution("exec-2", 3, 715), 715);
    assert_eq!(run.trading(), TradingState::Halted);
    assert_eq!(
        run.release(Engine::Controls, 716),
        Some(Err(ReleaseError::AccountNotReconciled))
    );
    assert_eq!(run.report(account(), 5, run.booked_cash(), 717), 0);

    // A third fee asks for the hold again, so the report before it no longer counts.
    run.fee_at("fee-3", "exec-3", 1, 718, 719);
    run.expire(719 + GRACE_MS);
    run.fill(&execution("exec-3", 1, 900), 900);
    assert_eq!(
        run.release(Engine::Controls, 901),
        Some(Err(ReleaseError::AccountNotReconciled))
    );
    // Nor does another account's.
    assert_eq!(run.report(other, 0, 500, 902), 0);
    assert!(run.reconciled_since(&other, 901));
    assert_eq!(
        run.release(Engine::Controls, 903),
        Some(Err(ReleaseError::AccountNotReconciled))
    );
    assert_eq!(run.report(account(), 6, run.booked_cash(), 904), 0);
    assert_eq!(run.release(Engine::Controls, 905), Some(Ok(())));
    assert_eq!(run.trading(), TradingState::Active);
    assert_eq!(run.told(), [3, 3, 3, 0]);
}

/// The report grace of a waiting fee: while
/// `fee-2` waits, a report that differs by it alone places no hold and releases none.
#[test]
fn a_report_during_a_fee_grace_neither_places_a_hold_nor_releases_one() {
    let mut run = Run::new();
    assert_eq!(run.propose("a", 5, 600), 1);
    run.fee("fee-1", "exec-1", 1, 601);
    run.expire(601 + GRACE_MS);
    assert_eq!(run.trading(), TradingState::Halted);
    run.fill(&execution("exec-1", 4, 702), 702);
    run.fee("fee-2", "exec-2", 1, 703);
    assert_eq!(run.report(account(), 4, run.booked_cash() - 1, 704), 0);
    assert_eq!(
        run.release(Engine::Controls, 705),
        Some(Err(ReleaseError::AccountNotReconciled))
    );
    assert_eq!(run.trading(), TradingState::Halted);

    // Its execution books it; the report that then agrees allows the release.
    run.fill(&execution("exec-2", 1, 706), 706);
    assert_eq!(run.report(account(), 5, run.booked_cash(), 707), 0);
    assert_eq!(run.release(Engine::Controls, 708), Some(Ok(())));
    assert_eq!(run.trading(), TradingState::Active);
}

#[test]
fn execution_confirms_an_execution_its_ledger_dropped_without_booking_it_again() {
    let mut run = Run::new();
    assert_eq!(run.propose("a", 5, 600), 1);
    let first = execution("exec-1", 2, 601);
    run.fill(&first, 601);
    // A later execution drops the first from the ledger.
    run.fill(&execution("exec-2", 1, 900), 900);
    run.fee("fee-1", "exec-1", 7, 901);
    assert_eq!(run.cash(), (dec(700), dec(7)));

    let association = run.node.read(|state| {
        let execution = state.get().views().execution;
        execution.get().association(&first)
    });
    let evidence = ids::EvidenceId::new("record-1").unwrap();
    let input = AccountingInput::Confirmation(confirmation(association.unwrap(), evidence));
    run.step(902, Input::Accounting(input));
    assert_eq!(run.cash(), (dec(693), dec(0)));
    // The ledger no longer names the order, and the fee still reaches its owner alone.
    assert_eq!(run.told(), [1, 0, 1, 0]);
    assert_eq!(run.told_to(OTHER), [1, 0, 0, 0]);
}

fn other_account() -> orders::Scope {
    orders::Scope::new("V1", "A2").unwrap()
}

/// What a broken limit comes to: (cause, rule, measure, measured, cap).
type Broken = (BreachCause, Option<u32>, Measure, Decimal, Decimal);

impl Run {
    /// Rule 1 with at most `quantity` of `ACME` and a gross value of `value`.
    fn cap(&mut self, quantity: i64, value: i64) {
        let mut policy = common::policy(1);
        policy.max_position = Size::from_decimal(dec(quantity)).unwrap();
        policy.max_exposure.notional =
            CurrencyCaps(vec![(usd(), Notional::from_decimal(dec(value)).unwrap())]);
        let config = risk_engine::Config {
            reservations: NonZeroUsize::new(8).unwrap(),
            positions: NonZeroUsize::new(8).unwrap(),
            windows: vec![risk_engine::WindowConfig {
                scope: RiskScope::Node,
                retention: Duration::from_secs(100),
                entries: NonZeroUsize::new(32).unwrap(),
            }],
        };
        self.composed.policies = Policies::new(7, vec![policy], &config).unwrap();
    }

    /// A new reference price of `ACME`, accepted by data.
    fn quote(&mut self, price: i64, now: i64) {
        self.composed.mark = price;
        let record = MarketData::InstrumentRevision {
            instrument: instrument("ACME"),
            revision: 1,
        };
        self.step(now, Input::Market(record));
    }

    fn withdraw(&mut self, amount: i64, now: i64) {
        let withdrawal = CashMovement::new(
            account(),
            ids::MovementId::new("move-1").unwrap(),
            MovementKind::Withdrawal,
            Balance::new(dec(-amount), usd()),
            ms(500),
            ids::EvidenceId::new("statement-1").unwrap(),
        )
        .unwrap();
        self.step(now, Input::Accounting(AccountingInput::Movement(withdrawal)));
    }

    /// Convert `amount` of dollars of A1 into as many euros.
    fn convert(&mut self, amount: i64, now: i64) {
        let eur = Currency::new("EUR", 2).unwrap();
        let conversion = CashConversion::new(
            account(),
            ids::MovementId::new("fx-1").unwrap(),
            Balance::new(dec(-amount), usd()),
            Balance::new(dec(amount), eur),
            ms(500),
            ids::EvidenceId::new("statement-1").unwrap(),
        )
        .unwrap();
        self.step(now, Input::Accounting(AccountingInput::Conversion(conversion)));
    }

    fn broken(&self) -> Vec<Broken> {
        self.composed
            .excesses
            .iter()
            .map(|(cause, excess)| match excess {
                Excess::Breach(b) => (*cause, b.rule.map(|rule| rule.0), b.measure, b.measured, b.cap),
                Excess::Unvalued { .. } => panic!("{excess:?}"),
            })
            .collect()
    }

    fn state_of(&self, scope: RiskScope) -> TradingState {
        self.node.read(|state| {
            let controls = state.get().views().controls;
            controls.get().state_at(scope)
        })
    }
}

fn cash_broken(cause: BreachCause, measured: i64, cap: i64) -> Broken {
    (cause, None, Measure::Cash, dec(measured), dec(cap))
}

#[test]
fn a_withdrawal_is_booked_and_its_account_alone_reduces_only() {
    let mut run = Run::new();
    assert_eq!(run.propose("a", 5, 600), 1);
    // 1000 of cash with 500 reserved: at the cap, nothing is broken.
    run.withdraw(500, 601);
    assert_eq!(run.broken(), []);
    assert_eq!(run.trading(), TradingState::Active);

    let mut run = Run::new();
    assert_eq!(run.propose("a", 5, 600), 1);
    run.withdraw(501, 601);
    assert_eq!(run.cash(), (dec(499), dec(0)));
    assert_eq!(run.broken(), [cash_broken(BreachCause::Movement, 500, 499)]);
    assert_eq!(run.composed.halts, 1);
    assert_eq!(run.trading(), TradingState::ReduceOnly);
    assert_eq!(
        run.state_of(RiskScope::Account(other_account())),
        TradingState::Active
    );
    // The other account's order is admitted, cleared and sent.
    assert_eq!(run.propose_for(other_account(), "other", 1, 602), 1);
}

#[test]
fn a_conversion_out_of_the_reserved_currency_is_judged_as_a_movement() {
    let mut run = Run::new();
    assert_eq!(run.propose("a", 5, 600), 1);
    // The euros it bought do not cover what is reserved in dollars.
    run.convert(501, 601);
    assert_eq!(run.broken(), [cash_broken(BreachCause::Movement, 500, 499)]);
    assert_eq!(run.composed.halts, 1);
    assert_eq!(run.trading(), TradingState::ReduceOnly);
}

#[test]
fn a_waiting_fee_breaks_cash_and_its_booking_does_not_charge_it_again() {
    let mut run = Run::new();
    assert_eq!(run.propose("a", 5, 600), 1);
    // Waiting alone holds nothing.
    run.fee("fee-1", "exec-0", 500, 601);
    assert_eq!(run.broken(), []);
    assert_eq!(run.trading(), TradingState::Active);

    run.fee("fee-2", "exec-1", 1, 602);
    assert_eq!(run.broken(), [cash_broken(BreachCause::Fee, 1001, 1000)]);
    assert_eq!(run.trading(), TradingState::ReduceOnly);

    // The fill books 500 and fee-2: cash is short by the same 1, with fee-1 still waiting.
    run.fill(&execution("exec-1", 5, 603), 603);
    assert_eq!(run.cash(), (dec(499), dec(500)));
    // Judged on the fill and on nothing twice in one turn.
    assert_eq!(run.broken(), [cash_broken(BreachCause::Fill, 500, 499)]);
}

#[test]
fn a_mark_above_an_exposure_cap_restricts_and_a_proven_reduction_still_passes() {
    let mut run = Run::new();
    run.cap(100, 600);
    assert_eq!(run.propose("a", 5, 600), 1);
    run.fill(&execution("exec-1", 5, 601), 601);
    run.quote(120, 602);
    assert_eq!(run.broken(), []);
    run.quote(121, 603);
    assert_eq!(
        run.broken(),
        [(
            BreachCause::Mark,
            Some(1),
            Measure::ExposureNotional,
            dec(605),
            dec(600)
        )]
    );
    assert_eq!(run.state_of(RiskScope::Node), TradingState::ReduceOnly);
    assert_eq!(run.probe(1, 604), Err(Check::ExposureLimit));
    assert_eq!(run.propose("b", -2, 605), 1);
}

#[test]
fn a_fill_beyond_its_order_takes_position_and_exposure_above_their_caps() {
    let mut run = Run::new();
    // The order's 500 is at the value cap, as its 5 are at the quantity cap.
    run.cap(5, 500);
    assert_eq!(run.propose("a", 5, 600), 1);
    run.fill(&execution("exec-1", 6, 601), 601);
    assert_eq!(
        run.broken(),
        [
            (BreachCause::Fill, Some(1), Measure::Position, dec(6), dec(5)),
            (
                BreachCause::Fill,
                Some(1),
                Measure::ExposureNotional,
                dec(600),
                dec(500)
            ),
        ]
    );
    assert_eq!(run.state_of(RiskScope::Node), TradingState::ReduceOnly);
}

#[test]
fn a_breach_report_is_recorded_with_its_cause_and_reads_back() {
    let mut run = Run::new();
    assert_eq!(run.propose("a", 5, 600), 1);
    let fee = ExecutionFee::new(
        account(),
        ids::FeeId::new("fee-1").unwrap(),
        ExecutionId::new("exec-1").unwrap(),
        Balance::new(dec(501), usd()),
        ms(500),
        ids::EvidenceId::new("statement-1").unwrap(),
    )
    .unwrap();
    let received = ReceivedInput {
        turn: TurnId::new(RecordSeq::BEFORE_FIRST.checked_add(10_000).unwrap()).unwrap(),
        now: ms(601),
        source: SourceTag::new(1),
        source_key: None,
        input: Input::Accounting(AccountingInput::Fee(fee)),
    };
    let candidate = run.node.step(&received, &mut run.composed);
    let facts: Vec<Fact> = candidate
        .outputs()
        .iter()
        .filter_map(|envelope| match envelope.output() {
            node::Output::Fact(fact @ (Fact::Breach { .. } | Fact::Hold(_))) => Some(*fact),
            node::Output::Command(_)
            | node::Output::Fact(_)
            | node::Output::Notice(_)
            | node::Output::StrategyRecord(_)
            | node::Output::HoldRequest(_) => None,
        })
        .collect();
    assert!(matches!(
        facts.first(),
        Some(Fact::Breach {
            cause: BreachCause::Fee,
            ..
        })
    ));
    for fact in facts {
        let written = serde_json::to_string(&OutputData::<()>::Fact(fact)).unwrap();
        let read: OutputData<()> = serde_json::from_str(&written).unwrap();
        assert!(
            matches!(read, OutputData::Fact(read) if read == fact),
            "{written}"
        );
    }
}

#[test]
fn a_limit_that_stays_broken_is_reported_and_held_once() {
    let mut run = Run::new();
    run.cap(100, 600);
    assert_eq!(run.propose("a", 5, 600), 1);
    run.fill(&execution("exec-1", 5, 601), 601);
    run.quote(121, 602);
    assert_eq!((run.reports, run.composed.halts), (1, 1));
    let node = (RiskScope::Node, Restriction::ReduceOnly, 1);
    assert_eq!(run.breach_holds(), [node]);

    run.quote(121, 603);
    let quiet = run.outputs;
    for now in 604..640 {
        run.quote(121, now);
        assert_eq!((run.reports, run.composed.halts, run.outputs), (0, 0, quiet));
    }
    assert_eq!(run.breach_holds(), [node]);

    // Another limit breaking meanwhile is reported, also once.
    run.withdraw(501, 640);
    assert_eq!((run.reports, run.composed.halts), (1, 1));
    assert_eq!(run.breach_holds().len(), 2);
    run.quote(121, 641);
    assert_eq!((run.reports, run.composed.halts), (0, 0));
}

#[test]
fn a_breach_hold_is_lifted_only_once_its_limit_holds_again() {
    let mut run = Run::new();
    run.cap(100, 600);
    assert_eq!(run.propose("a", 5, 600), 1);
    run.fill(&execution("exec-1", 5, 601), 601);
    // The cash left after the fill is withdrawn but for nothing reserved: only the value breaks.
    run.quote(121, 602);
    assert_eq!(run.lift(Scope::Node, 603), Err(ReleaseError::LimitBroken));
    assert_eq!(run.trading(), TradingState::ReduceOnly);

    // At the cap the hold may go, and the next breach is reported again.
    run.quote(120, 604);
    assert_eq!(run.lift(Scope::Node, 605), Ok(()));
    assert_eq!(run.trading(), TradingState::Active);
    run.quote(121, 606);
    assert_eq!((run.reports, run.composed.halts), (1, 1));
    assert_eq!(run.trading(), TradingState::ReduceOnly);

    // Cash breaking too: it holds its own hold, not the rule's.
    run.fee("fee-1", "exec-0", 500, 607);
    run.fee("fee-2", "exec-9", 1, 608);
    assert_eq!(run.reports, 1);
    run.quote(120, 609);
    let account = Scope::Account(account());
    assert_eq!(run.lift(account, 610), Err(ReleaseError::LimitBroken));
    assert_eq!(run.lift(Scope::Node, 611), Ok(()));
    assert_eq!(run.trading(), TradingState::ReduceOnly);
}

/// The instrument without a reference is halted and the aggregate's scope reduces only. A halt of
/// the instrument's own rule needs no second request.
#[test]
fn a_value_that_cannot_be_known_asks_for_a_halt_of_the_instrument() {
    let acme = instrument("ACME");
    let halt = (Scope::Instrument(acme), node::Restriction::Halt);
    let reduce = (Scope::Account(account()), node::Restriction::ReduceOnly);
    for (scope, expected) in [
        (RiskScope::Account(account()), vec![halt, reduce]),
        (RiskScope::Instrument(acme), vec![halt]),
    ] {
        let mut mailbox = node::Mailbox::<Test>::new(8).unwrap();
        let turn = TurnId::new(RecordSeq::FIRST).unwrap();
        mailbox
            .begin(turn, Input::Lifecycle(node::LifecycleInput::Start))
            .unwrap();
        mailbox.deliver().unwrap();
        let excess = Excess::Unvalued {
            rule: RuleId(1),
            scope,
            instrument: acme,
        };
        let (holds, _) = ControlsState::new(&controls_config()).unwrap();
        mailbox.risk().excess(BreachCause::Mark, excess, &holds).unwrap();
        let mut asked = Vec::new();
        while let Some(delivery) = mailbox.deliver() {
            let node::Message::HoldRequest(request) = delivery.message else {
                panic!("only holds are asked for")
            };
            assert_eq!(breach_hold(&request).unwrap().rule, Some(RuleId(1)));
            asked.push((request.scope, request.restriction));
        }
        assert_eq!(asked, expected);
    }
}
