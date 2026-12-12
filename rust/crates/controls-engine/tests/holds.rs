#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "tests fail by panicking and use small invented numbers"
)]

mod common;

use cache::{Banks, State};
use clock::Timestamp;
use common::{
    APPROVER, DESK, HALTER, OPERATOR, account, at, config, config_with_control, emitters, instrument, owner,
    passes, ready, request, risk, running, snap, startup_id, ten,
};
use contracts::OrderSide;
use controls_engine::{
    AccountAccounting, ApprovalRecord, BrokenLimits, ChangeKind, ControlId, ControlsState, CountersExhausted,
    DecisionCode, Emitter, Evidence, EvidenceKind, FaultPrerequisite, FindingRecord, HoldChange, HoldRequest,
    InvalidSnapshot, LastRun, Output, PlaceError, Reason, ReleaseError, ReleaseRule, Restriction, RunResult,
    Source, StartupPrerequisite, SweptOrders, TradingState,
};
use ids::{PrincipalTag, StrategyTag};
use risk_engine::RiskScope;

fn acme() -> RiskScope {
    RiskScope::Instrument(instrument("ACME"))
}

#[test]
fn the_node_starts_halted_and_only_an_authorised_ready_operator_releases_it() {
    let mut state = ControlsState::try_new(&config(4)).unwrap();
    assert_eq!(state.state_at(RiskScope::Node), TradingState::Halted);
    assert_eq!(state.state_at(acme()), TradingState::Halted);

    let id = startup_id(&state);
    let attempt = |state: &mut ControlsState, who| state.release_by_operator(id, who, at(1));
    // Each prerequisite is needed on its own, in order, even for the recovery operator.
    for (prerequisite, code) in [
        (
            StartupPrerequisite::Reconciliation,
            DecisionCode::ReleaseStartupNotReconciled,
        ),
        (
            StartupPrerequisite::OrderReport,
            DecisionCode::ReleaseOrderReportNotAgreed,
        ),
        (
            StartupPrerequisite::DataUsable,
            DecisionCode::ReleaseStartupDataUnusable,
        ),
        (
            StartupPrerequisite::SessionUsable,
            DecisionCode::ReleaseStartupSessionUnusable,
        ),
        (
            StartupPrerequisite::ActivationApproved,
            DecisionCode::ReleaseStartupNotApproved,
        ),
    ] {
        let d = attempt(&mut state, OPERATOR);
        let refusal = match prerequisite {
            StartupPrerequisite::OrderReport => ReleaseError::OrderReportNotAgreed,
            StartupPrerequisite::Reconciliation
            | StartupPrerequisite::DataUsable
            | StartupPrerequisite::SessionUsable
            | StartupPrerequisite::ActivationApproved => ReleaseError::StartupNotReady(prerequisite),
        };
        assert_eq!(d.result, Err(refusal));
        assert_eq!(d.evidence.kind, EvidenceKind::Refusal);
        assert_eq!(d.evidence.decision, code);
        state.record_startup(prerequisite, true);
    }
    // A prerequisite that stops being met blocks again.
    state.record_startup(StartupPrerequisite::DataUsable, false);
    assert_eq!(
        attempt(&mut state, OPERATOR).result,
        Err(ReleaseError::StartupNotReady(StartupPrerequisite::DataUsable))
    );
    ready(&mut state);

    // Ready, but a desk that holds no node scope, and an unknown tag, may not.
    assert_eq!(attempt(&mut state, DESK).result, Err(ReleaseError::NotAuthorised));
    assert_eq!(
        attempt(&mut state, PrincipalTag(99)).result,
        Err(ReleaseError::NotAuthorised)
    );
    // A control cannot release the kernel's hold, whatever its condition says.
    assert_eq!(
        state.release_condition(&ten(), id, at(1)).result,
        Err(ReleaseError::NotOwner)
    );
    assert_eq!(state.state_at(RiskScope::Node), TradingState::Halted);

    let d = attempt(&mut state, OPERATOR);
    let change = d.result.unwrap();
    assert_eq!(change.kind, ChangeKind::Released);
    assert_eq!(change.state, TradingState::Active);
    assert_eq!(d.evidence.kind, EvidenceKind::Release);
    assert_eq!(d.evidence.decision, DecisionCode::HoldReleased);
    assert_eq!(d.evidence.cause, Some(Reason::Startup));
    assert_eq!(d.evidence.control, ControlId(4));
    assert_eq!(state.holds().count(), 0);
    assert_eq!(
        attempt(&mut state, OPERATOR).result,
        Err(ReleaseError::UnknownHold)
    );
}

#[test]
fn the_fault_hold_needs_every_prerequisite_after_the_fault() {
    let mut state = running(4);
    let first = state.apply_fault_hold(7, at(2)).unwrap();
    assert_eq!(first.kind, ChangeKind::Placed);
    assert_eq!(first.state, TradingState::Halted);
    assert_eq!(state.fault_hold(), Some(7));

    // Prerequisites met before a later fault do not count for it.
    state.record_fault(FaultPrerequisite::Reconciliation, true);
    let second = state.apply_fault_hold(8, at(3)).unwrap();
    assert_eq!(second.kind, ChangeKind::Updated);
    assert_eq!(second.hold.occurrences, 2);
    assert_eq!(second.hold.placed_at, at(2));
    assert_eq!(second.hold.id, first.hold.id, "a repeat keeps the hold");
    assert_eq!(state.fault_hold(), Some(8));
    assert_eq!(state.holds().count(), 1);
    let id = second.hold.id;
    for prerequisite in [
        FaultPrerequisite::Reconciliation,
        FaultPrerequisite::OrderReport,
        FaultPrerequisite::InputsResolved,
        FaultPrerequisite::TimersResumed,
    ] {
        let d = state.release_by_operator(id, OPERATOR, at(4));
        let refusal = match prerequisite {
            FaultPrerequisite::OrderReport => ReleaseError::OrderReportNotAgreed,
            FaultPrerequisite::Reconciliation
            | FaultPrerequisite::InputsResolved
            | FaultPrerequisite::TimersResumed => ReleaseError::FaultNotReady(prerequisite),
        };
        assert_eq!(d.result, Err(refusal));
        state.record_fault(prerequisite, true);
    }
    assert_eq!(
        state.release_by_operator(id, DESK, at(4)).result,
        Err(ReleaseError::NotAuthorised)
    );
    assert!(state.release_by_operator(id, OPERATOR, at(4)).result.is_ok());
    assert_eq!(state.fault_hold(), None);
    // The next fault needs its own prerequisites again.
    let next = state.apply_fault_hold(9, at(5)).unwrap().hold.id;
    assert_eq!(
        state.release_by_operator(next, OPERATOR, at(6)).result,
        Err(ReleaseError::FaultNotReady(FaultPrerequisite::Reconciliation))
    );
}

