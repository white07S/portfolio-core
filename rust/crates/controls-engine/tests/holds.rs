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
use common::{DESK, OPERATOR, account, at, config, instrument, owner, request, risk, running, startup_key};
use contracts::OrderSide;
use controls_engine::{
    ChangeKind, ControlId, ControlsState, DecisionCode, EvidenceKind, HoldKey, LastRun, Reason, ReleaseError,
    ReleaseRule, Restriction, RunResult, Source, TradingState,
};
use ids::{PrincipalTag, StrategyTag};
use risk_engine::RiskScope;

fn acme() -> RiskScope {
    RiskScope::Instrument(instrument("ACME"))
}

#[test]
fn the_node_starts_halted_and_only_an_authorised_reconciled_operator_releases_it() {
    let mut state = ControlsState::try_new(&config(4)).unwrap();
    assert_eq!(state.state_at(RiskScope::Node), TradingState::Halted);
    assert_eq!(state.state_at(acme()), TradingState::Halted);

    let key = startup_key();
    let refused = |state: &mut ControlsState, who| state.release_by_operator(key, who, at(1));
    // Not reconciled: even the recovery operator is refused.
    let d = refused(&mut state, OPERATOR);
    assert_eq!(d.result, Err(ReleaseError::StartupNotReconciled));
    assert_eq!(d.evidence.kind, EvidenceKind::Refusal);
    assert_eq!(d.evidence.decision, DecisionCode::ReleaseStartupNotReconciled);

    state.record_startup_reconciliation();
    // Reconciled, but a desk that holds no node scope, and an unknown tag, may not.
    assert_eq!(refused(&mut state, DESK).result, Err(ReleaseError::NotAuthorised));
    assert_eq!(
        refused(&mut state, PrincipalTag(99)).result,
        Err(ReleaseError::NotAuthorised)
    );
    // A condition cannot release it.
    assert_eq!(
        state.release_condition(key, at(1)).result,
        Err(ReleaseError::WrongRule)
    );
    assert_eq!(state.state_at(RiskScope::Node), TradingState::Halted);

    let d = refused(&mut state, OPERATOR);
    let change = d.result.unwrap();
    assert_eq!(change.kind, ChangeKind::Released);
    assert_eq!(change.state, TradingState::Active);
    assert_eq!(d.evidence.kind, EvidenceKind::Release);
    assert_eq!(d.evidence.decision, DecisionCode::HoldReleased);
    assert_eq!(d.evidence.cause, Some(Reason::Startup));
    assert_eq!(d.evidence.control, ControlId(4));
    assert_eq!(state.holds().count(), 0);
    assert_eq!(
        refused(&mut state, OPERATOR).result,
        Err(ReleaseError::UnknownHold)
    );
}

