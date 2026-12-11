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
    reason = "the engine returns the proof with its refusal"
)]

mod common;
#[allow(dead_code, reason = "shared with the data tests; this file uses some of it")]
#[path = "../../data-engine/tests/common/mod.rs"]
mod data;
#[path = "common/market.rs"]
mod market;

use std::convert::Infallible;
use std::time::Duration;

use cache::State;
use clock::Timestamp;
use common::{APPROVER, DESK, OPERATOR, Risk, account, instrument, ready, risk, startup_id};
use contracts::OrderSide;
use controls_engine::{
    ApprovalDecision, ApprovalPolicy, ApprovalRecord, ApprovalRule, ApprovalStatus, Approvals, AwaitingOrder,
    CONFLICTING_DECISIONS, Config, ControlId, ControlsState, DecisionCode, Evidence, FindingRecord,
    HoldChange, Market, Output, Reason, Restriction, StartupPrerequisite, SubmitError, Submitted,
    approval_request_id,
};
use data_engine::DataState;
use ids::PrincipalTag;
use market::{CONTINUOUS, listed, ns, quoted};
use risk_engine::{PassedOrder, RiskScope};
use timers::Calendar;

const TTL: Duration = Duration::from_nanos(100);
const REQUEST_TTL: Duration = Duration::from_nanos(1000);
/// The approval control of the test register.
const APPROVAL: ControlId = ControlId(5);

#[derive(Default)]
struct Sink {
    records: Vec<(ApprovalRecord, Evidence)>,
    refused: Vec<Evidence>,
    findings: Vec<FindingRecord>,
    holds: Vec<HoldChange>,
    timers: Vec<(ControlId, Timestamp)>,
}

impl Output for Sink {
    type Error = Infallible;
    fn finding(&mut self, record: FindingRecord) -> Result<(), Infallible> {
        self.findings.push(record);
        Ok(())
    }
    fn hold_changed(&mut self, change: HoldChange, _: Evidence) -> Result<(), Infallible> {
        self.holds.push(change);
        Ok(())
    }
    fn approval(&mut self, record: ApprovalRecord, evidence: Evidence) -> Result<(), Infallible> {
        self.records.push((record, evidence));
        Ok(())
    }
    fn refused(&mut self, evidence: Evidence) -> Result<(), Infallible> {
        self.refused.push(evidence);
        Ok(())
    }
    fn schedule_timer(&mut self, control: ControlId, deadline: Timestamp) -> Result<(), Infallible> {
        self.timers.push((control, deadline));
        Ok(())
    }
}

fn rule(scope: RiskScope, policy: ApprovalPolicy) -> ApprovalRule {
    ApprovalRule { scope, policy }
}

fn config(rules: Vec<ApprovalRule>, capacity: usize) -> Config {
    common::without_approvals(4).with_approvals(Approvals::new(rules, REQUEST_TTL, capacity).unwrap())
}

struct Run {
    config: Config,
    state: ControlsState,
    risk: Risk,
    data: DataState,
    calendar: Calendar,
    sink: Sink,
}

impl Run {
    /// A reconciled node with no startup hold.
    fn new(rules: Vec<ApprovalRule>) -> Self {
        let config = config(rules, 4);
        let mut state = ControlsState::try_new(&config).unwrap();
        ready(&mut state);
        let id = startup_id(&state);
        assert!(state.release_by_operator(id, OPERATOR, ns(1)).result.is_ok());
        Self::around(config, state)
    }

    fn around(config: Config, state: ControlsState) -> Self {
        Self {
            config,
            state,
            risk: risk(),
            data: quoted(500),
            calendar: listed(),
            sink: Sink::default(),
        }
    }

    fn passed(&mut self, id: &str, now: i64) -> PassedOrder {
        self.risk
            .passed_with(id, OrderSide::Sell, CONTINUOUS, ns(1_000_000), ns(now))
    }