#[test]
fn the_strictest_hold_of_the_node_and_the_scope_applies() {
    let mut state = running(8);
    let strategy = RiskScope::Strategy(StrategyTag(1));
    state
        .place(
            &ten(),
            request(acme(), 1, Restriction::ReduceOnly, ReleaseRule::Condition),
            at(2),
        )
        .unwrap();
    assert_eq!(state.state_at(acme()), TradingState::ReduceOnly);
    assert_eq!(
        state.state_at(RiskScope::Instrument(instrument("OTHER"))),
        TradingState::Active
    );
    assert_eq!(state.state_at(RiskScope::Node), TradingState::Active);
    assert_eq!(state.state_at(strategy), TradingState::Active);

    state
        .place(
            &ten(),
            request(strategy, 2, Restriction::Halt, ReleaseRule::Operator),
            at(3),
        )
        .unwrap();
    assert_eq!(state.state_at(strategy), TradingState::Halted);
    assert_eq!(state.state_at(acme()), TradingState::ReduceOnly);

    // A halt of the node covers every scope; releasing the narrower hold leaves it.
    let node = state
        .place(
            &ten(),
            request(RiskScope::Node, 3, Restriction::Halt, ReleaseRule::Operator),
            at(4),
        )
        .unwrap();
    assert_eq!(node.state, TradingState::Halted);
    assert_eq!(state.state_at(acme()), TradingState::Halted);
    passes(&mut state, 10, 5);
    let reduce = state
        .holds()
        .find(|hold| hold.key.scope() == acme() && hold.key.reason() == Reason::Finding(1))
        .unwrap()
        .id;
    state.release_condition(&ten(), reduce, at(5)).result.unwrap();
    assert_eq!(state.state_at(acme()), TradingState::Halted);
    state
        .release_by_operator(node.hold.id, OPERATOR, at(6))
        .result
        .unwrap();
    assert_eq!(state.state_at(acme()), TradingState::Active);
    assert_eq!(state.state_at(strategy), TradingState::Halted);
}

#[test]
fn a_repeat_updates_the_hold_and_keeps_the_stricter_terms() {
    let mut state = running(2);
    let first = state
        .place(
            &ten(),
            request(acme(), 1, Restriction::ReduceOnly, ReleaseRule::Condition),
            at(2),
        )
        .unwrap();
    let again = state
        .place(
            &ten(),
            request(acme(), 1, Restriction::ReduceOnly, ReleaseRule::Condition),
            at(3),
        )
        .unwrap();
    assert_eq!(again.kind, ChangeKind::Updated);
    assert_eq!(again.hold.occurrences, 2);
    assert_eq!(again.hold.placed_at, at(2));
    assert_eq!(again.hold.updated_at, at(3));
    assert_eq!(
        again.hold.epoch, first.hold.epoch,
        "an equal request is not a new restriction"
    );

    let stricter = state
        .place(
            &ten(),
            request(acme(), 1, Restriction::Halt, ReleaseRule::Operator),
            at(4),
        )
        .unwrap();
    assert_eq!(stricter.hold.restriction, Restriction::Halt);
    assert_eq!(stricter.hold.release, ReleaseRule::Operator);
    assert!(stricter.hold.epoch > first.hold.epoch);
    // A weaker repeat never loosens it.
    let weaker = state
        .place(
            &ten(),
            request(acme(), 1, Restriction::ReduceOnly, ReleaseRule::Condition),
            at(5),
        )
        .unwrap();
    assert_eq!(weaker.hold.restriction, Restriction::Halt);
    assert_eq!(weaker.hold.release, ReleaseRule::Operator);
    assert_eq!(weaker.hold.epoch, stricter.hold.epoch);
    assert_eq!(state.holds().count(), 1);
}

#[test]
fn a_condition_clears_only_a_condition_hold_and_an_operator_only_an_operator_hold() {
    let mut state = running(4);
    let cond = state
        .place(
            &ten(),
            request(acme(), 1, Restriction::Halt, ReleaseRule::Condition),
            at(2),
        )
        .unwrap()
        .hold
        .id;
    let oper = state
        .place(
            &ten(),
            request(acme(), 2, Restriction::Halt, ReleaseRule::Operator),
            at(2),
        )
        .unwrap()
        .hold
        .id;

    assert_eq!(
        state.release_by_operator(cond, OPERATOR, at(3)).result,
        Err(ReleaseError::WrongRule)
    );
    let d = state.release_condition(&ten(), oper, at(3));
    assert_eq!(d.result, Err(ReleaseError::WrongRule));
    assert_eq!(d.evidence.decision, DecisionCode::ReleaseWrongRule);
    // The desk holds release at ACME only.
    assert!(state.release_by_operator(oper, DESK, at(4)).result.is_ok());
    assert_eq!(state.state_at(acme()), TradingState::Halted);

    // The condition needs the responsible control to have run and passed since the hold asked.
    let d = state.release_condition(&ten(), cond, at(5));
    assert_eq!(d.result, Err(ReleaseError::ConditionNotCleared));
    assert_eq!(d.evidence.decision, DecisionCode::ReleaseConditionNotCleared);
    passes(&mut state, 10, 2);
    assert_eq!(
        state.release_condition(&ten(), cond, at(5)).result,
        Err(ReleaseError::ConditionNotCleared),
        "a pass no later than the request is not a reevaluation"
    );
    state
        .place(
            &ten(),
            request(acme(), 1, Restriction::Halt, ReleaseRule::Condition),
            at(6),
        )
        .unwrap();
    passes(&mut state, 10, 5);
    assert_eq!(
        state.release_condition(&ten(), cond, at(7)).result,
        Err(ReleaseError::ConditionNotCleared),
        "the control found it again after that pass"
    );
    passes(&mut state, 10, 8);
    assert!(state.release_condition(&ten(), cond, at(9)).result.is_ok());
    assert_eq!(state.state_at(acme()), TradingState::Active);
    assert_eq!(
        state.release_condition(&ten(), cond, at(10)).result,
        Err(ReleaseError::UnknownHold)
    );
}

#[test]
fn a_late_release_of_a_gone_hold_does_not_remove_its_successor() {
    let mut state = running(4);
    let hold = request(acme(), 1, Restriction::Halt, ReleaseRule::Operator);
    let first = state.place(&ten(), hold, at(2)).unwrap().hold.id;
    assert!(state.release_by_operator(first, OPERATOR, at(3)).result.is_ok());
    let second = state.place(&ten(), hold, at(4)).unwrap();
    assert_ne!(second.hold.id, first);
    assert_eq!(
        state.release_by_operator(first, OPERATOR, at(5)).result,
        Err(ReleaseError::UnknownHold)
    );
    assert_eq!(state.state_at(acme()), TradingState::Halted);
    assert!(
        state
            .release_by_operator(second.hold.id, OPERATOR, at(6))
            .result
            .is_ok()
    );
}

