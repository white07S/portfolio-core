//! The node of the run: real risk, controls, execution and portfolio partitions, wired the way a
//! program composes them. The strategy is stood in for by an operator command.

use std::num::NonZeroUsize;
use std::time::Duration;

use cache::{Read, State, Write};
use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, OrderSide};
use controls_engine::{
    ApprovalStatus, ApprovalSubject, Approvals, ControlId, ControlsState, Market, SubmitError, Submitted,
};
use data_engine::DataState;
use execution_engine::{Command, ExecutionState};
use instruments::{InstrumentSpec, PriceSign};
use money::{Currency, Price, Quantity};
use node::{
    ApprovalFact, Books, Chain, Code, CommandData, ControlsEmitter, ControlsViews, Correlation, Durable,
    Engine, Engines, Event, ExecutionEmitter, ExecutionViews, Fact, FillViews, HoldChange, HoldRequest,
    Input, LifecycleInput, Node, NodeConfig, OperatorCommand, OperatorInput, Partitions, Persist, Reason,
    ReceivedInput, RiskEmitter, RiskViews, Scope, Severity, SourceTag, StateConfig, StateRefused,
    Subscriptions, Tag, TurnError, VenueFact, Verdict, approval_decision, controls_timer_owner,
    execution_code, fill_code, report_row, submit_code,
};
use orders::{Execution, Status};
use portfolio_engine::PortfolioState;
use risk_engine::{Mark, PassedOrder, Policies, RiskState, View};
use rust_decimal::Decimal;
use strategy_engine::Proposal;
use timers::Calendar;

use crate::common::{self, account, instrument, policies};
use crate::market::{CONTINUOUS, milliseconds, ns, quoted};

/// The client order id of the one order the run proposes.
pub(crate) const ORDER: &str = "order-1";
/// The source tag only the audit monitor speaks under.
pub(crate) const AUDIT: SourceTag = SourceTag::new(5);
/// The approval control of the test register.
const APPROVAL: ControlId = ControlId(5);
/// How long a request for approval waits.
const REQUEST_TTL: Duration = Duration::from_secs(1);

/// A partition no engine of this node uses.
pub(crate) struct Nothing;

impl State for Nothing {
    type Config = ();
    type Error = std::convert::Infallible;
    fn try_new((): &()) -> Result<Self, Self::Error> {
        Ok(Self)
    }
    fn copy_from(&mut self, _: &Self) {}
}

impl Persist for Nothing {
    type Data = ();
    fn empty_data(&self) {}
    fn save(&self, (): &mut ()) {}
    fn restore(&mut self, (): &()) -> Result<(), StateRefused> {
        Ok(())
    }
}

/// Risk's or controls' state as a partition of a journalled node. Neither engine saves its
/// state yet, and this run takes no snapshot, so there is nothing to save and a restore is
/// refused.
pub(crate) struct Unsaved<S>(pub(crate) S);

impl<S: State> State for Unsaved<S> {
    type Config = S::Config;
    type Error = S::Error;
    fn try_new(config: &S::Config) -> Result<Self, S::Error> {
        S::try_new(config).map(Self)
    }
    fn copy_from(&mut self, source: &Self) {
        self.0.copy_from(&source.0);
    }
}

impl<S: State> Persist for Unsaved<S> {
    type Data = ();
    fn empty_data(&self) {}
    fn save(&self, (): &mut ()) {}
    fn restore(&mut self, (): &()) -> Result<(), StateRefused> {
        Err(StateRefused)
    }
}

impl node::ControlsState for Unsaved<ControlsState> {
    fn apply_fault_hold(&mut self, code: Code, now: Timestamp) -> HoldChange {
        node::ControlsState::apply_fault_hold(&mut self.0, code, now)
    }
    fn fault_hold(&self) -> Option<Code> {
        node::ControlsState::fault_hold(&self.0)
    }
}

pub(crate) struct Trading;

impl Chain for Trading {
    type Intent = ();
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

impl Partitions for Trading {
    type Data = Nothing;
    type Strategy = Nothing;
    type Risk = Unsaved<RiskState>;
    type Controls = Unsaved<ControlsState>;
    type Execution = ExecutionState;
    type Portfolio = PortfolioState;
}

impl Durable for Trading {
    type CommandData = CommandData;