    fn submit_passed(
        &mut self,
        order: PassedOrder,
        now: i64,
    ) -> Result<Submitted, (PassedOrder, DecisionCode)> {
        let market = Market {
            calendar: &self.calendar,
            data: &self.data,
        };
        self.state
            .submit(order, market, TTL, ns(now), &mut self.sink)
            .map(|(submitted, _)| submitted)
            .map_err(|(order, error)| match error {
                SubmitError::Refused(refused) => (order, refused.evidence.decision),
                SubmitError::Full => panic!("full"),
                SubmitError::Output(never) => match never {},
            })
    }

    fn submit(&mut self, id: &str, now: i64) -> Result<Submitted, (PassedOrder, DecisionCode)> {
        let order = self.passed(id, now);
        self.submit_passed(order, now)
    }

    fn waiting(&mut self, id: &str, now: i64) -> AwaitingOrder {
        match self.submit(id, now) {
            Ok(Submitted::Awaiting(order)) => order,
            other => panic!("expected a wait, got {other:?}"),
        }
    }

    /// The proof of a waiting order checked again, through the final barrier.
    fn resume(&mut self, order: &AwaitingOrder, now: i64) -> Result<Submitted, DecisionCode> {
        let passed = self.risk.recheck(order.proposal(), order.generation(), ns(now));
        self.submit_passed(passed, now).map_err(|(_, code)| code)
    }

    /// The latest published request.
    fn last(&self) -> ApprovalRecord {
        self.sink.records.last().unwrap().0
    }

    fn answer(&mut self, approved: bool, principal: PrincipalTag, now: i64) {
        let record = self.last();
        self.decide(record.request_id, record.scope, approved, principal, now);
    }

    fn decide(
        &mut self,
        request_id: contracts::CommandId,
        scope: RiskScope,
        approved: bool,
        principal: PrincipalTag,
        now: i64,
    ) {
        let decision = ApprovalDecision {
            request_id,
            approved,
            scope,
            principal,
            expires_at: ns(now + 500),
        };
        self.state
            .decide_approval(&decision, ns(now), &mut self.sink)
            .unwrap();
    }

    fn sweep(&mut self, now: i64) {
        self.state.sweep_approvals(ns(now), &mut self.sink).unwrap();
    }

    fn hold(&mut self, restriction: Restriction, now: i64) {
        self.state
            .place_by_operator(RiskScope::Node, restriction, OPERATOR, ns(now))
            .unwrap();
    }

    fn statuses(&self) -> Vec<ApprovalStatus> {
        self.sink
            .records
            .iter()
            .map(|(record, _)| record.status)
            .collect()
    }

    fn last_refusal(&self) -> DecisionCode {
        self.sink.refused.last().unwrap().decision
    }
}

#[test]
fn the_strictest_covering_policy_applies_and_each_order_is_the_default() {
    let account = RiskScope::Account(account());
    let approvals = Approvals::new(
        vec![
            rule(RiskScope::Node, ApprovalPolicy::None),
            rule(account, ApprovalPolicy::EachActivation),
            rule(
                RiskScope::Instrument(instrument("ACME")),
                ApprovalPolicy::EachOrder,
            ),
        ],
        REQUEST_TTL,
        1,
    )
    .unwrap();
    let policy = |name| approvals.policy(&common::owner(name));
    assert_eq!(policy("ACME"), ApprovalPolicy::EachOrder);
    assert_eq!(policy("OTHER"), ApprovalPolicy::EachActivation);
    assert_eq!(
        Approvals::default().policy(&common::owner("ACME")),
        ApprovalPolicy::EachOrder
    );
    assert_eq!(
        Approvals::none().policy(&common::owner("ACME")),
        ApprovalPolicy::None
    );

    // A configuration nobody gave a policy clears nothing and can ask for nothing.
    let config = common::without_approvals(4);
    let mut state = ControlsState::try_new(&config).unwrap();
    ready(&mut state);
    let id = startup_id(&state);
    assert!(state.release_by_operator(id, OPERATOR, ns(1)).result.is_ok());
    let mut run = Run::around(config, state);
    let order = run.passed("a", 600);
    let market = Market {
        calendar: &run.calendar,
        data: &run.data,
    };
    let refused = run.state.clear(order, market, TTL, ns(600)).unwrap_err().1;
    assert_eq!(refused.evidence.decision, DecisionCode::ApprovalRequired);
    assert_eq!(refused.evidence.control, APPROVAL);
}