#[test]
fn only_known_sources_ask_for_holds_and_an_operator_needs_its_role() {
    let mut state = running(4);
    let control = ten();
    let rule = emitters(4).take_rule(risk_engine::RuleId(1)).unwrap();
    let strategy = emitters(4).take_strategy().unwrap();
    // The kernel's reasons are the kernel's own.
    for reason in [Reason::Startup, Reason::Fault(1)] {
        assert_eq!(
            state.place(
                &control,
                control.request(acme(), reason, Restriction::Halt, ReleaseRule::Operator),
                at(2)
            ),
            Err(PlaceError::KernelOnly)
        );
    }
    // A control or a rule the register does not have gets no emitter.
    let mut bundle = emitters(4);
    assert!(bundle.take_control(ControlId(99)).is_none());
    assert!(bundle.take_rule(risk_engine::RuleId(9)).is_none());
    // An emitter of another register's control is not accepted here.
    let (_, mut other) = ControlsState::new(&config_with_control(99)).unwrap();
    let foreign = other.take_control(ControlId(99)).unwrap();
    assert_eq!(
        state.place(
            &foreign,
            foreign.request(
                acme(),
                Reason::Finding(1),
                Restriction::Halt,
                ReleaseRule::Operator
            ),
            at(2)
        ),
        Err(PlaceError::UnknownSource)
    );
    // A request is placed only by the emitter that built it.
    assert_eq!(
        state.place(
            &rule,
            control.request(
                acme(),
                Reason::Finding(1),
                Restriction::Halt,
                ReleaseRule::Operator
            ),
            at(2)
        ),
        Err(PlaceError::ForeignRequest)
    );
    // A strategy cannot ask for a hold that clears itself.
    assert_eq!(
        state.place(
            &strategy,
            strategy.request(
                acme(),
                Reason::Strategy,
                Restriction::Halt,
                ReleaseRule::Condition
            ),
            at(2)
        ),
        Err(PlaceError::ReleaseRule)
    );
    let limit = state
        .place(
            &rule,
            rule.request(
                acme(),
                Reason::Finding(1),
                Restriction::Halt,
                ReleaseRule::Condition,
            ),
            at(2),
        )
        .unwrap();
    assert_eq!(limit.hold.key.source(), Source::Limit(risk_engine::RuleId(1)));
    let asked = state
        .place(
            &strategy,
            strategy.request(acme(), Reason::Strategy, Restriction::Halt, ReleaseRule::Operator),
            at(2),
        )
        .unwrap();
    assert_eq!(asked.hold.key.source(), Source::Strategy);
    assert_eq!(state.holds().count(), 2);

    // An operator's hold needs the halt-and-cancel role at its scope.
    assert_eq!(
        state.place_by_operator(acme(), Restriction::Halt, DESK, at(3)),
        Err(PlaceError::NotAuthorised)
    );
    let placed = state
        .place_by_operator(acme(), Restriction::Halt, OPERATOR, at(3))
        .unwrap();
    assert_eq!(placed.hold.key.source(), Source::Operator);
    assert_eq!(placed.hold.release, ReleaseRule::Operator);
}

#[test]
fn the_emitter_of_one_control_cannot_update_or_release_the_hold_of_another() {
    let mut state = running(4);
    let a = ten();
    let rule = emitters(4).take_rule(risk_engine::RuleId(1)).unwrap();
    let held = state
        .place(
            &a,
            a.request(
                acme(),
                Reason::Finding(1),
                Restriction::ReduceOnly,
                ReleaseRule::Condition,
            ),
            at(2),
        )
        .unwrap();
    // The same scope and reason from another source is a hold of its own, not an update.
    let other = state
        .place(
            &rule,
            rule.request(
                acme(),
                Reason::Finding(1),
                Restriction::ReduceOnly,
                ReleaseRule::Condition,
            ),
            at(3),
        )
        .unwrap();
    assert_eq!(other.kind, ChangeKind::Placed);
    assert_ne!(other.hold.id, held.hold.id);
    assert_eq!(
        state
            .holds()
            .find(|hold| hold.id == held.hold.id)
            .unwrap()
            .occurrences,
        1
    );

    // Another source cannot ask for the release of a hold, even when its own control has passed.
    passes(&mut state, 10, 5);
    let d = state.release_condition(&rule, held.hold.id, at(6));
    assert_eq!(d.result, Err(ReleaseError::NotOwner));
    assert_eq!(d.evidence.decision, DecisionCode::ReleaseNotOwner);
    let strategy = emitters(4).take_strategy().unwrap();
    assert_eq!(
        state.release_condition(&strategy, held.hold.id, at(6)).result,
        Err(ReleaseError::NotOwner)
    );
    assert!(state.holds().any(|hold| hold.id == held.hold.id));
    assert!(state.release_condition(&a, held.hold.id, at(6)).result.is_ok());

    // A control's pass is recorded for that control alone.
    let kernel_side = emitters(4).take_control(ControlId(4)).unwrap();
    assert!(state.record_run(&kernel_side, LastRun::default()));
    assert!(!state.record_run(&strategy, LastRun::default()));
    assert_eq!(
        state.last_run(ControlId(10)).unwrap().result,
        Some(RunResult::Pass)
    );
}

#[test]
fn a_full_table_refuses_and_changes_nothing_while_the_reserved_holds_stay_available() {
    let mut state = running(2);
    state
        .place(
            &ten(),
            request(acme(), 1, Restriction::Halt, ReleaseRule::Operator),
            at(2),
        )
        .unwrap();
    state
        .place(
            &ten(),
            request(acme(), 2, Restriction::Halt, ReleaseRule::Operator),
            at(2),
        )
        .unwrap();
    let before = state.epoch();
    assert!(
        state.place(
            &ten(),
            request(acme(), 3, Restriction::Halt, ReleaseRule::Operator),
            at(3)
        ) == Err(PlaceError::Full)
    );
    assert_eq!(state.epoch(), before);
    assert_eq!(state.holds().count(), 2);
    // A repeat of a hold already in the table still fits.
    assert!(
        state
            .place(
                &ten(),
                request(acme(), 2, Restriction::Halt, ReleaseRule::Operator),
                at(3)
            )
            .is_ok()
    );
    // The fault hold has its own slot.
    state.apply_fault_hold(1, at(4)).unwrap();
    assert_eq!(state.holds().count(), 3);
}

#[test]
fn orders_are_judged_against_the_holds_with_evidence() {
    let mut risk = risk();
    let mut state = running(4);
    let buy = risk.passed("buy-1", OrderSide::Buy);
    let sell = risk.passed("sell-1", OrderSide::Sell);
    assert!(!buy.reduces_exposure());
    assert!(sell.reduces_exposure());

    let free = state.decide(&buy, at(10));
    let permit = free.result.unwrap();
    assert_eq!(free.evidence.kind, EvidenceKind::Pass);
    assert_eq!(free.evidence.decision, DecisionCode::Permitted);
    assert_eq!(free.evidence.phase, Some(buy.phase()));
    assert_eq!(free.evidence.rule_version, Some(7));
    assert_eq!(free.evidence.permission_epoch, permit.epoch);
    assert_eq!(free.evidence.control, ControlId(4));
    assert_eq!(free.evidence.version, 3);

    // Reduce-only at the instrument: the purchase waits, the proven reduction goes.
    let placed = state
        .place(
            &ten(),
            request(acme(), 1, Restriction::ReduceOnly, ReleaseRule::Condition),
            at(11),
        )
        .unwrap();
    assert!(state.restricted_since(&owner("ACME"), permit.epoch));
    assert!(!state.restricted_since(&owner("OTHER"), permit.epoch));
    let refused = state.decide(&buy, at(12));
    assert_eq!(refused.result, Err(placed.hold));
    assert_eq!(refused.evidence.kind, EvidenceKind::Refusal);
    assert_eq!(refused.evidence.decision, DecisionCode::ReduceOnlyHeld);
    assert_eq!(refused.evidence.cause, Some(Reason::Finding(1)));
    assert_eq!(refused.evidence.scope, acme());
    assert!(state.decide(&sell, at(12)).result.is_ok());

    // A halt stops the reduction too.
    state
        .place(
            &ten(),
            request(acme(), 1, Restriction::Halt, ReleaseRule::Condition),
            at(13),
        )
        .unwrap();
    let halted = state.decide(&sell, at(14));
    assert!(halted.result.is_err());
    assert_eq!(halted.evidence.decision, DecisionCode::Held);

    // A halt on another account's scope leaves the order alone.
    let other = RiskScope::Account(orders::Scope::new("V2", "A9").unwrap());
    let mut clean = running(4);
    clean
        .place(
            &ten(),
            request(other, 1, Restriction::Halt, ReleaseRule::Operator),
            at(1),
        )
        .unwrap();
    assert!(clean.decide(&buy, at(15)).result.is_ok());
    let mut ours = running(4);
    ours.place(
        &ten(),
        request(
            RiskScope::Account(account()),
            1,
            Restriction::Halt,
            ReleaseRule::Operator,
        ),
        at(1),
    )
    .unwrap();
    assert!(ours.decide(&buy, at(15)).result.is_err());
}

