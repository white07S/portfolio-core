//! Approvals in whole turns: real risk, controls and execution partitions, from an intent that
//! waits to its command, or to a closed order and a freed reservation.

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
use std::time::Duration;

use cache::{Read, State, Write};
use clock::Timestamp;
use common::{APPROVER, account, instrument, policies};
use contracts::{ClientOrderId, CommandId, OrderSide};
use controls_engine::{
    ApprovalStatus, ApprovalSubject, Approvals, ControlId, ControlsState, DecisionCode, Market, ReleaseError,
    SubmitError, Submitted,
};
use data_engine::DataState;
use engines::Counter;
use execution_engine::{Command, ExecutionState, Settings, SweepProgress};
use instruments::{InstrumentSpec, PriceSign};
use journal::{Disposition, RecordSeq, TurnId};
use market::{CONTINUOUS, milliseconds, ns, quoted};
use market_data::SourceTag;
use money::{Currency, Price, Quantity};
use node::{
    Approval, ApprovalFact, Books, Chain, Code, CommandData, ControlsEmitter, ControlsViews, Engine, Engines,
    Event, ExecutionEmitter, ExecutionSnapshot, ExecutionViews, Fact, FillViews, HoldRequest, Input,
    LifecycleInput, Node, NodeConfig, OperatorCommand, OperatorInput, OutputData, Partitions, Persist,
    Reason, ReceivedInput, RiskEmitter, RiskViews, Scope, Selection, StateConfig, Subscriptions, Tag,
    TurnError, VenueFact, Verdict, approval_decision, controls_timer_owner, execution_code, fill_code,
    killed_scope, risk_scope, submit_code,
};
use orders::{Execution, OrderEvent, Status};
use portfolio_engine::PortfolioState;
use risk_engine::{Mark, PassedOrder, Policies, RiskState, View};
use rust_decimal::Decimal;
use strategy_engine::Proposal;
use timers::Calendar;

const APPROVAL: ControlId = ControlId(5);
const REQUEST_TTL: Duration = Duration::from_millis(1_000);

/// `millis` milliseconds in: command deadlines are whole milliseconds.
fn ms(millis: i64) -> Timestamp {
    ns(millis * 1_000_000)
}

struct Test;

impl Chain for Test {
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

impl Partitions for Test {
    type Data = Counter;
    type Strategy = Counter;
    type Risk = RiskState;
    type Controls = ControlsState;
    type Execution = ExecutionState;
    type Portfolio = PortfolioState;
}

fn failed(code: Code) -> TurnError {
    TurnError {
        code,
        scope: Scope::Node,
        correlation: node::Correlation::default(),
    }
}

/// What the composition holds beside the partitions: the references risk and controls read.
struct Composed {
    data: DataState,
    calendar: Calendar,
    /// Holds 100 ACME, so that a sale only reduces.
    held: common::Risk,
    policies: Policies,
    /// The order the next operator input proposes.
    next: &'static str,
    /// What each release of a kill's hold gave.
    releases: Vec<Result<(), ReleaseError>>,
}

impl Composed {
    fn new() -> Self {
        Self {
            data: quoted(500),
            calendar: milliseconds(),
            held: common::risk(),
            policies: policies(&[1]),
            next: "a",
            releases: Vec::with_capacity(4),
        }
    }