#[test]
fn each_order_waits_for_its_own_approval_and_is_cleared_by_the_recheck() {
    let mut run = Run::new(Vec::new());
    let order = run.waiting("a", 600);
    let request = run.last();
    assert_eq!(request.status, ApprovalStatus::Pending);
    assert_eq!(request.request_id, approval_request_id(0).unwrap());
    assert_eq!(request.expires_at, ns(1600));
    assert_eq!(
        request.order.unwrap().client_order_id,
        order.proposal().client_order_id
    );
    assert_eq!(run.sink.timers, [(APPROVAL, ns(1600))]);
    assert_eq!(run.sink.records[0].1.decision, DecisionCode::ApprovalRequired);

    run.answer(true, APPROVER, 700);
    assert!(matches!(run.resume(&order, 700), Ok(Submitted::Cleared(_))));
    assert_eq!(
        run.statuses(),
        [ApprovalStatus::Pending, ApprovalStatus::Approved]
    );

    // The next order needs its own.
    let _ = run.waiting("b", 800);
    assert_eq!(run.last().request_id, approval_request_id(1).unwrap());
}

#[test]
fn a_decision_is_checked_for_principal_identity_and_expiry() {
    let mut run = Run::new(Vec::new());
    let _ = run.waiting("a", 600);
    let request = run.last();

    run.decide(request.request_id, request.scope, true, OPERATOR, 650);
    assert_eq!(run.last_refusal(), DecisionCode::PrincipalNotAllowed);
    run.decide(request.request_id, RiskScope::Node, true, APPROVER, 650);
    assert_eq!(run.last_refusal(), DecisionCode::ApprovalStale);
    let unknown = approval_request_id(9).unwrap();
    run.decide(unknown, request.scope, true, APPROVER, 650);
    assert_eq!(run.last_refusal(), DecisionCode::ApprovalStale);
    // A decision past its own expiry leaves the request waiting for one in time.
    let late = ApprovalDecision {
        request_id: request.request_id,
        approved: true,
        scope: request.scope,
        principal: APPROVER,
        expires_at: ns(640),
    };
    run.state.decide_approval(&late, ns(650), &mut run.sink).unwrap();
    assert_eq!(run.last_refusal(), DecisionCode::ApprovalExpired);
    assert_eq!(run.statuses(), [ApprovalStatus::Pending]);

    // A principal of one instrument of the order may approve it.
    run.decide(request.request_id, request.scope, true, DESK, 700);
    assert_eq!(run.last().status, ApprovalStatus::Approved);
}

#[test]
fn a_duplicate_changes_nothing_and_a_contradiction_halts() {
    let mut run = Run::new(Vec::new());
    let _ = run.waiting("a", 600);
    run.answer(false, APPROVER, 650);
    assert_eq!(run.last().status, ApprovalStatus::Denied);
    run.answer(false, APPROVER, 660);
    assert_eq!(run.sink.records.len(), 2);
    assert!(run.sink.findings.is_empty());

    run.answer(true, APPROVER, 670);
    assert_eq!(run.sink.records.len(), 2);
    let finding = run.sink.findings[0];
    assert_eq!(finding.control, APPROVAL);
    assert_eq!(finding.cause, Reason::Finding(CONFLICTING_DECISIONS));
    assert_eq!(finding.scope, RiskScope::Account(account()));
    assert_eq!(run.sink.holds[0].hold.restriction, Restriction::Halt);
}