#[test]
fn the_permission_epoch_only_rises_and_a_release_does_not_change_it() {
    let mut state = running(4);
    let start = state.epoch();
    let held = state
        .place(
            &ten(),
            request(acme(), 1, Restriction::Halt, ReleaseRule::Condition),
            at(2),
        )
        .unwrap();
    let epoch = state.epoch();
    assert!(epoch > start);
    passes(&mut state, 10, 3);
    assert!(
        state
            .release_condition(&ten(), held.hold.id, at(4))
            .result
            .is_ok()
    );
    assert_eq!(state.epoch(), epoch, "a release does not lower or raise it");
    // A clearance given under the restriction or earlier stays stale after the release; one given
    // after it is current.
    assert!(state.restricted_since(&owner("ACME"), start));
    assert!(!state.restricted_since(&owner("ACME"), epoch));
    assert!(!state.restricted_since(&owner("OTHER"), start));
}

#[test]
fn a_released_hold_stays_stale_for_old_clearances_even_when_its_slot_is_reused() {
    let mut state = running(2);
    let early = state.epoch();
    let a = state
        .place(
            &ten(),
            request(acme(), 1, Restriction::Halt, ReleaseRule::Operator),
            at(2),
        )
        .unwrap();
    assert!(
        state
            .release_by_operator(a.hold.id, OPERATOR, at(3))
            .result
            .is_ok()
    );
    let after_release = state.epoch();
    // The freed slot is reused, for another scope; clearances older than the first hold stay stale
    // everywhere, and newer ones are not.
    let other = RiskScope::Instrument(instrument("OTHER"));
    state
        .place(
            &ten(),
            request(other, 2, Restriction::ReduceOnly, ReleaseRule::Operator),
            at(4),
        )
        .unwrap();
    assert!(state.restricted_since(&owner("ACME"), early));
    assert!(state.restricted_since(&owner("OTHER"), early));
    assert!(!state.restricted_since(&owner("ACME"), state.epoch()));
    assert!(after_release < state.epoch());
}

#[test]
fn the_last_run_of_each_control_is_tracked() {
    let mut state = running(2);
    assert_eq!(state.last_run(ControlId(10)), Some(LastRun::default()));
    let run = LastRun {
        at: Some(at(5)),
        result: Some(RunResult::Finding),
        finding: Some(controls_engine::FindingId(41)),
    };
    let emitter = ten();
    assert!(state.record_run(&emitter, run));
    assert_eq!(state.last_run(ControlId(10)), Some(run));
    assert!(!state.record_run(&emitters(4).take_strategy().unwrap(), run));
    // The control that enforces a risk rule records its runs under the rule too.
    let rule = emitters(4).take_rule(risk_engine::RuleId(1)).unwrap();
    assert!(state.record_run(&rule, LastRun::default()));
    assert_eq!(state.last_run(ControlId(10)), Some(LastRun::default()));
    assert!(emitters(4).take_control(ControlId(77)).is_none());
    assert_eq!(state.last_run(ControlId(77)), None);
}

#[test]
fn copy_restores_every_value_without_allocating_even_when_full() {
    let mut full = running(2);
    full.place(
        &ten(),
        request(acme(), 1, Restriction::Halt, ReleaseRule::Operator),
        at(2),
    )
    .unwrap();
    full.place(
        &ten(),
        request(acme(), 2, Restriction::ReduceOnly, ReleaseRule::Condition),
        at(2),
    )
    .unwrap();
    full.apply_fault_hold(3, at(3)).unwrap();
    full.record_run(
        &ten(),
        LastRun {
            at: Some(at(4)),
            result: Some(RunResult::Pass),
            finding: None,
        },
    );
    let mut target = ControlsState::try_new(&config(2)).unwrap();
    let allocated = allocation_counter::measure(|| target.copy_from(&full));
    assert_eq!(allocated.count_total, 0);
    assert_eq!(target.holds().count(), 3);
    assert_eq!(target.epoch(), full.epoch());
    assert_eq!(target.fault_hold(), Some(3));
    assert_eq!(target.last_run(ControlId(10)), full.last_run(ControlId(10)));
    assert_eq!(target.state_at(acme()), TradingState::Halted);
    // `target` started with its own startup hold; copying replaced it with `full`'s state.
    assert!(target.holds().all(|h| h.key.reason() != Reason::Startup));
    // Full, and still full: a third ordinary hold is refused.
    assert!(
        target
            .place(
                &ten(),
                request(acme(), 9, Restriction::Halt, ReleaseRule::Operator),
                at(5)
            )
            .is_err()
    );
}

#[test]
fn operations_do_not_allocate() {
    let mut risk = risk();
    let buy = risk.passed("buy-1", OrderSide::Buy);
    let mut state = running(4);
    let hold = request(acme(), 1, Restriction::ReduceOnly, ReleaseRule::Condition);
    let emitter = ten();
    let held = state.place(&ten(), hold, at(1)).unwrap().hold.id;
    let fault = state.apply_fault_hold(5, at(1)).unwrap().hold.id;
    let allocated = allocation_counter::measure(|| {
        state.place(&emitter, hold, at(2)).unwrap();
        state.place(&emitter, hold, at(3)).unwrap();
        let _ = state.decide(&buy, at(4));
        let _ = state.state_at(acme());
        let _ = state.restricted_since(&owner("ACME"), 0);
        state.apply_fault_hold(5, at(5)).unwrap();
        state.record_fault(FaultPrerequisite::Reconciliation, true);
        let _ = state.release_by_operator(fault, OPERATOR, at(6));
        let _ = state.release_condition(&emitter, held, at(7));
        state.record_run(&emitter, LastRun::default());
    });
    assert_eq!(allocated.count_total, 0);
}

#[test]
fn banks_roll_a_failed_turn_back() {
    let mut banks = Banks::<ControlsState>::try_new(&config(4)).unwrap();
    banks.with_working(|s| {
        ready(s);
        let id = startup_id(s);
        s.release_by_operator(id, OPERATOR, at(1)).result.unwrap();
        s.place(
            &ten(),
            request(acme(), 1, Restriction::Halt, ReleaseRule::Operator),
            at(2),
        )
        .unwrap();
    });
    banks.commit();
    banks.with_working(|s| {
        s.apply_fault_hold(4, at(3)).unwrap();
        assert_eq!(s.holds().count(), 2);
    });
    // Not committed: the failed turn's changes are discarded.
    banks.reset();
    banks.with_working(|s| {
        assert_eq!(s.holds().count(), 1);
        assert_eq!(s.fault_hold(), None);
    });
}