    fn command_data(command: &Command) -> CommandData {
        CommandData::from(command)
    }
}

/// The venue's one instrument: whole shares, cents, USD.
pub(crate) fn spec() -> InstrumentSpec {
    InstrumentSpec::new(
        Decimal::new(1, 2),
        Decimal::ONE,
        Decimal::ZERO,
        usd(),
        PriceSign::Positive,
    )
    .unwrap()
}

pub(crate) fn usd() -> Currency {
    Currency::new("USD", 2).unwrap()
}

fn failed(code: Code) -> TurnError {
    TurnError {
        code,
        scope: Scope::Node,
        correlation: Correlation::default(),
    }
}

/// What the program holds beside the partitions: the references risk and controls read.
pub(crate) struct Composed {
    data: DataState,
    calendar: Calendar,
    /// The strategy's book of 100 ACME, so that a sale only reduces.
    held: common::Risk,
    policies: Policies,
}

impl Composed {
    pub(crate) fn new() -> Self {
        Self {
            data: quoted(500),
            calendar: milliseconds(),
            held: common::risk(),
            policies: policies(&[1]),
        }
    }

    fn risk_view<T>(&self, now: Timestamp, decide: impl FnOnce(&Policies, &View<'_>) -> T) -> T {
        let marks = [Mark {
            instrument: instrument("ACME"),
            currency: usd(),
            revision: 1,
            reference: Some(Price::from_decimal(Decimal::ONE_HUNDRED).unwrap()),
            closed: false,
        }];
        decide(
            &self.policies,
            &View {
                now,
                spec: spec(),
                spec_revision: 1,
                marks: &marks,
                books: &[self.held.book()],
            },
        )
    }
}

impl Engines<Trading> for Composed {
    fn risk(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        mut state: Write<'_, Unsaved<RiskState>>,
        views: RiskViews<'_, Trading>,
        mut out: RiskEmitter<'_, Trading>,
    ) -> Result<(), TurnError> {
        match event {
            // The operator input stands in for a strategy's intent.
            Event::Input(Input::Operator(OperatorInput {
                command: OperatorCommand::Reconcile { .. },
                ..
            })) => {
                let proposal = Proposal {
                    client_order_id: ClientOrderId::new(ORDER).unwrap(),
                    account: account(),
                    instrument: instrument("ACME"),
                    side: OrderSide::Sell,
                    quantity: Quantity::from_decimal(Decimal::TEN).unwrap(),
                    limit: Price::from_decimal(Decimal::ONE_HUNDRED).unwrap(),
                    phase: CONTINUOUS,
                    deadline: ns(9_000_000_000),
                };
                // The strategy holds what its book holds.
                let held = Quantity::from_decimal(Decimal::ONE_HUNDRED).unwrap();
                let state = &mut state.get_mut().0;
                state
                    .book_unreserved_fill(&common::owner("ACME"), OrderSide::Buy, held)
                    .unwrap();
                let passed = self
                    .risk_view(received.now, |policies, view| {
                        state.admit(policies, view, common::ME, &proposal)
                    })
                    .expect("admitted");
                out.passed(passed).unwrap();
            }
            Event::Fact(Fact::Approval(ApprovalFact {
                status: ApprovalStatus::Approved,
                order: Some(terms),
                ..
            })) => {
                let waiting = views.controls.get().0.approval_of(terms.client_order_id);
                let Some(ApprovalSubject::Order {
                    proposal,
                    strategy,
                    generation,
                }) = waiting.map(|entry| entry.subject)
                else {
                    panic!("an approved order has its proposal")
                };
                let passed = self
                    .risk_view(received.now, |policies, view| {
                        state
                            .get_mut()
                            .0
                            .recheck(policies, view, strategy, &proposal, generation)
                    })
                    .expect("still admitted");
                out.passed(passed).unwrap();
            }
            Event::Input(_) | Event::Fact(_) => {}
        }
        Ok(())
    }

