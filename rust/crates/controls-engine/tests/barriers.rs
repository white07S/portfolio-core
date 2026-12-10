#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "tests fail by panicking and use small invented numbers"
)]

mod common;
#[allow(dead_code, reason = "shared with the data tests; this file uses some of it")]
#[path = "../../data-engine/tests/common/mod.rs"]
mod data;
#[path = "common/market.rs"]
mod market;

use cache::State;
use common::{Risk, owner, ready, risk, running};
use contracts::OrderSide;
use controls_engine::{
    ControlId, ControlsState, DecisionCode, EvidenceKind, Market, Restriction, StartupPrerequisite,
    TradingState,
};
use ids::{PhaseId, PrincipalTag};
use market::{AUCTION, CONTINUOUS, TTL, listed, ns, quoted};
use risk_engine::{PassedOrder, RiskScope};

fn order(risk: &mut Risk, id: &str, side: OrderSide, phase: PhaseId, now: i64) -> PassedOrder {
    risk.passed_with(id, side, phase, ns(1_000_000), ns(now))
}

fn code<T: std::fmt::Debug>(result: Result<T, (PassedOrder, controls_engine::Refused)>) -> DecisionCode {
    result.unwrap_err().1.evidence.decision
}

#[test]
fn clearing_consumes_the_proof_and_bounds_the_deadline() {
    let (mut state, mut risk) = (running(4), risk());
    let (data, calendar) = (quoted(500), listed());
    let market = Market {
        calendar: &calendar,
        data: &data,
    };
    let passed = order(&mut risk, "a", OrderSide::Buy, CONTINUOUS, 600);
    let (cleared, evidence) = state.clear(passed, market, TTL, ns(600)).unwrap();
    assert_eq!(evidence.kind, EvidenceKind::Pass);
    assert_eq!(cleared.command_deadline(), ns(700));
    assert_eq!(cleared.phase(), CONTINUOUS);
    assert!(state.recheck(&cleared, market, ns(601)).is_ok());
    // At the deadline the command no longer leaves.
    let late = state.recheck(&cleared, market, ns(700)).unwrap_err();
    assert_eq!(late.evidence.decision, DecisionCode::CommandExpired);
    assert_eq!(late.evidence.control, ControlId(6));

    // The cut-off ends the deadline before the time to live does.
    let passed = order(&mut risk, "b", OrderSide::Sell, CONTINUOUS, 39_950);
    let (cleared, _) = state.clear(passed, market, TTL, ns(39_950)).unwrap();
    assert_eq!(cleared.command_deadline(), ns(40_000));
}

#[test]
fn each_phase_is_judged_by_its_own_entry_interval_and_cut_off() {
    let state = running(4);
    let (data, calendar) = (quoted(500), listed());
    let market = Market {
        calendar: &calendar,
        data: &data,
    };
    let decision = |phase, now| {
        state
            .permission(&owner("ACME"), phase, market, ns(now))
            .map(|permission| permission.submit_before)
            .map_err(|refused| refused.evidence.decision)
    };
    assert_eq!(decision(CONTINUOUS, 600), Ok(ns(40_000)));
    assert_eq!(decision(AUCTION, 600), Err(DecisionCode::SessionUnavailable));
    // The cut-off instant itself is refused.
    assert_eq!(decision(CONTINUOUS, 40_000), Err(DecisionCode::AuctionCutoff));
    assert_eq!(
        decision(CONTINUOUS, 400_000),
        Err(DecisionCode::CalendarUnavailable)
    );
    let other = PhaseId {
        occurrence: 2,
        ..CONTINUOUS
    };
    assert_eq!(decision(other, 600), Err(DecisionCode::PhaseUnavailable));
}

#[test]
fn reference_data_is_required_except_for_a_proven_reduction() {
    let (mut state, mut risk) = (running(4), risk());
    // The quote is older than its maximum age by the time of the decision.
    let (data, calendar) = (quoted(500), listed());
    let market = Market {
        calendar: &calendar,
        data: &data,
    };
    let buy = order(&mut risk, "a", OrderSide::Buy, CONTINUOUS, 5_000);
    assert_eq!(
        code(state.clear(buy, market, TTL, ns(5_000))),
        DecisionCode::DataUnusable
    );
    let sell = order(&mut risk, "b", OrderSide::Sell, CONTINUOUS, 5_000);
    assert!(state.clear(sell, market, TTL, ns(5_000)).is_ok());
}

#[test]
fn reconciliation_holds_and_stale_proofs_stop_both_barriers() {
    let (data, calendar) = (quoted(500), listed());
    let market = Market {
        calendar: &calendar,
        data: &data,
    };
    let mut risk = risk();

    // A node that has not reconciled.
    let mut fresh = ControlsState::try_new(&common::config(4)).unwrap();
    let passed = order(&mut risk, "a", OrderSide::Buy, CONTINUOUS, 600);
    assert_eq!(
        code(fresh.clear(passed, market, TTL, ns(600))),
        DecisionCode::Unreconciled
    );
    ready(&mut fresh);
    let passed = order(&mut risk, "b", OrderSide::Buy, CONTINUOUS, 600);
    assert_eq!(
        code(fresh.clear(passed, market, TTL, ns(600))),
        DecisionCode::Held
    );

    let mut state = running(4);
    // A proof of an earlier turn.
    let passed = order(&mut risk, "c", OrderSide::Buy, CONTINUOUS, 600);
    assert_eq!(
        code(state.clear(passed, market, TTL, ns(601))),
        DecisionCode::StaleProof
    );
    let passed = order(&mut risk, "d", OrderSide::Buy, CONTINUOUS, 600);
    let (cleared, _) = state.clear(passed, market, TTL, ns(600)).unwrap();

    // A hold placed and released after clearance still makes it stale.
    let change = state
        .place_by_operator(RiskScope::Node, Restriction::ReduceOnly, PrincipalTag(1), ns(601))
        .unwrap();
    let held = state.recheck(&cleared, market, ns(602)).unwrap_err();
    assert_eq!(held.evidence.decision, DecisionCode::ReduceOnlyHeld);
    assert_eq!(
        state
            .permission(&owner("ACME"), CONTINUOUS, market, ns(602))
            .unwrap()
            .trading,
        TradingState::ReduceOnly
    );
    assert!(
        state
            .release_by_operator(change.hold.id, PrincipalTag(1), ns(603))
            .result
            .is_ok()
    );
    let stale = state.recheck(&cleared, market, ns(604)).unwrap_err();
    assert_eq!(stale.evidence.decision, DecisionCode::StaleProof);

    state.record_startup(StartupPrerequisite::Reconciliation, false);
    let lost = state.recheck(&cleared, market, ns(604)).unwrap_err();
    assert_eq!(lost.evidence.decision, DecisionCode::Unreconciled);
}

#[test]
fn the_barriers_do_not_allocate() {
    let (mut state, mut risk) = (running(4), risk());
    let (data, calendar) = (quoted(500), listed());
    let market = Market {
        calendar: &calendar,
        data: &data,
    };
    let passed = order(&mut risk, "a", OrderSide::Buy, CONTINUOUS, 600);
    let counted = allocation_counter::measure(|| {
        let _ = state.permission(&owner("ACME"), CONTINUOUS, market, ns(600));
        let (cleared, _) = state.clear(passed, market, TTL, ns(600)).unwrap();
        let _ = state.recheck(&cleared, market, ns(601));
    });
    assert_eq!(counted.count_total, 0);
}