#[test]
fn decision_codes_have_unique_stable_names() {
    let mut names: Vec<&str> = DecisionCode::ALL.iter().map(|c| c.wire_name()).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), DecisionCode::ALL.len());
    for error in [
        ReleaseError::UnknownHold,
        ReleaseError::WrongRule,
        ReleaseError::NotAuthorised,
        ReleaseError::StartupNotReady(StartupPrerequisite::DataUsable),
        ReleaseError::FaultNotReady(FaultPrerequisite::TimersResumed),
        ReleaseError::ConditionNotCleared,
    ] {
        assert!(DecisionCode::ALL.contains(&DecisionCode::from(error)));
    }
}

#[test]
fn the_partition_stays_small() {
    assert!(std::mem::size_of::<controls_engine::Hold>() <= 128);
    assert!(std::mem::size_of::<controls_engine::Evidence>() <= 160);
}

#[test]
fn a_snapshot_restores_holds_epochs_runs_and_prerequisites() {
    let mut state = running(3);
    let gone = state
        .place(
            &ten(),
            request(acme(), 1, Restriction::Halt, ReleaseRule::Operator),
            at(2),
        )
        .unwrap()
        .hold
        .id;
    state.release_by_operator(gone, OPERATOR, at(3)).result.unwrap();
    state
        .place(
            &ten(),
            request(acme(), 2, Restriction::ReduceOnly, ReleaseRule::Condition),
            at(4),
        )
        .unwrap();
    state.apply_fault_hold(3, at(5)).unwrap();
    state.record_fault(FaultPrerequisite::Reconciliation, true);
    passes(&mut state, 10, 6);

    let snapshot = snap(&mut state);
    let (mut restored, mut emitters) = ControlsState::restore(&config(3), &snapshot).unwrap();
    let restored_ten = emitters.take_control(ControlId(10)).unwrap();
    assert_eq!(snap(&mut restored), snapshot);
    assert_eq!(restored.epoch(), state.epoch());
    assert_eq!(
        restored.holds().copied().collect::<Vec<_>>(),
        state.holds().copied().collect::<Vec<_>>()
    );
    assert_eq!(restored.last_run(ControlId(10)), state.last_run(ControlId(10)));
    assert_eq!(restored.state_at(acme()), TradingState::Halted);
    // What was stale before the restart is stale after it.
    assert!(restored.restricted_since(&owner("ACME"), 0));
    // The restored node goes on: the next hold gets a fresh id.
    let next = restored
        .place(
            &restored_ten,
            request(acme(), 9, Restriction::Halt, ReleaseRule::Operator),
            at(7),
        )
        .unwrap();
    assert!(restored.holds().filter(|hold| hold.id == next.hold.id).count() == 1);

    // Another size, or contents no partition could have made, are refused.
    assert_eq!(
        ControlsState::restore(&config(4), &snapshot)
            .map(|_| ())
            .unwrap_err(),
        InvalidSnapshot::Shape
    );
    let mut bad = snapshot.clone();
    bad.holds.floor = bad.holds.epoch + 1;
    assert_eq!(
        ControlsState::restore(&config(3), &bad).map(|_| ()).unwrap_err(),
        InvalidSnapshot::Counters
    );
    let mut bad = snapshot.clone();
    bad.holds.slots.swap(0, 4);
    assert_eq!(
        ControlsState::restore(&config(3), &bad).map(|_| ()).unwrap_err(),
        InvalidSnapshot::ReservedSlot
    );
    let mut bad = snapshot;
    bad.last_runs.pop();
    assert_eq!(
        ControlsState::restore(&config(3), &bad).map(|_| ()).unwrap_err(),
        InvalidSnapshot::Shape
    );
}

#[test]
fn a_snapshot_with_ids_that_could_repeat_is_refused() {
    let mut state = running(3);
    for code in [1, 2] {
        state
            .place(
                &ten(),
                request(acme(), code, Restriction::Halt, ReleaseRule::Operator),
                at(2),
            )
            .unwrap();
    }
    let snapshot = snap(&mut state);
    assert!(ControlsState::restore(&config(3), &snapshot).is_ok());

    // The next id must be above every id in the table, or a new hold would repeat one.
    let mut bad = snapshot.clone();
    bad.holds.next_id -= 1;
    assert_eq!(
        ControlsState::restore(&config(3), &bad).map(|_| ()).unwrap_err(),
        InvalidSnapshot::Counters,
        "the highest id equals the next id"
    );

    // Two holds with one id.
    let mut bad = snapshot;
    let first = bad.holds.slots[4].unwrap().id;
    bad.holds.slots[5].as_mut().unwrap().id = first;
    assert_eq!(
        ControlsState::restore(&config(3), &bad).map(|_| ()).unwrap_err(),
        InvalidSnapshot::Duplicate
    );
}

#[test]
fn a_counter_that_cannot_advance_refuses_instead_of_repeating_an_id_or_epoch() {
    let mut state = running(3);
    let held = state
        .place(
            &ten(),
            request(acme(), 1, Restriction::ReduceOnly, ReleaseRule::Operator),
            at(2),
        )
        .unwrap();

    // The id counter is at its end: a new hold would need an id that cannot be followed.
    let mut snapshot = snap(&mut state);
    snapshot.holds.next_id = u64::MAX;
    let (mut spent, mut emitters) = ControlsState::restore(&config(3), &snapshot).unwrap();
    let restored_ten = emitters.take_control(ControlId(10)).unwrap();
    let before = snap(&mut spent);
    assert_eq!(
        spent.place(
            &restored_ten,
            request(acme(), 2, Restriction::Halt, ReleaseRule::Operator),
            at(3)
        ),
        Err(PlaceError::Exhausted(CountersExhausted))
    );
    assert_eq!(spent.apply_fault_hold(1, at(3)), Err(CountersExhausted));
    assert_eq!(snap(&mut spent), before, "a refusal changes nothing");
    // A hold that is already there is still updated: it keeps its id.
    let again = spent
        .place(
            &restored_ten,
            request(acme(), 1, Restriction::ReduceOnly, ReleaseRule::Operator),
            at(4),
        )
        .unwrap();
    assert_eq!(again.hold.id, held.hold.id);

    // The epoch is at its end: no new restriction can be told from the last.
    let mut snapshot = snap(&mut state);
    snapshot.holds.epoch = u64::MAX;
    let (mut spent, mut emitters) = ControlsState::restore(&config(3), &snapshot).unwrap();
    let restored_ten = emitters.take_control(ControlId(10)).unwrap();
    let before = snap(&mut spent);
    assert_eq!(
        spent.place(
            &restored_ten,
            request(acme(), 1, Restriction::Halt, ReleaseRule::Operator),
            at(3)
        ),
        Err(PlaceError::Exhausted(CountersExhausted))
    );
    assert_eq!(snap(&mut spent), before);
    assert_eq!(spent.epoch(), u64::MAX);
}