    fn check(
        &mut self,
        _: &ReceivedInput,
        (): (),
        _: Write<'_, Unsaved<RiskState>>,
        _: RiskViews<'_, Trading>,
        _: RiskEmitter<'_, Trading>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn controls(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        mut state: Write<'_, Unsaved<ControlsState>>,
        _: ControlsViews<'_, Trading>,
        mut out: ControlsEmitter<'_, Trading>,
    ) -> Result<(), TurnError> {
        let (state, now) = (&mut state.get_mut().0, received.now);
        if let Some(healthy) = node::audit_log_health(received, AUDIT) {
            state.audit_log(healthy, now, &mut out).unwrap();
        }
        match event {
            // The operator releases the startup hold.
            Event::Input(Input::Operator(OperatorInput {
                command: OperatorCommand::ReleaseHold { .. },
                principal,
                ..
            })) => {
                common::ready(state);
                let id = common::startup_id(state);
                assert!(state.release_by_operator(id, *principal, now).result.is_ok());
            }
            Event::Input(Input::Approval(approval)) => state
                .decide_approval(&approval_decision(approval), now, &mut out)
                .unwrap(),
            Event::Input(Input::Lifecycle(LifecycleInput::Start)) => {
                state.restart_approvals(now, &mut out).unwrap();
            }
            Event::Input(Input::Timer(fired)) if controls_timer_owner(fired.timer_id) == Some(APPROVAL) => {
                state.fire_approvals(fired.scheduled_at, now, &mut out).unwrap();
            }
            Event::Input(_) | Event::Fact(_) => {}
        }
        Ok(())
    }

    fn clear(
        &mut self,
        received: &ReceivedInput,
        order: PassedOrder,
        mut state: Write<'_, Unsaved<ControlsState>>,
        views: ControlsViews<'_, Trading>,
        mut out: ControlsEmitter<'_, Trading>,
    ) -> Result<(), TurnError> {
        let ttl = views.execution.get().command_ttl();
        let market = Market {
            calendar: &self.calendar,
            data: &self.data,
        };
        match state
            .get_mut()
            .0
            .submit(order, market, ttl, received.now, &mut out)
        {
            Ok((submitted, _)) => out.cleared(submitted).unwrap(),
            Err((_, SubmitError::Refused(refusal))) => panic!("refused: {refusal:?}"),
            Err((_, error)) => return Err(failed(submit_code(&error).unwrap())),
        }
        Ok(())
    }

    fn place(
        &mut self,
        received: &ReceivedInput,
        order: Submitted,
        mut state: Write<'_, ExecutionState>,
        _: ExecutionViews<'_, Trading>,
        mut out: ExecutionEmitter<'_, Trading>,
    ) -> Result<(), TurnError> {
        let state = state.get_mut();
        match order {
            Submitted::Cleared(cleared) => state.place(cleared, received.now, &mut out),
            Submitted::Awaiting(awaiting) => state.await_approval(awaiting, received.now, &mut out),
        }
        .map_err(|error| failed(execution_code(&error)))
    }

    fn execution(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        mut state: Write<'_, ExecutionState>,
        _: ExecutionViews<'_, Trading>,
        mut out: ExecutionEmitter<'_, Trading>,
    ) -> Result<(), TurnError> {
        let state = state.get_mut();
        match event {
            Event::Input(Input::Venue(VenueFact::CommandDelivery {
                command_id,
                client_order_id,
                outcome,
            })) => state.delivery(*command_id, *client_order_id, outcome, received.now, &mut out),
            Event::Input(Input::Venue(VenueFact::Order {
                scope,
                client_order_id,
                event,
            })) => state.venue_event(*scope, *client_order_id, event, received.now, &mut out),
            Event::Input(Input::Venue(VenueFact::ReconciliationRow {
                request_id,
                scope,
                row,
            })) => {
                state.report_row(*request_id, *scope, report_row(row), received.now);
                Ok(())
            }
            Event::Input(_) | Event::Fact(_) => Ok(()),
        }
        .map_err(|error| failed(execution_code(&error)))
    }

    fn fill(
        &mut self,
        received: &ReceivedInput,
        execution: &Execution,
        mut state: Write<'_, ExecutionState>,
        books: Books<'_, PortfolioState>,
        _: FillViews<'_, Trading>,
        mut out: ExecutionEmitter<'_, Trading>,
    ) -> Result<(), TurnError> {
        state
            .get_mut()
            .fill(execution, received.now, books, &mut out)
            .map_err(|error| failed(fill_code(&error)))
    }