#[test]
fn expiry_and_a_restrictive_hold_end_a_waiting_request() {
    let mut run = Run::new(Vec::new());
    let _ = run.waiting("a", 600);
    run.sweep(1599);
    assert_eq!(run.statuses(), [ApprovalStatus::Pending]);
    run.state
        .fire_approvals(ns(1600), ns(1600), &mut run.sink)
        .unwrap();
    assert_eq!(run.last().status, ApprovalStatus::Expired);
    assert_eq!(
        run.sink.records.last().unwrap().1.decision,
        DecisionCode::ApprovalExpired
    );
    run.answer(true, APPROVER, 1601);
    assert_eq!(run.last_refusal(), DecisionCode::ApprovalExpired);

    let _ = run.waiting("b", 600);
    run.hold(Restriction::ReduceOnly, 650);
    run.sweep(650);
    assert_eq!(run.last().status, ApprovalStatus::Withdrawn);
    run.answer(true, APPROVER, 660);
    assert_eq!(run.last_refusal(), DecisionCode::ApprovalStale);

    // A hold found at the decision, before any sweep, withdraws too.
    let _ = run.waiting("c", 700);
    run.hold(Restriction::Halt, 710);
    run.answer(true, APPROVER, 720);
    assert_eq!(run.last().status, ApprovalStatus::Withdrawn);
}

#[test]
fn an_approved_order_that_fails_its_recheck_is_withdrawn() {
    // Past the cut-off, though approved in time.
    let mut run = Run::new(Vec::new());
    let order = run.waiting("a", 39_900);
    run.answer(true, APPROVER, 39_950);
    assert_eq!(run.resume(&order, 40_000), Err(DecisionCode::AuctionCutoff));
    assert_eq!(run.last().status, ApprovalStatus::Withdrawn);

    // A hold between the approval and the recheck.
    let mut run = Run::new(Vec::new());
    let order = run.waiting("b", 600);
    run.answer(true, APPROVER, 650);
    run.hold(Restriction::Halt, 660);
    assert_eq!(run.resume(&order, 660), Err(DecisionCode::Held));
    assert_eq!(run.last().status, ApprovalStatus::Withdrawn);

    // Risk's refusal of the recheck.
    let mut run = Run::new(Vec::new());
    let order = run.waiting("c", 600);
    run.answer(true, APPROVER, 650);
    run.state
        .recheck_failed(order.proposal().client_order_id, ns(650), &mut run.sink)
        .unwrap();
    assert_eq!(run.last().status, ApprovalStatus::Withdrawn);
}

#[test]
fn an_approval_covers_only_the_proposal_it_was_given_for() {
    let mut run = Run::new(Vec::new());
    let _ = run.waiting("a", 600);
    run.answer(true, APPROVER, 650);
    // The same client order id and size, in another reservation and with another deadline.
    let mut other = risk();
    let passed = other.passed_with("a", OrderSide::Sell, CONTINUOUS, ns(2_000_000), ns(660));
    let (_, code) = run.submit_passed(passed, 660).unwrap_err();
    assert_eq!(code, DecisionCode::ApprovalRequired);
    assert_eq!(run.last().status, ApprovalStatus::Withdrawn);
}

#[test]
fn a_recheck_before_the_approval_is_no_way_around_the_wait() {
    let mut run = Run::new(Vec::new());
    let order = run.waiting("a", 600);
    assert_eq!(run.resume(&order, 650), Err(DecisionCode::ApprovalRequired));
    assert_eq!(run.last().status, ApprovalStatus::Withdrawn);
}

#[test]
fn a_cleared_order_is_refused_once_its_approval_no_longer_stands() {
    let mut run = Run::new(Vec::new());
    let order = run.waiting("a", 600);
    run.answer(true, APPROVER, 650);
    let Ok(Submitted::Cleared(cleared)) = run.resume(&order, 650) else {
        panic!("cleared")
    };
    run.state
        .recheck_failed(order.proposal().client_order_id, ns(651), &mut run.sink)
        .unwrap();
    let market = Market {
        calendar: &run.calendar,
        data: &run.data,
    };
    let refused = run.state.recheck(&cleared, market, ns(651)).unwrap_err();
    assert_eq!(refused.evidence.decision, DecisionCode::ApprovalRequired);
}