#[test]
fn taking_a_snapshot_does_not_allocate() {
    let mut state = running(3);
    state
        .place(
            &ten(),
            request(acme(), 1, Restriction::Halt, ReleaseRule::Operator),
            at(2),
        )
        .unwrap();
    state.apply_fault_hold(3, at(3)).unwrap();
    passes(&mut state, 10, 4);
    let mut epoch = 0;
    let allocated = allocation_counter::measure(|| epoch = state.snapshot().holds.epoch);
    assert_eq!(allocated.count_total, 0);
    assert_eq!(epoch, state.epoch());
    let image = snap(&mut state);
    let (restored, _) = ControlsState::restore(&config(3), &image).unwrap();
    assert_eq!(restored.epoch(), state.epoch());
}

#[test]
fn an_emitter_is_taken_once_and_never_looked_up_again() {
    let (_, mut bundle) = ControlsState::new(&config(2)).unwrap();
    assert!(bundle.take_control(ControlId(10)).is_some());
    assert!(bundle.take_control(ControlId(10)).is_none());
    assert!(bundle.take_rule(risk_engine::RuleId(1)).is_some());
    assert!(bundle.take_rule(risk_engine::RuleId(1)).is_none());
    assert!(bundle.take_strategy().is_some());
    assert!(bundle.take_strategy().is_none());
    // A restored partition has a bundle of its own.
    let mut state = running(2);
    let image = snap(&mut state);
    let (_, mut restored) = ControlsState::restore(&config(2), &image).unwrap();
    assert!(restored.take_control(ControlId(10)).is_some());
}

struct Orders(bool);

impl SweptOrders for Orders {
    fn resolved(&self, _: RiskScope) -> bool {
        self.0
    }
}

#[derive(Default)]
struct Published {
    changes: Vec<(HoldChange, Evidence)>,
    refused: Vec<Evidence>,
}

impl Output for Published {
    type Error = std::convert::Infallible;

    fn finding(&mut self, _: FindingRecord) -> Result<(), Self::Error> {
        Ok(())
    }
    fn hold_changed(&mut self, change: HoldChange, evidence: Evidence) -> Result<(), Self::Error> {
        self.changes.push((change, evidence));
        Ok(())
    }
    fn approval(&mut self, _: ApprovalRecord, _: Evidence) -> Result<(), Self::Error> {
        Ok(())
    }
    fn refused(&mut self, evidence: Evidence) -> Result<(), Self::Error> {
        self.refused.push(evidence);
        Ok(())
    }
    fn schedule_timer(&mut self, _: ControlId, _: clock::Timestamp) -> Result<(), Self::Error> {
        Ok(())
    }
}

#[test]
fn a_kill_halts_and_its_hold_stays_until_the_orders_are_resolved() {
    let mut state = running(4);
    let mut out = Published::default();

    assert_eq!(state.kill(acme(), PrincipalTag(99), at(10), &mut out), Ok(None));
    assert_eq!(out.refused[0].decision, DecisionCode::PrincipalNotAllowed);
    assert_eq!(state.state_at(acme()), TradingState::Active);

    let placed = state.kill(acme(), OPERATOR, at(10), &mut out).unwrap().unwrap();
    assert_eq!(state.state_at(acme()), TradingState::Halted);
    assert_eq!(placed.hold.key.reason(), Reason::Kill);
    assert_eq!(placed.hold.key.source(), Source::Operator);
    assert_eq!(placed.hold.release, ReleaseRule::Operator);
    let (change, evidence) = out.changes[0];
    assert_eq!(change, placed);
    assert_eq!(
        (evidence.kind, evidence.decision),
        (EvidenceKind::Halt, DecisionCode::Killed)
    );
    // A repeat is the same hold, published again.
    let again = state.kill(acme(), OPERATOR, at(11), &mut out).unwrap().unwrap();
    assert_eq!((again.hold.id, again.kind), (placed.hold.id, ChangeKind::Updated));
    assert_eq!(out.changes.len(), 2);

    let id = placed.hold.id;
    assert_eq!(
        state.release_by_operator(id, OPERATOR, at(12)).result,
        Err(ReleaseError::SweepIncomplete)
    );
    let open = state.release_kill(id, OPERATOR, &Orders(false), at(12));
    assert_eq!(open.result, Err(ReleaseError::SweepIncomplete));
    assert_eq!(open.evidence.decision, DecisionCode::ReleaseSweepIncomplete);
    assert_eq!(
        state
            .release_kill(id, PrincipalTag(99), &Orders(true), at(12))
            .result,
        Err(ReleaseError::NotAuthorised)
    );
    let startup = state.kill(RiskScope::Node, OPERATOR, at(13), &mut out);
    assert!(startup.unwrap().is_some());
    assert!(
        state
            .release_kill(id, OPERATOR, &Orders(true), at(14))
            .result
            .is_ok()
    );
    // The other scope's kill still holds.
    assert_eq!(state.state_at(acme()), TradingState::Halted);

    // Only the kill switch places a kill's hold.
    let mut emitters = emitters(4);
    let emitter = emitters.take_strategy().unwrap();
    let forged = emitter.request(acme(), Reason::Kill, Restriction::Halt, ReleaseRule::Operator);
    assert_eq!(state.place(&emitter, forged, at(15)), Err(PlaceError::KillOnly));
}

#[test]
fn a_kill_and_its_release_allocate_nothing() {
    let mut state = running(4);
    let mut out = Published {
        changes: Vec::with_capacity(2),
        refused: Vec::with_capacity(1),
    };
    let allocations = allocation_counter::measure(|| {
        assert_eq!(state.kill(acme(), PrincipalTag(99), at(10), &mut out), Ok(None));
        let placed = state.kill(acme(), OPERATOR, at(10), &mut out).unwrap().unwrap();
        state.kill(acme(), OPERATOR, at(11), &mut out).unwrap();
        let id = placed.hold.id;
        assert!(state.release_by_operator(id, OPERATOR, at(12)).result.is_err());
        assert!(
            state
                .release_kill(id, OPERATOR, &Orders(false), at(12))
                .result
                .is_err()
        );
        assert!(
            state
                .release_kill(id, OPERATOR, &Orders(true), at(13))
                .result
                .is_ok()
        );
    });
    assert_eq!(allocations.count_total, 0);
    assert_eq!((out.changes.len(), out.refused.len()), (2, 1));
}

/// What controls reads of an account before it releases an overdue fee's hold.
struct Accounting {
    resolved: bool,
    reconciled: Option<Timestamp>,
}

impl AccountAccounting for Accounting {
    fn fees_resolved(&self, _: &orders::Scope) -> bool {
        self.resolved
    }

    fn reconciled_since(&self, _: &orders::Scope, since: Timestamp) -> bool {
        self.reconciled.is_some_and(|cutoff| cutoff > since)
    }
}

fn overdue(emitter: &Emitter, scope: RiskScope) -> HoldRequest {
    emitter.request(
        scope,
        Reason::FeeOverdue,
        Restriction::Halt,
        ReleaseRule::Operator,
    )
}