    fn risk_view<T>(&self, now: Timestamp, decide: impl FnOnce(&Policies, &View<'_>) -> T) -> T {
        let spec = InstrumentSpec::new(
            Decimal::new(1, 2),
            Decimal::ONE,
            Decimal::ZERO,
            Currency::new("USD", 2).unwrap(),
            PriceSign::Positive,
        )
        .unwrap();
        let marks = [Mark {
            instrument: instrument("ACME"),
            currency: Currency::new("USD", 2).unwrap(),
            revision: 1,
            reference: Some(Price::from_decimal(Decimal::from(100)).unwrap()),
            closed: false,
        }];
        decide(
            &self.policies,
            &View {
                now,
                spec,
                spec_revision: 1,
                marks: &marks,
                books: &[self.held.book()],
            },
        )
    }
}

impl Engines<Test> for Composed {
    fn risk(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        mut state: Write<'_, RiskState>,
        views: RiskViews<'_, Test>,
        mut out: RiskEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        match event {
            // The strategy holds what the book holds.
            Event::Input(Input::Operator(OperatorInput {
                command: OperatorCommand::ReleaseHold { .. },
                ..
            })) => {
                let owner = common::owner("ACME");
                let held = Quantity::from_decimal(Decimal::ONE_HUNDRED).unwrap();
                state
                    .get_mut()
                    .book_unreserved_fill(&owner, OrderSide::Buy, held)
                    .unwrap();
            }
            // The operator input stands in for a strategy's intent.
            Event::Input(Input::Operator(OperatorInput {
                command: OperatorCommand::Reconcile { .. },
                ..
            })) => {
                let proposal = Proposal {
                    client_order_id: ClientOrderId::new(self.next).unwrap(),
                    account: account(),
                    instrument: instrument("ACME"),
                    side: OrderSide::Sell,
                    quantity: Quantity::from_decimal(Decimal::TEN).unwrap(),
                    limit: Price::from_decimal(Decimal::from(100)).unwrap(),
                    phase: CONTINUOUS,
                    deadline: ns(9_000_000_000),
                };
                let passed = self
                    .risk_view(received.now, |policies, view| {
                        state.get_mut().admit(policies, view, common::ME, &proposal)
                    })
                    .expect("admitted");
                out.passed(passed).unwrap();
            }
            Event::Fact(Fact::Approval(ApprovalFact {
                status: ApprovalStatus::Approved,
                order: Some(terms),
                ..
            })) => {
                let waiting = views
                    .controls
                    .get()
                    .approval_of(terms.client_order_id)
                    .map(|entry| entry.subject);
                let Some(ApprovalSubject::Order {
                    proposal,
                    strategy,
                    generation,
                }) = waiting
                else {
                    panic!("an approved order has its proposal")
                };
                let checked = self.risk_view(received.now, |policies, view| {
                    state
                        .get_mut()
                        .recheck(policies, view, strategy, &proposal, generation)
                });
                match checked {
                    Ok(passed) => out.passed(passed).unwrap(),
                    Err(_) => out.recheck_failed(proposal.client_order_id).unwrap(),
                }
            }
            Event::Fact(Fact::Order(change)) if change.status == Status::NeverSent => {
                state.get_mut().release(change.client_order_id).unwrap();
            }
            Event::Input(_) | Event::Fact(_) => {}
        }
        Ok(())
    }