    /// Tells the desk, by a notice, that a send has no known outcome.
    fn apply_hold(
        &mut self,
        _: &ReceivedInput,
        request: HoldRequest,
        _: Write<'_, Unsaved<ControlsState>>,
        _: ControlsViews<'_, Trading>,
        mut out: ControlsEmitter<'_, Trading>,
    ) -> Result<(), TurnError> {
        if request.reason == Reason::Fault(Code::DeliveryUnknown) {
            out.notice(
                Severity::Warning,
                Code::DeliveryUnknown,
                request.scope,
                Correlation::default(),
            )
            .unwrap();
        }
        Ok(())
    }

    fn preventative(
        &mut self,
        _: &ReceivedInput,
        _: Write<'_, Unsaved<ControlsState>>,
        _: ControlsViews<'_, Trading>,
        _: ControlsEmitter<'_, Trading>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn permit(
        &mut self,
        received: &ReceivedInput,
        command: &Command,
        state: Read<'_, Unsaved<ControlsState>>,
        _: ControlsViews<'_, Trading>,
        _: ControlsEmitter<'_, Trading>,
    ) -> Result<Verdict, TurnError> {
        let clearance = command.clearance().expect("a cancel is not asked about");
        let market = Market {
            calendar: &self.calendar,
            data: &self.data,
        };
        Ok(match state.get().0.recheck(clearance, market, received.now) {
            Ok(_) => Verdict::Permit,
            Err(_) => Verdict::Refuse {
                code: Code::TradingHalted,
            },
        })
    }
}

/// The order's status in the node's committed state.
pub(crate) fn status(node: &Node<Trading>) -> Option<Status> {
    node.read(|state| {
        let id = ClientOrderId::new(ORDER).unwrap();
        let views = state.get().views();
        views
            .execution
            .get()
            .order(&id)
            .map(|tracked| tracked.order().status())
    })
}

/// The `execution.venues` entry of the venue, which the orders client checks against its own.
pub(crate) fn venues() -> serde_json::Value {
    serde_json::json!([{"venue": "V1", "behaviour": {"duplicate_send": "idempotent"}}])
}

/// A node on which every order waits for an approval.
pub(crate) fn node() -> Node<Trading> {
    let controls =
        common::without_approvals(4).with_approvals(Approvals::new(Vec::new(), REQUEST_TTL, 4).unwrap());
    let execution = serde_json::from_value(serde_json::json!({
        "venues": venues(),
        "id_namespace": "node-a",
        "command_ttl": 5_000_000_000_u64,
        "capacity": {"orders": 8, "report_rows": 8, "report_step": 8, "sweep_step": 1},
        "ledger": {"capacity": 8, "retention": 1_000_000_000_u64}
    }))
    .unwrap();
    let portfolio = serde_json::from_value(serde_json::json!({
        "books": [{
            "venue": "V1", "account": "A1",
            "opening_cash": [{"currency": "USD", "scale": 2, "amount": "100000"}],
            "limits": {"positions": 2, "lots_per_position": 4, "currencies": 1},
            "accounting_sources": []
        }],
        "accounting_capacity": 4,
        "waiting_fee_capacity": 2,
        "fee_execution_grace": 100,
        "report_max_age": 1_000_000_000_u64,
        "capacity": {"report_rows": 8, "comparison_step": 8, "foreign_evidence": 4}
    }))
    .unwrap();
    let risk = risk_engine::Config {
        reservations: NonZeroUsize::new(8).unwrap(),
        positions: NonZeroUsize::new(8).unwrap(),
        windows: vec![risk_engine::WindowConfig {
            scope: risk_engine::RiskScope::Node,
            retention: Duration::from_secs(100),
            entries: NonZeroUsize::new(32).unwrap(),
        }],
    };
    let mut subscriptions = Subscriptions::new();
    for (tag, engine) in [
        (Tag::OperatorInput, Engine::Risk),
        (Tag::OperatorInput, Engine::Controls),
        (Tag::ApprovalInput, Engine::Controls),
        (Tag::VenueInput, Engine::Controls),
        (Tag::LifecycleInput, Engine::Controls),
        (Tag::TimerInput, Engine::Controls),
        (Tag::ApprovalFact, Engine::Risk),
        (Tag::VenueInput, Engine::Execution),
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
            strategy: (),
            risk,
            controls,
            execution,
            portfolio,
        },
    })
    .unwrap()
}