#[test]
fn an_overdue_fee_hold_needs_resolved_fees_a_later_reconciliation_and_a_principal() {
    let mut state = running(4);
    let mut emitters = emitters(4);
    let control = emitters.take_control(ControlId(10)).unwrap();
    let account = RiskScope::Account(account());
    let id = state
        .place(&control, overdue(&control, account), at(10))
        .unwrap()
        .hold
        .id;
    let id_of_repeat = state
        .place(&control, overdue(&control, account), at(20))
        .unwrap()
        .hold
        .id;
    assert_eq!(id, id_of_repeat);

    let ready = Accounting {
        resolved: true,
        reconciled: Some(at(21)),
    };
    for (principal, accounting, expected) in [
        (PrincipalTag(99), &ready, ReleaseError::NotAuthorised),
        (
            OPERATOR,
            &Accounting {
                resolved: false,
                ..ready
            },
            ReleaseError::FeesUnresolved,
        ),
        (
            OPERATOR,
            &Accounting {
                reconciled: None,
                ..ready
            },
            ReleaseError::AccountNotReconciled,
        ),
        // Reconciled before the hold last asked for it.
        (
            OPERATOR,
            &Accounting {
                reconciled: Some(at(15)),
                ..ready
            },
            ReleaseError::AccountNotReconciled,
        ),
    ] {
        let refused = state.release_overdue_fees(id, principal, accounting, at(22));
        assert_eq!(refused.result, Err(expected));
        assert_eq!(refused.evidence.kind, EvidenceKind::Refusal);
        assert_eq!(refused.evidence.decision, DecisionCode::from(expected));
    }
    // No other kind of release takes it.
    assert_eq!(
        state.release_by_operator(id, OPERATOR, at(22)).result,
        Err(ReleaseError::WrongRule)
    );
    assert_eq!(
        state.release_condition(&control, id, at(22)).result,
        Err(ReleaseError::WrongRule)
    );
    assert_eq!(state.state_at(account), TradingState::Halted);

    // The hold survives a snapshot and still needs the same.
    let saved = snap(&mut state);
    let (mut restored, _) = ControlsState::restore(&config(4), &saved).unwrap();
    let released = restored.release_overdue_fees(id, OPERATOR, &ready, at(23));
    assert_eq!(released.result.unwrap().kind, ChangeKind::Released);
    assert_eq!(restored.state_at(account), TradingState::Active);

    let counted = allocation_counter::measure(|| {
        assert!(
            state
                .release_overdue_fees(id, OPERATOR, &ready, at(23))
                .result
                .is_ok()
        );
        state.place(&control, overdue(&control, account), at(24)).unwrap();
    });
    assert_eq!(counted.count_total, 0);
}

#[test]
fn only_a_control_places_an_overdue_fee_hold_on_one_account() {
    let mut state = running(4);
    let mut emitters = emitters(4);
    let control = emitters.take_control(ControlId(10)).unwrap();
    let rule = emitters.take_rule(risk_engine::RuleId(1)).unwrap();
    let strategy = emitters.take_strategy().unwrap();
    let account = RiskScope::Account(account());
    for (emitter, request) in [
        (&control, overdue(&control, RiskScope::Node)),
        (&control, overdue(&control, acme())),
        (&rule, overdue(&rule, account)),
        (&strategy, overdue(&strategy, account)),
        (
            &control,
            control.request(
                account,
                Reason::FeeOverdue,
                Restriction::ReduceOnly,
                ReleaseRule::Operator,
            ),
        ),
        (
            &control,
            control.request(
                account,
                Reason::FeeOverdue,
                Restriction::Halt,
                ReleaseRule::Condition,
            ),
        ),
    ] {
        assert_eq!(
            state.place(emitter, request, at(10)),
            Err(PlaceError::OverdueFeeHold)
        );
    }
    assert_eq!(state.state_at(account), TradingState::Active);
}