    fn check(
        &mut self,
        _: &ReceivedInput,
        (): (),
        _: Write<'_, RiskState>,
        _: RiskViews<'_, Test>,
        _: RiskEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn controls(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        mut state: Write<'_, ControlsState>,
        views: ControlsViews<'_, Test>,
        mut out: ControlsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        let (state, now) = (state.get_mut(), received.now);
        match event {
            Event::Input(Input::Operator(input)) => match input.command {
                // Controls' own holds here are the kill switch's.
                OperatorCommand::ReleaseHold {
                    source: Engine::Controls,
                    ..
                } => {
                    let id = state
                        .holds()
                        .find(|hold| hold.key.reason() == controls_engine::Reason::Kill)
                        .map(|hold| hold.id)
                        .unwrap();
                    let released = state.release_kill(id, input.principal, views.execution.get(), now);
                    self.releases.push(released.result.map(drop));
                }
                OperatorCommand::Kill { scope } => {
                    state
                        .kill(risk_scope(scope), input.principal, now, &mut out)
                        .unwrap();
                    state.sweep_approvals(now, &mut out).unwrap();
                }
                OperatorCommand::ReleaseHold { .. } => {
                    common::ready(state);
                    let id = common::startup_id(state);
                    assert!(state.release_by_operator(id, input.principal, now).result.is_ok());
                }
                OperatorCommand::Halt { .. } => {
                    state
                        .place_by_operator(
                            risk_engine::RiskScope::Node,
                            controls_engine::Restriction::Halt,
                            input.principal,
                            now,
                        )
                        .unwrap();
                    state.sweep_approvals(now, &mut out).unwrap();
                }
                OperatorCommand::Cancel { .. } | OperatorCommand::Reconcile { .. } => {}
            },
            Event::Input(Input::Approval(approval)) => state
                .decide_approval(&approval_decision(approval), now, &mut out)
                .unwrap(),
            Event::Input(Input::Lifecycle(LifecycleInput::Start)) => {
                state.restart_approvals(now, &mut out).unwrap();
                state.sweep_approvals(now, &mut out).unwrap();
            }
            Event::Input(Input::Timer(fired)) if controls_timer_owner(fired.timer_id) == Some(APPROVAL) => {
                state.fire_approvals(fired.scheduled_at, now, &mut out).unwrap();
            }
            Event::Fact(Fact::Order(change)) if change.status == Status::NeverSent => {
                state.order_closed(change.client_order_id, now, &mut out).unwrap();
            }
            Event::Fact(Fact::ApprovalRecheckFailed { client_order_id }) => {
                state.recheck_failed(*client_order_id, now, &mut out).unwrap();
            }
            Event::Input(_) | Event::Fact(_) => {}
        }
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
            // The reservation of a first refusal is the production chain's to release.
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
        _: ExecutionViews<'_, Test>,
        mut out: ExecutionEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        let state = state.get_mut();
        match event {
            Event::Input(Input::Operator(OperatorInput {
                command: OperatorCommand::Cancel { client_order_id },
                ..
            })) => state.cancel(*client_order_id, None, received.now, &mut out),
            Event::Fact(Fact::Approval(ApprovalFact {
                status: ApprovalStatus::Denied | ApprovalStatus::Expired | ApprovalStatus::Withdrawn,
                order: Some(terms),
                ..
            })) => state.approval_ended(terms.client_order_id, received.now, &mut out),
            Event::Fact(Fact::Hold(change)) => match killed_scope(change) {
                Some(scope) => state.kill(scope, &mut out),
                None => Ok(()),
            },
            Event::Input(Input::Venue(VenueFact::Order {
                scope,
                client_order_id,
                event,
            })) => state.venue_event(*scope, *client_order_id, event, received.now, &mut out),
            Event::Input(Input::Lifecycle(LifecycleInput::SweepContinue)) => {
                state.sweep(received.now, &mut out)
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
        _: &ReceivedInput,
        _: HoldRequest,
        _: Write<'_, ControlsState>,
        _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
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
        received: &ReceivedInput,
        command: &Command,
        state: Read<'_, ControlsState>,
        _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>,
    ) -> Result<Verdict, TurnError> {
        let clearance = command.clearance().expect("a cancel is not asked about");
        let market = Market {
            calendar: &self.calendar,
            data: &self.data,
        };
        Ok(match state.get().recheck(clearance, market, received.now) {
            Ok(_) => Verdict::Permit,
            Err(_) => Verdict::Refuse {
                code: Code::TradingHalted,
            },
        })
    }
}

fn execution_settings() -> Settings {
    serde_json::from_value(serde_json::json!({
        "id_namespace": "node-a",
        "command_ttl": 5_000_000,
        "capacity": {"orders": 8, "report_rows": 8, "report_step": 8, "sweep_step": 1},
        "ledger": {"capacity": 8, "retention": 1_000_000_000}
    }))
    .unwrap()
}

fn node() -> Node<Test> {
    let controls =
        common::without_approvals(4).with_approvals(Approvals::new(Vec::new(), REQUEST_TTL, 4).unwrap());
    let portfolio: portfolio_engine::Settings = serde_json::from_value(serde_json::json!({
        "books": [{
            "venue": "V1", "account": "A1",
            "opening_cash": [{"currency": "USD", "scale": 2, "amount": "100000"}],
            "limits": {"positions": 2, "lots_per_position": 4, "currencies": 1},
            "accounting_sources": []
        }],
        "accounting_capacity": 4,
        "waiting_fee_capacity": 2,
        "fee_execution_grace": 100,
        "report_max_age": 1000000000,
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
        (Tag::OperatorInput, Engine::Execution),
        (Tag::ApprovalInput, Engine::Controls),
        (Tag::LifecycleInput, Engine::Controls),
        (Tag::TimerInput, Engine::Controls),
        (Tag::ApprovalFact, Engine::Risk),
        (Tag::ApprovalFact, Engine::Execution),
        (Tag::OrderFact, Engine::Risk),
        (Tag::OrderFact, Engine::Controls),
        (Tag::RecheckFact, Engine::Controls),
        (Tag::HoldFact, Engine::Execution),
        (Tag::VenueInput, Engine::Execution),
        (Tag::LifecycleInput, Engine::Execution),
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
            execution: execution_settings(),
            portfolio,
        },
    })
    .unwrap()
}

struct Run {
    node: Node<Test>,
    composed: Composed,
    turns: u64,
}

impl Run {
    /// A node whose startup hold is released.
    fn new() -> Self {
        let mut run = Self {
            node: node(),
            composed: Composed::new(),
            turns: 0,
        };
        run.operator(
            OperatorCommand::ReleaseHold {
                source: Engine::Kernel,
                scope: Scope::Node,
                reason: Reason::Startup,
            },
            500,
        );
        run
    }

    fn step(&mut self, now: i64, input: Input) -> Vec<OutputData<CommandData>> {
        self.turns += 1;
        let received = ReceivedInput {
            turn: TurnId::new(RecordSeq::BEFORE_FIRST.checked_add(self.turns * 100).unwrap()).unwrap(),
            now: ms(now),
            source: SourceTag::new(1),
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
        let outputs: Vec<OutputData<CommandData>> = candidate
            .outputs()
            .iter()
            .map(|envelope| match envelope.output() {
                node::Output::Command(command) => OutputData::Command(CommandData::from(command)),
                node::Output::Fact(fact) => OutputData::Fact(*fact),
                node::Output::Notice(notice) => OutputData::Notice(*notice),
                node::Output::HoldRequest(request) => OutputData::HoldRequest(*request),
            })
            .collect();
        candidate.commit();
        // Every output has a journal form that reads back.
        for output in &outputs {
            let text = serde_json::to_string(output).unwrap();
            let read: OutputData<CommandData> = serde_json::from_str(&text).unwrap();
            assert_eq!(serde_json::to_string(&read).unwrap(), text);
        }
        outputs
    }

    fn operator(&mut self, command: OperatorCommand, now: i64) -> Vec<OutputData<CommandData>> {
        let input = OperatorInput {
            command_id: CommandId::new("op-1").unwrap(),
            principal: common::OPERATOR,
            expires_at: clock::Timestamp::from_unix_nanos(3_000_000_000_000),
            command,
        };
        self.step(now, Input::Operator(input))
    }

    fn propose(&mut self, id: &'static str, now: i64) -> Vec<OutputData<CommandData>> {
        self.composed.next = id;
        self.operator(OperatorCommand::Reconcile { scope: account() }, now)
    }

    /// The decision on a published request, as the port would send it.
    fn answer(&mut self, request: ApprovalFact, approved: bool, now: i64) -> Vec<OutputData<CommandData>> {
        let approval = Approval {
            request_id: request.request_id,
            approved,
            scope: request.scope,
            principal: APPROVER,
            expires_at: ms(now + 500),
        };
        self.step(now, Input::Approval(approval))
    }

    fn status(&self, id: &str) -> Option<Status> {
        let id = ClientOrderId::new(id).unwrap();
        self.node.read(|state| {
            let views = state.get().views();
            let execution = views.execution.get();
            execution.order(&id).map(|tracked| tracked.order().status())
        })
    }

    fn reservations(&self) -> usize {
        self.node
            .read(|state| state.get().views().risk.get().reservations().len())
    }
}

fn request(outputs: &[OutputData<CommandData>]) -> ApprovalFact {
    outputs
        .iter()
        .find_map(|output| match output {
            OutputData::Fact(Fact::Approval(fact)) => Some(*fact),
            OutputData::Command(_)
            | OutputData::Fact(_)
            | OutputData::Notice(_)
            | OutputData::HoldRequest(_) => None,
        })
        .expect("an approval fact")
}

fn commands(outputs: &[OutputData<CommandData>]) -> usize {
    outputs
        .iter()
        .filter(|output| matches!(output, OutputData::Command(_)))
        .count()
}

#[test]
fn an_order_waits_and_its_approval_sends_it_once() {
    let mut run = Run::new();
    let outputs = run.propose("a", 600);
    let waiting = request(&outputs);
    assert_eq!(waiting.status, ApprovalStatus::Pending);
    assert_eq!(commands(&outputs), 0);
    assert_eq!(run.status("a"), Some(Status::WaitingForApproval));
    assert_eq!(run.reservations(), 1);

    let outputs = run.answer(waiting, true, 700);
    assert_eq!(request(&outputs).status, ApprovalStatus::Approved);
    assert_eq!(commands(&outputs), 1);
    assert_eq!(run.status("a"), Some(Status::PendingNew));
    // The recheck used the reservation it had.
    assert_eq!(run.reservations(), 1);

    let outputs = run.answer(waiting, true, 800);
    assert!(outputs.is_empty(), "{outputs:?}");
}

#[test]
fn a_denial_an_expiry_a_cancel_and_a_hold_close_the_order_and_free_it() {
    let mut run = Run::new();
    let waiting = request(&run.propose("a", 600));
    let outputs = run.answer(waiting, false, 700);
    assert_eq!(commands(&outputs), 0);
    assert_eq!(run.status("a"), Some(Status::NeverSent));
    assert_eq!(run.reservations(), 0);

    // Expiry is observed by the timer, with no market event.
    run.propose("b", 800);
    let Selection::Timer(fired) = run.node.select(ms(1_800), false) else {
        panic!("the expiry timer is due")
    };
    run.step(1_800, Input::Timer(fired));
    assert_eq!(run.status("b"), Some(Status::NeverSent));
    assert_eq!(run.reservations(), 0);

    let waiting = request(&run.propose("c", 1_900));
    let outputs = run.operator(
        OperatorCommand::Cancel {
            client_order_id: ClientOrderId::new("c").unwrap(),
        },
        2_000,
    );
    // The cancel ends the request, and that is published.
    let withdrawn = request(&outputs);
    assert_eq!(
        (withdrawn.request_id, withdrawn.status),
        (waiting.request_id, ApprovalStatus::Withdrawn)
    );
    assert_eq!(run.status("c"), Some(Status::NeverSent));
    assert_eq!(run.reservations(), 0);
    let outputs = run.answer(waiting, true, 2_050);
    assert_eq!(commands(&outputs), 0);

    run.propose("d", 2_100);
    run.operator(OperatorCommand::Halt { scope: Scope::Node }, 2_200);
    assert_eq!(run.status("d"), Some(Status::NeverSent));
    assert_eq!(run.reservations(), 0);
}

#[test]
fn an_approval_after_the_cut_off_closes_the_order() {
    let mut run = Run::new();
    let waiting = request(&run.propose("a", 4_999));
    let outputs = run.answer(waiting, true, 5_000);
    assert_eq!(commands(&outputs), 0);
    assert!(outputs.iter().any(|output| matches!(
        output,
        OutputData::Fact(Fact::Evidence(evidence)) if evidence.decision == DecisionCode::ApprovalStale
    )));
    assert_eq!(run.status("a"), Some(Status::NeverSent));
    assert_eq!(run.reservations(), 0);
}

#[test]
fn a_waiting_order_is_saved_and_restored_without_a_command() {
    let mut run = Run::new();
    run.propose("a", 600);
    let mut restored = ExecutionState::try_new(&execution_settings()).unwrap();
    let mut saved: ExecutionSnapshot = restored.empty_data();
    run.node
        .read(|state| state.get().views().execution.get().save(&mut saved));
    let text = serde_json::to_string(&saved).unwrap();
    Persist::restore(&mut restored, &serde_json::from_str(&text).unwrap()).unwrap();
    let id = ClientOrderId::new("a").unwrap();
    let tracked = restored.order(&id).unwrap();
    assert_eq!(tracked.order().status(), Status::WaitingForApproval);
    assert_eq!((tracked.place(), restored.issued()), (None, 0));
    // A waiting order never has a place command.
    let forged = text.replace(
        "\"place\":null",
        "\"place\":{\"command_id\":\"node-a-0\",\"deadline_ms\":1}",
    );
    assert!(Persist::restore(&mut restored, &serde_json::from_str(&forged).unwrap()).is_err());
}

#[test]
fn a_start_asks_for_nothing_where_each_order_is_approved() {
    let mut run = Run::new();
    let outputs = run.step(600, Input::Lifecycle(LifecycleInput::Start));
    assert!(
        !outputs
            .iter()
            .any(|output| matches!(output, OutputData::Fact(Fact::Approval(_))))
    );
}

#[test]
fn a_wait_and_its_approval_allocate_nothing() {
    let mut run = Run::new();
    let input = |input, now| ReceivedInput {
        turn: TurnId::new(RecordSeq::BEFORE_FIRST.checked_add(1_000).unwrap()).unwrap(),
        now: ms(now),
        source: SourceTag::new(1),
        source_key: None,
        input,
    };
    let propose = input(
        Input::Operator(OperatorInput {
            command_id: CommandId::new("op-2").unwrap(),
            principal: common::OPERATOR,
            expires_at: clock::Timestamp::from_unix_nanos(3_000_000_000_000),
            command: OperatorCommand::Reconcile { scope: account() },
        }),
        600,
    );
    let approve = input(
        Input::Approval(Approval {
            request_id: controls_engine::approval_request_id(0).unwrap(),
            approved: true,
            scope: Scope::Account(account()),
            principal: APPROVER,
            expires_at: ms(900),
        }),
        700,
    );
    let allocations = allocation_counter::measure(|| {
        for received in [&propose, &approve] {
            let candidate = run.node.step(received, &mut run.composed);
            assert_eq!(candidate.disposition(), Disposition::Applied);
            candidate.commit();
        }
    });
    assert_eq!(allocations.count_total, 0);
    assert_eq!(run.status("a"), Some(Status::PendingNew));
}

fn sweep(outputs: &[OutputData<CommandData>]) -> u32 {
    outputs
        .iter()
        .find_map(|output| match output {
            OutputData::Fact(Fact::Sweep { due }) => Some(*due),
            OutputData::Command(_)
            | OutputData::Fact(_)
            | OutputData::Notice(_)
            | OutputData::HoldRequest(_) => None,
        })
        .expect("a sweep fact")
}

#[test]
fn a_kill_commits_its_halt_before_any_cancel_and_sweeps_over_turns() {
    let mut run = Run::new();
    for (id, now) in [("a", 600), ("b", 700)] {
        let waiting = request(&run.propose(id, now));
        run.answer(waiting, true, now + 50);
    }
    run.propose("c", 800);

    let outputs = run.operator(OperatorCommand::Kill { scope: Scope::Node }, 900);
    assert_eq!(commands(&outputs), 0);
    assert!(outputs.iter().any(|output| matches!(
        output,
        OutputData::Fact(Fact::Hold(change))
            if change.placed && change.hold.reason == Reason::Kill
    )));
    // The waiting order's request ended with the halt, so it is closed and was never sent.
    assert_eq!(run.status("c"), Some(Status::NeverSent));
    // Counted at the halt, before the waiting order was closed.
    assert_eq!(sweep(&outputs), 3);

    let release = OperatorCommand::ReleaseHold {
        source: Engine::Controls,
        scope: Scope::Node,
        reason: Reason::Startup,
    };
    let go = Input::Lifecycle(LifecycleInput::SweepContinue);
    let outputs = run.step(1_000, go.clone());
    assert_eq!((commands(&outputs), sweep(&outputs)), (1, 2));
    // The saved form keeps the marks, so a restart resumes the sweep.
    let mut restored = ExecutionState::try_new(&execution_settings()).unwrap();
    let mut saved: ExecutionSnapshot = restored.empty_data();
    run.node
        .read(|state| state.get().views().execution.get().save(&mut saved));
    let text = serde_json::to_string(&saved).unwrap();
    Persist::restore(&mut restored, &serde_json::from_str(&text).unwrap()).unwrap();
    assert_eq!(restored.sweep_cursor(), Some(ClientOrderId::new("a").unwrap()));
    assert_eq!(
        restored.sweep_progress(),
        SweepProgress {
            due: 2,
            unresolved: 2
        }
    );
    let outputs = run.step(1_001, go.clone());
    assert_eq!((commands(&outputs), sweep(&outputs)), (1, 1));
    // The order that was closed by the halt is passed over in a turn of its own.
    let outputs = run.step(1_002, go.clone());
    assert_eq!((commands(&outputs), sweep(&outputs)), (0, 0));
    // Cancels that were only requested release nothing.
    run.operator(release, 1_100);
    assert_eq!(run.composed.releases, [Err(ReleaseError::SweepIncomplete)]);

    for (id, now) in [("a", 1_200), ("b", 1_201)] {
        run.step(
            now,
            Input::Venue(VenueFact::Order {
                scope: account(),
                client_order_id: ClientOrderId::new(id).unwrap(),
                event: OrderEvent::Cancelled,
            }),
        );
    }
    run.operator(release, 1_300);
    assert_eq!(run.composed.releases.last(), Some(&Ok(())));
}