#[test]
fn an_activation_lasts_until_a_restriction_a_restart_or_its_expiry() {
    let node = vec![rule(RiskScope::Node, ApprovalPolicy::EachActivation)];
    let config = config(node, 4);
    let state = ControlsState::try_new(&config).unwrap();
    let mut run = Run::around(config, state);
    // Asked for at start, and approved while the node is still held.
    run.sweep(1);
    let request = run.last();
    assert_eq!((request.order, request.scope), (None, RiskScope::Node));
    run.sweep(2);
    assert_eq!(run.sink.records.len(), 1);
    run.decide(request.request_id, request.scope, true, DESK, 600);
    assert_eq!(run.last_refusal(), DecisionCode::PrincipalNotAllowed);
    run.decide(request.request_id, request.scope, true, APPROVER, 600);
    // The grant is the startup hold's activation prerequisite, but no release by itself.
    let held = run.submit("a", 600).unwrap_err().1;
    assert_eq!(held, DecisionCode::Unreconciled);
    for prerequisite in [
        StartupPrerequisite::Reconciliation,
        StartupPrerequisite::OrderReport,
        StartupPrerequisite::DataUsable,
        StartupPrerequisite::SessionUsable,
    ] {
        run.state.record_startup(prerequisite, true);
    }
    let id = startup_id(&run.state);
    assert!(
        run.state
            .release_by_operator(id, OPERATOR, ns(610))
            .result
            .is_ok()
    );
    // Every order of the epoch is cleared without a request of its own.
    for (id, now) in [("b", 620), ("c", 630)] {
        assert!(matches!(run.submit(id, now), Ok(Submitted::Cleared(_))));
    }

    // A new restriction ends it, and a new request follows.
    run.hold(Restriction::ReduceOnly, 640);
    assert_eq!(
        run.submit("d", 650).unwrap_err().1,
        DecisionCode::ActivationRequired
    );
    let again = run.last();
    assert_eq!(again.status, ApprovalStatus::Pending);
    assert_ne!(again.request_id, request.request_id);
    run.answer(true, APPROVER, 660);
    assert!(matches!(run.submit("e", 660), Ok(Submitted::Cleared(_))));

    // So does a restart.
    run.state.restart_approvals(ns(665), &mut run.sink).unwrap();
    assert_eq!(
        run.submit("f", 670).unwrap_err().1,
        DecisionCode::ActivationRequired
    );
    run.answer(true, APPROVER, 680);
    // The decision, valid to 1180, shortened the grant.
    assert!(matches!(run.submit("g", 690), Ok(Submitted::Cleared(_))));
    assert_eq!(
        run.submit("h", 1180).unwrap_err().1,
        DecisionCode::ActivationRequired
    );
}

#[test]
fn an_order_approval_is_void_once_the_decision_is() {
    let mut run = Run::new(Vec::new());
    let order = run.waiting("a", 600);
    let request = run.last();
    let decision = ApprovalDecision {
        request_id: request.request_id,
        approved: true,
        scope: request.scope,
        principal: APPROVER,
        expires_at: ns(660),
    };
    run.state
        .decide_approval(&decision, ns(650), &mut run.sink)
        .unwrap();
    assert_eq!(run.last().expires_at, ns(660));
    let Ok(Submitted::Cleared(cleared)) = run.resume(&order, 650) else {
        panic!("cleared")
    };
    let market = Market {
        calendar: &run.calendar,
        data: &run.data,
    };
    assert!(run.state.recheck(&cleared, market, ns(659)).is_ok());
    // The command deadline allows longer, but it must not leave on a void decision.
    assert!(cleared.command_deadline() > ns(660));
    let refused = run.state.recheck(&cleared, market, ns(660)).unwrap_err();
    assert_eq!(refused.evidence.decision, DecisionCode::ApprovalRequired);
}