#[test]
fn the_fault_hold_needs_a_reconciliation_after_the_fault() {
    let mut state = running(4);
    let first = state.apply_fault_hold(7, at(2));
    assert_eq!(first.kind, ChangeKind::Placed);
    assert_eq!(first.state, TradingState::Halted);
    assert_eq!(state.fault_hold(), Some(7));
    let key = first.hold.key;

    // A reconciliation before a later fault does not count for it.
    state.record_fault_reconciliation();
    let second = state.apply_fault_hold(8, at(3));
    assert_eq!(second.kind, ChangeKind::Updated);
    assert_eq!(second.hold.occurrences, 2);
    assert_eq!(second.hold.placed_at, at(2));
    assert_eq!(state.fault_hold(), Some(8));
    assert_eq!(state.holds().count(), 1);
    let key_now = second.hold.key;
    assert_ne!(key, key_now);
    assert_eq!(
        state.release_by_operator(key_now, OPERATOR, at(4)).result,
        Err(ReleaseError::FaultNotReconciled)
    );
    state.record_fault_reconciliation();
    assert_eq!(
        state.release_by_operator(key_now, DESK, at(4)).result,
        Err(ReleaseError::NotAuthorised)
    );
    assert!(state.release_by_operator(key_now, OPERATOR, at(4)).result.is_ok());
    assert_eq!(state.fault_hold(), None);
    // The next fault needs its own reconciliation again.
    let next = state.apply_fault_hold(9, at(5)).hold.key;
    assert_eq!(
        state.release_by_operator(next, OPERATOR, at(6)).result,
        Err(ReleaseError::FaultNotReconciled)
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
    state
        .release_condition(
            request(acme(), 1, Restriction::Halt, ReleaseRule::Condition).key,
            at(5),
        )
        .result
        .unwrap();
    assert_eq!(state.state_at(acme()), TradingState::Halted);
    state
        .release_by_operator(node.hold.key, OPERATOR, at(6))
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
    let cond = request(acme(), 1, Restriction::Halt, ReleaseRule::Condition);
    let oper = request(acme(), 2, Restriction::Halt, ReleaseRule::Operator);
    state.place(cond, at(2)).unwrap();
    state.place(oper, at(2)).unwrap();

    assert_eq!(
        state.release_by_operator(cond.key, OPERATOR, at(3)).result,
        Err(ReleaseError::WrongRule)
    );
    let d = state.release_condition(oper.key, at(3));
    assert_eq!(d.result, Err(ReleaseError::WrongRule));
    assert_eq!(d.evidence.decision, DecisionCode::ReleaseWrongRule);
    // The desk holds release at ACME only.
    assert!(state.release_by_operator(oper.key, DESK, at(4)).result.is_ok());
    assert_eq!(state.state_at(acme()), TradingState::Halted);
    assert!(state.release_condition(cond.key, at(5)).result.is_ok());
    assert_eq!(state.state_at(acme()), TradingState::Active);
    let unknown = HoldKey {
        source: Source::Operator,
        ..cond.key
    };
    assert_eq!(
        state.release_condition(unknown, at(6)).result,
        Err(ReleaseError::UnknownHold)
    );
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
        state
            .place(
                request(acme(), 3, Restriction::Halt, ReleaseRule::Operator),
                at(3)
            )
            .is_err()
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
    let key = request(acme(), 1, Restriction::Halt, ReleaseRule::Condition).key;
    state
        .place(
            request(acme(), 1, Restriction::Halt, ReleaseRule::Condition),
            at(2),
        )
        .unwrap();
    let held = state.epoch();
    assert!(held > start);
    assert!(state.release_condition(key, at(3)).result.is_ok());
    assert_eq!(state.epoch(), held, "a release does not lower or raise it");
    assert!(!state.restricted_since(&owner("ACME"), held));
    // A hold that is gone restricts nothing; a clearance is re-checked against the holds in force.
    assert!(!state.restricted_since(&owner("ACME"), start));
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
    let allocated = allocation_counter::measure(|| {
        state.place(hold, at(2)).unwrap();
        state.place(hold, at(3)).unwrap();
        let _ = state.decide(&buy, at(4));
        let _ = state.state_at(acme());
        let _ = state.restricted_since(&owner("ACME"), 0);
        state.apply_fault_hold(5, at(5));
        state.record_fault_reconciliation();
        let _ = state.release_by_operator(startup_key(), OPERATOR, at(6));
        let _ = state.release_condition(hold.key, at(7));
        state.record_run(ControlId(10), LastRun::default());
    });
    assert_eq!(allocated.count_total, 0);
}

#[test]
fn banks_roll_a_failed_turn_back() {
    let mut banks = Banks::<ControlsState>::try_new(&config(4)).unwrap();
    banks.with_working(|s| {
        s.record_startup_reconciliation();
        s.release_by_operator(startup_key(), OPERATOR, at(1))
            .result
            .unwrap();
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
        ReleaseError::StartupNotReconciled,
        ReleaseError::FaultNotReconciled,
    ] {
        assert!(DecisionCode::ALL.contains(&DecisionCode::from(error)));
    }
}

#[test]
fn the_partition_stays_small() {
    assert!(std::mem::size_of::<controls_engine::Hold>() <= 128);
    assert!(std::mem::size_of::<controls_engine::Evidence>() <= 160);
}