/// The rules and scopes that something stands for; `None` is cash.
struct Standing(&'static [Option<u32>], RiskScope);

impl BrokenLimits for Standing {
    fn stands(&self, rule: Option<risk_engine::RuleId>, scope: RiskScope) -> bool {
        scope == self.1 && self.0.contains(&rule.map(|rule| rule.0))
    }
}

fn breach(emitter: &Emitter, scope: RiskScope, release: ReleaseRule) -> HoldRequest {
    emitter.request(scope, Reason::Breach, Restriction::ReduceOnly, release)
}

#[test]
fn a_breach_hold_is_released_only_when_nothing_of_its_rule_stands() {
    let mut state = running(4);
    let mut emitters = emitters(4);
    let rule = emitters.take_rule(risk_engine::RuleId(1)).unwrap();
    let cash = emitters.take_control(ControlId(10)).unwrap();
    let account = RiskScope::Account(account());
    let limit = state
        .place(&rule, breach(&rule, account, ReleaseRule::Operator), at(10))
        .unwrap()
        .hold
        .id;
    let held_cash = state
        .place(&cash, breach(&cash, account, ReleaseRule::Operator), at(10))
        .unwrap()
        .hold
        .id;
    let rule_1 = Some(risk_engine::RuleId(1));
    assert!(state.holds_breach(rule_1, account, Restriction::ReduceOnly));
    assert!(state.holds_breach(None, account, Restriction::ReduceOnly));
    assert!(!state.holds_breach(rule_1, account, Restriction::Halt));
    assert!(!state.holds_breach(rule_1, acme(), Restriction::ReduceOnly));
    assert!(!state.holds_breach(Some(risk_engine::RuleId(2)), account, Restriction::ReduceOnly));

    let broken = Standing(&[Some(1)], account);
    for (principal, expected) in [
        (PrincipalTag(99), ReleaseError::NotAuthorised),
        (OPERATOR, ReleaseError::LimitBroken),
    ] {
        let refused = state.release_breach(limit, principal, &broken, at(11));
        assert_eq!(refused.result, Err(expected));
        assert_eq!(refused.evidence.kind, EvidenceKind::Refusal);
        assert_eq!(refused.evidence.decision, DecisionCode::from(expected));
    }
    // No other kind of release takes it, and the hold survives a snapshot as it is.
    assert_eq!(
        state.release_by_operator(limit, OPERATOR, at(11)).result,
        Err(ReleaseError::WrongRule)
    );
    assert_eq!(
        state.release_condition(&rule, limit, at(11)).result,
        Err(ReleaseError::WrongRule)
    );
    let saved = snap(&mut state);
    let (mut restored, _) = ControlsState::restore(&config(4), &saved).unwrap();
    assert_eq!(
        restored.release_breach(limit, OPERATOR, &broken, at(12)).result,
        Err(ReleaseError::LimitBroken)
    );

    // The rule's breach does not hold cash's hold.
    let released = state.release_breach(held_cash, OPERATOR, &broken, at(12));
    assert_eq!(released.result.unwrap().kind, ChangeKind::Released);
    let released = state.release_breach(limit, OPERATOR, &Standing(&[None], account), at(13));
    assert_eq!(released.result.unwrap().kind, ChangeKind::Released);
    assert_eq!(state.state_at(account), TradingState::Active);
    assert_eq!(
        state.release_breach(limit, OPERATOR, &broken, at(14)).result,
        Err(ReleaseError::UnknownHold)
    );
}

#[test]
fn a_breach_hold_that_something_else_could_lift_is_refused() {
    let mut state = running(4);
    let mut emitters = emitters(4);
    let rule = emitters.take_rule(risk_engine::RuleId(1)).unwrap();
    let strategy = emitters.take_strategy().unwrap();
    let account = RiskScope::Account(account());
    for (emitter, release) in [
        (&rule, ReleaseRule::Condition),
        (&strategy, ReleaseRule::Operator),
    ] {
        assert_eq!(
            state.place(emitter, breach(emitter, account, release), at(10)),
            Err(PlaceError::BreachHold)
        );
    }
    assert_eq!(state.state_at(account), TradingState::Active);
}

/// No register entry, principal or setting is asked: the holds control every partition has
/// owns the hold, and only the log's own health lifts it.
#[test]
fn the_audit_logs_hold_is_lifted_by_nothing_but_a_healthy_log() {
    let config = config(2);
    let (mut state, mut emitters) = ControlsState::new(&config).unwrap();
    let holds = emitters.take_control(ControlId(4)).unwrap();
    let mut out = Published::default();
    state.audit_log(true, at(1), &mut out).unwrap();
    assert!(out.changes.is_empty());

    state.audit_log(false, at(2), &mut out).unwrap();
    let (placed, evidence) = out.changes[0];
    assert_eq!(placed.hold.key.source(), Source::Control(ControlId(4)));
    assert_eq!(placed.hold.key.scope(), RiskScope::Node);
    assert_eq!(placed.hold.key.reason(), Reason::AuditLog);
    assert_eq!(placed.hold.restriction, Restriction::Halt);
    assert_eq!(evidence.decision, DecisionCode::FindingRaised);

    let id = placed.hold.id;
    assert_eq!(
        state.release_by_operator(id, OPERATOR, at(3)).result,
        Err(ReleaseError::WrongRule)
    );
    state.record_run(
        &holds,
        LastRun {
            at: Some(at(4)),
            result: Some(RunResult::Pass),
            finding: None,
        },
    );
    assert_eq!(
        state.release_condition(&holds, id, at(5)).result,
        Err(ReleaseError::WrongRule)
    );
    let forged = holds.request(
        RiskScope::Node,
        Reason::AuditLog,
        Restriction::Halt,
        ReleaseRule::Condition,
    );
    assert_eq!(state.place(&holds, forged, at(6)), Err(PlaceError::AuditLogOnly));

    // It outlives a restart, and the healthy log lifts it afterwards.
    let image = snap(&mut state);
    let (mut restored, _) = ControlsState::restore(&config, &image).unwrap();
    restored.audit_log(true, at(7), &mut out).unwrap();
    let (released, evidence) = out.changes[1];
    assert_eq!(released.hold.id, id);
    assert_eq!(evidence.decision, DecisionCode::ConditionCleared);
    assert!(restored.holds().all(|hold| hold.key.reason() != Reason::AuditLog));
}

#[test]
fn an_emitter_of_another_bundle_of_the_same_register_is_refused() {
    let configuration = common::config(2);
    let (own, mut mine) = configuration.clone().issue_emitters();
    let (_, mut theirs) = configuration.issue_emitters();
    let foreign = theirs.take_control(ControlId(10)).unwrap();
    let mine = mine.take_control(ControlId(10)).unwrap();
    // Both banks of a node are built from the one issued configuration.
    for mut bank in [
        ControlsState::try_new(&own).unwrap(),
        ControlsState::try_new(&own).unwrap(),
    ] {
        let ask = |emitter: &controls_engine::Emitter| {
            emitter.request(
                RiskScope::Node,
                Reason::Finding(1),
                Restriction::Halt,
                ReleaseRule::Condition,
            )
        };
        let refused = bank.place(&foreign, ask(&foreign), common::at(1));
        assert_eq!(refused, Err(PlaceError::ForeignEmitter));
        assert!(!bank.record_run(&foreign, LastRun::default()));
        let held = bank.place(&mine, ask(&mine), common::at(1)).unwrap();
        assert_eq!(
            bank.release_condition(&foreign, held.hold.id, common::at(2))
                .result,
            Err(ReleaseError::NotOwner)
        );
    }
}

#[test]
fn a_start_places_the_startup_hold_again_and_forgets_its_prerequisites() {
    let mut state = common::running(2);
    assert_eq!(state.state_at(RiskScope::Node), TradingState::Active);
    let change = state.apply_startup_hold(common::at(5)).unwrap();
    assert_eq!(change.hold.key.reason(), Reason::Startup);
    let refused = state.release_by_operator(change.hold.id, common::OPERATOR, common::at(6));
    assert!(matches!(refused.result, Err(ReleaseError::StartupNotReady(_))));
}

#[test]
fn an_operators_command_needs_one_of_its_roles_at_one_of_its_scopes() {
    use controls_engine::RequiredRole::{HaltCancel, ReleaseHold, ReleaseHoldOrHaltCancel};
    let state = ControlsState::new(&config(2)).unwrap().0;
    let node = RiskScope::Node;
    let acme = acme();
    let may = |tag, required, scopes: &[RiskScope]| state.operator_may(tag, required, scopes);

    for required in [HaltCancel, ReleaseHold, ReleaseHoldOrHaltCancel] {
        assert!(may(OPERATOR, required, &[node]), "{required:?}");
        assert!(!may(APPROVER, required, &[node]), "{required:?}");
        assert!(!may(PrincipalTag(99), required, &[node]), "{required:?}");
    }
    // Either role of the two is enough, in scope only.
    assert!(may(DESK, ReleaseHoldOrHaltCancel, &[acme]));
    assert!(may(HALTER, ReleaseHoldOrHaltCancel, &[acme]));
    assert!(!may(DESK, HaltCancel, &[acme]));
    assert!(!may(HALTER, ReleaseHold, &[acme]));
    assert!(!may(HALTER, ReleaseHoldOrHaltCancel, &[node]));
    // One scope of several is enough.
    assert!(may(HALTER, HaltCancel, &[node, acme]));
}

#[test]
fn the_stream_remembers_that_its_startup_hold_was_released() {
    let mut state = ControlsState::try_new(&config(4)).unwrap();
    assert!(!state.startup_released());
    // A refused release is not a release.
    let id = startup_id(&state);
    assert!(state.release_by_operator(id, OPERATOR, at(1)).result.is_err());
    assert!(!state.startup_released());
    ready(&mut state);
    assert!(state.release_by_operator(id, OPERATOR, at(2)).result.is_ok());
    assert!(state.startup_released());

    // Starting again places the hold again; the opening stays over.
    state.apply_startup_hold(at(3)).unwrap();
    assert!(state.startup_released());

    // It survives a snapshot and a restart, and a copy.
    let snapshot = snap(&mut state);
    let (restored, _) = ControlsState::restore(&config(4), &snapshot).unwrap();
    assert!(restored.startup_released());
    let mut copy = ControlsState::try_new(&config(4)).unwrap();
    copy.copy_from(&state);
    assert!(copy.startup_released());
    let (fresh, _) = ControlsState::restore(
        &config(4),
        &snap(&mut ControlsState::try_new(&config(4)).unwrap()),
    )
    .unwrap();
    assert!(!fresh.startup_released());

    // No start-up hold and no release is a state no node reaches: it would reopen the opening.
    let mut reopened = snap(&mut ControlsState::try_new(&config(4)).unwrap());
    reopened.holds.slots[0] = None;
    assert!(!reopened.startup_released);
    assert!(ControlsState::restore(&config(4), &reopened).is_err());
    reopened.startup_released = true;
    assert!(ControlsState::restore(&config(4), &reopened).is_ok());
}