#[test]
fn every_end_of_a_pending_request_is_published() {
    // The order closed by another path.
    let mut run = Run::new(Vec::new());
    let order = run.waiting("a", 600);
    let id = order.proposal().client_order_id;
    run.state.order_closed(id, ns(650), &mut run.sink).unwrap();
    assert_eq!(run.last().status, ApprovalStatus::Withdrawn);
    run.state.order_closed(id, ns(660), &mut run.sink).unwrap();
    assert_eq!(run.sink.records.len(), 2);

    // A decided request has been published already.
    let _ = run.waiting("b", 700);
    run.answer(false, APPROVER, 710);
    let closed = run.last().order.unwrap().client_order_id;
    run.state.order_closed(closed, ns(720), &mut run.sink).unwrap();
    assert_eq!(run.last().status, ApprovalStatus::Denied);

    // A restart drops a pending activation request, not an order's.
    let node = vec![rule(RiskScope::Node, ApprovalPolicy::EachActivation)];
    let config = config(node, 4);
    let state = ControlsState::try_new(&config).unwrap();
    let mut run = Run::around(config, state);
    run.sweep(1);
    let asked = run.last().request_id;
    run.state.restart_approvals(ns(2), &mut run.sink).unwrap();
    assert_eq!(
        (run.last().request_id, run.last().status),
        (asked, ApprovalStatus::Withdrawn)
    );
    assert_eq!(run.state.approvals().count(), 0);
}

#[test]
fn a_full_table_refuses_and_slots_of_ended_requests_are_reused() {
    let config = config(Vec::new(), 1);
    let mut state = ControlsState::try_new(&config).unwrap();
    ready(&mut state);
    let id = startup_id(&state);
    assert!(state.release_by_operator(id, OPERATOR, ns(1)).result.is_ok());
    let mut run = Run::around(config, state);
    let _ = run.waiting("a", 600);
    let order = run.passed("b", 600);
    let market = Market {
        calendar: &run.calendar,
        data: &run.data,
    };
    let (_, error) = run
        .state
        .submit(order, market, TTL, ns(600), &mut run.sink)
        .unwrap_err();
    assert!(matches!(error, SubmitError::Full));
    run.sweep(1600);
    let _ = run.waiting("c", 1700);
}

#[test]
fn requests_copy_snapshot_and_restore_without_allocating() {
    let mut run = Run::new(Vec::new());
    let _ = run.waiting("a", 600);
    let _ = run.waiting("b", 600);
    run.answer(true, APPROVER, 650);

    let mut copy = ControlsState::try_new(&run.config).unwrap();
    let allocations = allocation_counter::measure(|| {
        copy.copy_from(&run.state);
        std::hint::black_box(copy.snapshot());
    });
    assert_eq!(allocations.count_total, 0);
    let snapshot = copy.snapshot().clone();
    let (mut restored, _) = ControlsState::restore(&run.config, &snapshot).unwrap();
    assert_eq!(restored.snapshot(), &snapshot);
    assert!(restored.approvals().eq(run.state.approvals()));
    // Another capacity is another layout.
    let smaller = config(Vec::new(), 1);
    assert!(ControlsState::restore(&smaller, &snapshot).is_err());

    // Deciding, sweeping and asking again allocate nothing.
    let order = run.passed("c", 700);
    let mut sink = Sink {
        records: Vec::with_capacity(8),
        timers: Vec::with_capacity(8),
        ..Sink::default()
    };
    let request = run.state.approvals().next().unwrap();
    let decision = ApprovalDecision {
        request_id: approval_request_id(request.number).unwrap(),
        approved: true,
        scope: request.scope,
        principal: APPROVER,
        expires_at: ns(900),
    };
    let market = Market {
        calendar: &run.calendar,
        data: &run.data,
    };
    let state = &mut run.state;
    let allocations = allocation_counter::measure(|| {
        state.decide_approval(&decision, ns(700), &mut sink).unwrap();
        let submitted = state.submit(order, market, TTL, ns(700), &mut sink);
        assert!(matches!(submitted, Ok((Submitted::Awaiting(_), _))));
        state.sweep_approvals(ns(5_000), &mut sink).unwrap();
    });
    assert_eq!(allocations.count_total, 0);
}

#[test]
fn approval_values_stay_small() {
    assert!(size_of::<ApprovalRecord>() <= 384);
    assert!(size_of::<AwaitingOrder>() <= 384);
    assert!(size_of::<Submitted>() <= 384);
}
