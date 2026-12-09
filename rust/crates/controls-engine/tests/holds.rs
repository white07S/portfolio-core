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
use common::{
    DESK, OPERATOR, account, at, config, id_of, instrument, owner, passes, ready, request, risk, running,
    startup_key,
};
use contracts::OrderSide;
use controls_engine::{
    ChangeKind, ControlId, ControlsState, DecisionCode, EvidenceKind, FaultPrerequisite, HoldKey,
    HoldRequest, InvalidSnapshot, LastRun, PlaceError, Reason, ReleaseError, ReleaseRule, Restriction,
    RunResult, Source, StartupPrerequisite, TradingState,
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

    let id = id_of(&state, startup_key());
    let attempt = |state: &mut ControlsState, who| state.release_by_operator(id, who, at(1));
    // Each prerequisite is needed on its own, in order, even for the recovery operator.
    for (prerequisite, code) in [
        (
            StartupPrerequisite::Reconciliation,
            DecisionCode::ReleaseStartupNotReconciled,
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
        assert_eq!(d.result, Err(ReleaseError::StartupNotReady(prerequisite)));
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
    // A condition cannot release it.
    assert_eq!(
        state.release_condition(id, at(1)).result,
        Err(ReleaseError::WrongRule)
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
    let first = state.apply_fault_hold(7, at(2));
    assert_eq!(first.kind, ChangeKind::Placed);
    assert_eq!(first.state, TradingState::Halted);
    assert_eq!(state.fault_hold(), Some(7));

    // Prerequisites met before a later fault do not count for it.
    state.record_fault(FaultPrerequisite::Reconciliation, true);
    let second = state.apply_fault_hold(8, at(3));
    assert_eq!(second.kind, ChangeKind::Updated);
    assert_eq!(second.hold.occurrences, 2);
    assert_eq!(second.hold.placed_at, at(2));
    assert_eq!(second.hold.id, first.hold.id, "a repeat keeps the hold");
    assert_eq!(state.fault_hold(), Some(8));
    assert_eq!(state.holds().count(), 1);
    let id = second.hold.id;
    for prerequisite in [
        FaultPrerequisite::Reconciliation,
        FaultPrerequisite::InputsResolved,
        FaultPrerequisite::TimersResumed,
    ] {
        let d = state.release_by_operator(id, OPERATOR, at(4));
        assert_eq!(d.result, Err(ReleaseError::FaultNotReady(prerequisite)));
        state.record_fault(prerequisite, true);
    }
    assert_eq!(
        state.release_by_operator(id, DESK, at(4)).result,
        Err(ReleaseError::NotAuthorised)
    );
    assert!(state.release_by_operator(id, OPERATOR, at(4)).result.is_ok());
    assert_eq!(state.fault_hold(), None);
    // The next fault needs its own prerequisites again.
    let next = state.apply_fault_hold(9, at(5)).hold.id;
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
            request(strategy, 2, Restriction::Halt, ReleaseRule::Operator),
            at(3),
        )
        .unwrap();
    assert_eq!(state.state_at(strategy), TradingState::Halted);
    assert_eq!(state.state_at(acme()), TradingState::ReduceOnly);

    // A halt of the node covers every scope; releasing the narrower hold leaves it.
    let node = state
        .place(
            request(RiskScope::Node, 3, Restriction::Halt, ReleaseRule::Operator),
            at(4),
        )
        .unwrap();
    assert_eq!(node.state, TradingState::Halted);
    assert_eq!(state.state_at(acme()), TradingState::Halted);
    passes(&mut state, 10, 5);
    let reduce = id_of(
        &state,
        request(acme(), 1, Restriction::Halt, ReleaseRule::Condition).key,
    );
    state.release_condition(reduce, at(5)).result.unwrap();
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
            request(acme(), 1, Restriction::ReduceOnly, ReleaseRule::Condition),
            at(2),
        )
        .unwrap();
    let again = state
        .place(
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
            request(acme(), 1, Restriction::Halt, ReleaseRule::Condition),
            at(2),
        )
        .unwrap()
        .hold
        .id;
    let oper = state
        .place(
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
    let d = state.release_condition(oper, at(3));
    assert_eq!(d.result, Err(ReleaseError::WrongRule));
    assert_eq!(d.evidence.decision, DecisionCode::ReleaseWrongRule);
    // The desk holds release at ACME only.
    assert!(state.release_by_operator(oper, DESK, at(4)).result.is_ok());
    assert_eq!(state.state_at(acme()), TradingState::Halted);

    // The condition needs the responsible control to have run and passed since the hold asked.
    let d = state.release_condition(cond, at(5));
    assert_eq!(d.result, Err(ReleaseError::ConditionNotCleared));
    assert_eq!(d.evidence.decision, DecisionCode::ReleaseConditionNotCleared);
    passes(&mut state, 10, 2);
    assert_eq!(
        state.release_condition(cond, at(5)).result,
        Err(ReleaseError::ConditionNotCleared),
        "a pass no later than the request is not a reevaluation"
    );
    state
        .place(
            request(acme(), 1, Restriction::Halt, ReleaseRule::Condition),
            at(6),
        )
        .unwrap();
    passes(&mut state, 10, 5);
    assert_eq!(
        state.release_condition(cond, at(7)).result,
        Err(ReleaseError::ConditionNotCleared),
        "the control found it again after that pass"
    );
    passes(&mut state, 10, 8);
    assert!(state.release_condition(cond, at(9)).result.is_ok());
    assert_eq!(state.state_at(acme()), TradingState::Active);
    assert_eq!(
        state.release_condition(cond, at(10)).result,
        Err(ReleaseError::UnknownHold)
    );
}

#[test]
fn a_late_release_of_a_gone_hold_does_not_remove_its_successor() {
    let mut state = running(4);
    let hold = request(acme(), 1, Restriction::Halt, ReleaseRule::Operator);
    let first = state.place(hold, at(2)).unwrap().hold.id;
    assert!(state.release_by_operator(first, OPERATOR, at(3)).result.is_ok());
    let second = state.place(hold, at(4)).unwrap();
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
    let with = |source, reason, release| HoldRequest {
        key: HoldKey {
            source,
            scope: acme(),
            reason,
        },
        restriction: Restriction::Halt,
        release,
    };
    // The kernel's holds are the kernel's own.
    assert_eq!(
        state.place(
            with(Source::Kernel, Reason::Finding(1), ReleaseRule::Operator),
            at(2)
        ),
        Err(PlaceError::KernelOnly)
    );
    for reason in [Reason::Startup, Reason::Fault(1)] {
        assert_eq!(
            state.place(
                with(Source::Control(ControlId(10)), reason, ReleaseRule::Operator),
                at(2)
            ),
            Err(PlaceError::KernelOnly)
        );
    }
    assert_eq!(
        state.place(
            with(Source::Operator, Reason::Operator, ReleaseRule::Operator),
            at(2)
        ),
        Err(PlaceError::OperatorSource)
    );
    // A control or a rule the register does not have.
    assert_eq!(
        state.place(
            with(
                Source::Control(ControlId(99)),
                Reason::Finding(1),
                ReleaseRule::Operator
            ),
            at(2)
        ),
        Err(PlaceError::UnknownSource)
    );
    assert_eq!(
        state.place(
            with(
                Source::Limit(risk_engine::RuleId(9)),
                Reason::Finding(1),
                ReleaseRule::Operator
            ),
            at(2)
        ),
        Err(PlaceError::UnknownSource)
    );
    // A strategy cannot ask for a hold that clears itself.
    assert_eq!(
        state.place(
            with(Source::Strategy, Reason::Strategy, ReleaseRule::Condition),
            at(2)
        ),
        Err(PlaceError::ReleaseRule)
    );
    assert!(
        state
            .place(
                with(
                    Source::Limit(risk_engine::RuleId(1)),
                    Reason::Finding(1),
                    ReleaseRule::Condition
                ),
                at(2)
            )
            .is_ok()
    );
    assert!(
        state
            .place(
                with(Source::Strategy, Reason::Strategy, ReleaseRule::Operator),
                at(2)
            )
            .is_ok()
    );
    assert_eq!(state.holds().count(), 2);

    // An operator's hold needs the halt-and-cancel role at its scope.
    assert_eq!(
        state.place_by_operator(acme(), Restriction::Halt, DESK, at(3)),
        Err(PlaceError::NotAuthorised)
    );
    let placed = state
        .place_by_operator(acme(), Restriction::Halt, OPERATOR, at(3))
        .unwrap();
    assert_eq!(placed.hold.key.source, Source::Operator);
    assert_eq!(placed.hold.release, ReleaseRule::Operator);
}

#[test]
fn a_full_table_refuses_and_changes_nothing_while_the_reserved_holds_stay_available() {
    let mut state = running(2);
    state
        .place(
            request(acme(), 1, Restriction::Halt, ReleaseRule::Operator),
            at(2),
        )
        .unwrap();
    state
        .place(
            request(acme(), 2, Restriction::Halt, ReleaseRule::Operator),
            at(2),
        )
        .unwrap();
    let before = state.epoch();
    assert!(
        state.place(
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
                request(acme(), 2, Restriction::Halt, ReleaseRule::Operator),
                at(3)
            )
            .is_ok()
    );
    // The fault hold has its own slot.
    state.apply_fault_hold(1, at(4));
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
        .place(request(other, 1, Restriction::Halt, ReleaseRule::Operator), at(1))
        .unwrap();
    assert!(clean.decide(&buy, at(15)).result.is_ok());
    let mut ours = running(4);
    ours.place(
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
            request(acme(), 1, Restriction::Halt, ReleaseRule::Condition),
            at(2),
        )
        .unwrap();
    let epoch = state.epoch();
    assert!(epoch > start);
    passes(&mut state, 10, 3);
    assert!(state.release_condition(held.hold.id, at(4)).result.is_ok());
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
    assert!(state.record_run(ControlId(10), run));
    assert_eq!(state.last_run(ControlId(10)), Some(run));
    assert!(!state.record_run(ControlId(77), run));
    assert_eq!(state.last_run(ControlId(77)), None);
}

#[test]
fn copy_restores_every_value_without_allocating_even_when_full() {
    let mut full = running(2);
    full.place(
        request(acme(), 1, Restriction::Halt, ReleaseRule::Operator),
        at(2),
    )
    .unwrap();
    full.place(
        request(acme(), 2, Restriction::ReduceOnly, ReleaseRule::Condition),
        at(2),
    )
    .unwrap();
    full.apply_fault_hold(3, at(3));
    full.record_run(
        ControlId(10),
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
    assert!(target.holds().all(|h| h.key.reason != Reason::Startup));
    // Full, and still full: a third ordinary hold is refused.
    assert!(
        target
            .place(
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
    let held = state.place(hold, at(1)).unwrap().hold.id;
    let fault = state.apply_fault_hold(5, at(1)).hold.id;
    let allocated = allocation_counter::measure(|| {
        state.place(hold, at(2)).unwrap();
        state.place(hold, at(3)).unwrap();
        let _ = state.decide(&buy, at(4));
        let _ = state.state_at(acme());
        let _ = state.restricted_since(&owner("ACME"), 0);
        state.apply_fault_hold(5, at(5));
        state.record_fault(FaultPrerequisite::Reconciliation, true);
        let _ = state.release_by_operator(fault, OPERATOR, at(6));
        let _ = state.release_condition(held, at(7));
        state.record_run(ControlId(10), LastRun::default());
    });
    assert_eq!(allocated.count_total, 0);
}

#[test]
fn banks_roll_a_failed_turn_back() {
    let mut banks = Banks::<ControlsState>::try_new(&config(4)).unwrap();
    banks.with_working(|s| {
        ready(s);
        let id = id_of(s, startup_key());
        s.release_by_operator(id, OPERATOR, at(1)).result.unwrap();
        s.place(
            request(acme(), 1, Restriction::Halt, ReleaseRule::Operator),
            at(2),
        )
        .unwrap();
    });
    banks.commit();
    banks.with_working(|s| {
        s.apply_fault_hold(4, at(3));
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
            request(acme(), 1, Restriction::Halt, ReleaseRule::Operator),
            at(2),
        )
        .unwrap()
        .hold
        .id;
    state.release_by_operator(gone, OPERATOR, at(3)).result.unwrap();
    state
        .place(
            request(acme(), 2, Restriction::ReduceOnly, ReleaseRule::Condition),
            at(4),
        )
        .unwrap();
    state.apply_fault_hold(3, at(5));
    state.record_fault(FaultPrerequisite::Reconciliation, true);
    passes(&mut state, 10, 6);

    let snapshot = state.snapshot();
    let restored = ControlsState::restore(&config(3), &snapshot).unwrap();
    assert_eq!(restored.snapshot(), snapshot);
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
    let mut restored = restored;
    let next = restored
        .place(
            request(acme(), 9, Restriction::Halt, ReleaseRule::Operator),
            at(7),
        )
        .unwrap();
    assert!(restored.holds().filter(|hold| hold.id == next.hold.id).count() == 1);

    // Another size, or contents no partition could have made, are refused.
    assert_eq!(
        ControlsState::restore(&config(4), &snapshot).unwrap_err(),
        InvalidSnapshot::Shape
    );
    let mut bad = snapshot.clone();
    bad.holds.floor = bad.holds.epoch + 1;
    assert_eq!(
        ControlsState::restore(&config(3), &bad).unwrap_err(),
        InvalidSnapshot::Counters
    );
    let mut bad = snapshot.clone();
    bad.holds.slots.swap(0, 2);
    assert_eq!(
        ControlsState::restore(&config(3), &bad).unwrap_err(),
        InvalidSnapshot::ReservedSlot
    );
    let mut bad = snapshot;
    bad.last_runs.pop();
    assert_eq!(
        ControlsState::restore(&config(3), &bad).unwrap_err(),
        InvalidSnapshot::Shape
    );
}
