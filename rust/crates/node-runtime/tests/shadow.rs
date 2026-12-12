//! A node run with the orders port that sends nothing, through the production chain.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::result_large_err,
    reason = "tests fail by panicking and use small invented numbers"
)]

#[path = "../../node/tests/chain/mod.rs"]
mod chain;
mod harness;

use std::num::NonZeroUsize;

use chain::common::account;
use chain::{common, data};
use contracts::ClientOrderId;
use controls_engine::{EvidenceKind, TradingState};
use harness::{BUY_NOW, LARGE_NOW, Process, commands, journalled, told};
use node::{Code, DecisionCode, Fact, Input, LifecycleInput, OperatorCommand, OutputData, Scope};
use node_runtime::{Dispatched, RestoreFrom, ShadowOrders};
use orders::Status;
use risk_engine::{Check, RiskScope};
use strategy_engine::OrderFact;

fn shadow() -> ShadowOrders {
    ShadowOrders::try_new(NonZeroUsize::new(8).unwrap()).unwrap()
}

fn active() -> Process<ShadowOrders> {
    let mut process = Process::with_port(chain::Setup::default(), shadow());
    process.activate();
    process
}

/// Send what is owed through the port, give back its answer, and run the turns that follow.
fn withhold(process: &mut Process<ShadowOrders>) -> Dispatched {
    let sent = process.dispatch();
    assert!(matches!(sent, Dispatched::Sent { .. }), "{sent:?}");
    // The next call collects the port's answer, which is the next turn's input.
    assert_eq!(process.dispatch(), Dispatched::Blocked);
    process.drain();
    sent
}

fn facts(outputs: &[OutputData<node::CommandData>]) -> impl Iterator<Item = &Fact> {
    outputs.iter().filter_map(|output| {
        if let OutputData::Fact(fact) = output {
            Some(fact)
        } else {
            None
        }
    })
}

/// The accounts' and the node's trading state.
fn states(process: &Process<ShadowOrders>) -> [TradingState; 2] {
    [
        process.trading(),
        process.trading_in(RiskScope::Account(account())),
    ]
}

#[test]
fn a_placement_is_withheld_and_the_order_closed_as_never_sent_with_no_hold() {
    let mut process = active();
    let holds = process.holds();
    assert_eq!(commands(&process.quote(200, BUY_NOW)), 1);
    withhold(&mut process);
    assert_eq!(process.status("a"), Some(Status::NeverSent));
    assert_eq!(process.reservations(), 0);
    assert_eq!(process.holds(), holds);
    assert_eq!(states(&process), [TradingState::Active; 2]);
    assert_eq!(process.dispatch(), Dispatched::Idle);
    // The strategy is told its order is closed, by its notification timer in a later turn.
    for _ in 0..3 {
        process.clock.0.set(process.clock.0.get() + 5);
        process.drain();
    }
    assert_eq!(
        told(),
        Some(OrderFact {
            client_order_id: ClientOrderId::new("a").unwrap(),
            status: Status::NeverSent,
        })
    );

    // Cleared again: a second placement is withheld the same way.
    assert_eq!(commands(&process.quote(300, BUY_NOW)), 1);
    withhold(&mut process);
    assert_eq!(process.status("b"), Some(Status::NeverSent));
    assert_eq!(process.reservations(), 0);
    assert_eq!(states(&process), [TradingState::Active; 2]);
    assert_eq!(process.holds(), holds);
}

#[test]
fn the_journal_holds_the_command_and_that_it_was_withheld() {
    let mut process = active();
    process.quote(200, BUY_NOW);
    withhold(&mut process);
    let turns = journalled(process.runner.journal_mut());
    let placed = turns
        .iter()
        .flat_map(|turn| turn.outputs())
        .filter(|output| matches!(output.payload(), OutputData::Command(_)))
        .count();
    let withheld = turns
        .iter()
        .filter(|turn| {
            matches!(
                &turn.input().payload().0,
                Input::Lifecycle(LifecycleInput::DeliveryCheck {
                    code: Code::ShadowWithheld,
                    ..
                })
            )
        })
        .count();
    assert_eq!((placed, withheld), (1, 1));
}

#[test]
fn a_risk_refusal_is_as_with_a_real_port() {
    let mut process = active();
    let released = process.quote(200, LARGE_NOW);
    assert_eq!(commands(&released), 0);
    let refusals: Vec<_> = facts(&released)
        .filter_map(|fact| {
            if let Fact::RiskRefused { refusal, .. } = fact {
                Some(*refusal)
            } else {
                None
            }
        })
        .collect();
    let [refusal] = refusals.as_slice() else {
        panic!("one refusal: {refusals:?}")
    };
    assert_eq!(
        (refusal.check, refusal.scope),
        (Check::CashLimit, Some(RiskScope::Account(account())))
    );
    assert_eq!(process.dispatch(), Dispatched::Idle);
    assert_eq!(process.status("a"), None);
}

#[test]
fn a_hold_by_the_guard_is_unchanged() {
    let mut process = active();
    process.quote(200, BUY_NOW);
    // Past the command's deadline when it comes to be sent.
    process.clock.0.set(6_000);
    let held = process.dispatch();
    assert!(
        matches!(
            held,
            Dispatched::Held {
                code: Code::CommandExpired,
                ..
            }
        ),
        "{held:?}"
    );
    process.drain();
    assert_eq!(process.status("a"), Some(Status::NeverSent));
    assert_eq!(process.reservations(), 0);
}

#[test]
fn a_halt_by_controls_refuses_the_order_at_controls_not_before() {
    let mut process = active();
    process.step(
        150,
        Process::operator(
            OperatorCommand::Halt {
                scope: Scope::Account(account()),
            },
            "halt-1",
        ),
    );
    assert_eq!(
        process.trading_in(RiskScope::Account(account())),
        TradingState::Halted
    );
    let released = process.quote(200, BUY_NOW);
    assert_eq!(commands(&released), 0);
    // Not the strategy's first barrier, which looks at the node's scope: controls' own.
    assert!(!facts(&released).any(|fact| matches!(fact, Fact::Rejected(_))));
    let evidence: Vec<_> = facts(&released)
        .filter_map(|fact| {
            if let Fact::Evidence(evidence) = fact {
                Some(evidence).filter(|evidence| evidence.kind == EvidenceKind::Refusal)
            } else {
                None
            }
        })
        .collect();
    let [refusal] = evidence.as_slice() else {
        panic!("one refusal by controls: {evidence:?}")
    };
    assert_eq!(refusal.scope, Scope::Account(account()));
    assert_eq!(refusal.decision, DecisionCode::Held);
    assert!(facts(&released).any(|fact| matches!(fact, Fact::Unplaced { .. })));
    assert_eq!(process.dispatch(), Dispatched::Idle);
    assert_eq!(process.status("a"), None);
}

#[test]
fn an_operators_cancel_committed_before_the_placement_is_sent_changes_nothing() {
    let mut process = active();
    let holds = process.holds();
    process.quote(200, BUY_NOW);
    let cancel = OperatorCommand::Cancel {
        client_order_id: ClientOrderId::new("a").unwrap(),
    };
    let released = process.step(201, Process::operator(cancel, "cancel-1"));
    assert_eq!(
        commands(&released),
        1,
        "the cancel is committed beside the placement"
    );

    // The placement is first, and withheld.
    withhold(&mut process);
    assert_eq!(process.status("a"), Some(Status::NeverSent));
    // Then the cancel reaches the port, which answers NotSent.
    assert!(matches!(process.dispatch(), Dispatched::Sent { .. }));
    assert_eq!(process.dispatch(), Dispatched::Blocked);
    let turns = journalled(process.runner.journal_mut()).len();
    process.drain();
    let journal = journalled(process.runner.journal_mut());
    assert!(journal.len() > turns);
    let failed = journal
        .iter()
        .filter(|turn| {
            matches!(
                &turn.input().payload().0,
                Input::Lifecycle(LifecycleInput::DeliveryFailed {
                    code: Code::VenueUnreachable,
                    ..
                })
            )
        })
        .count();
    assert_eq!(failed, 1, "the port's NotSent reached the node");
    // No unknown outcome, no hold, no halt.
    assert_eq!(process.status("a"), Some(Status::NeverSent));
    assert_eq!(process.reservations(), 0);
    assert_eq!(process.holds(), holds);
    assert_eq!(states(&process), [TradingState::Active; 2]);
    assert_eq!(process.dispatch(), Dispatched::Idle);
}

#[test]
fn a_kill_committed_before_the_placement_is_sent_holds_it_and_resolves() {
    let mut process = active();
    process.quote(200, BUY_NOW);
    let kill = OperatorCommand::Kill { scope: Scope::Node };
    let released = process.step(201, Process::operator(kill, "kill-1"));
    // The sweep marked the staged order, visited it, and found nothing more due.
    let sweeps: Vec<_> = facts(&released)
        .filter_map(|fact| {
            if let Fact::Sweep { due } = fact {
                Some(*due)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(sweeps.last(), Some(&0), "{sweeps:?}");
    assert_eq!(commands(&released), 1, "the sweep's cancel is committed");
    assert!(process.holds().contains(&controls_engine::Reason::Kill));
    assert_eq!(process.trading(), TradingState::Halted);

    // The guard holds the placement: it never reaches the port.
    let held = process.dispatch();
    assert!(matches!(held, Dispatched::Held { .. }), "{held:?}");
    assert_eq!(commands(&process.drain()), 0);
    assert_eq!(process.status("a"), Some(Status::NeverSent));
    assert_eq!(process.reservations(), 0);
    // The cancel changes nothing, and nothing is owed that would halt an account.
    let holds = process.holds();
    while !matches!(process.dispatch(), Dispatched::Idle) {
        process.drain();
    }
    assert_eq!(process.status("a"), Some(Status::NeverSent));
    assert_eq!(process.holds(), holds);
    assert_eq!(process.reservations(), 0);
}

#[test]
fn a_command_owed_at_a_restart_is_an_unknown_outcome_whatever_the_port() {
    let mut process = active();
    process.quote(200, BUY_NOW);
    // The process stops between the placement's commit and the turn of its withholding.
    let mut process = process.restart_with(RestoreFrom::Genesis, shadow());
    process.drain();
    assert!(matches!(process.dispatch(), Dispatched::Returned { .. }));
    let released = process.drain();
    assert!(
        facts(&released).any(|fact| matches!(fact, Fact::VenueQuery(_))),
        "the venue is asked"
    );
    assert_eq!(process.status("a"), Some(Status::PendingNew));
    assert_eq!(process.reservations(), 1);
    assert_eq!(
        process.trading_in(RiskScope::Account(account())),
        TradingState::Halted
    );
}

#[test]
fn the_journal_of_a_shadow_run_replays_to_the_same_state() {
    let mut process = active();
    process.quote(200, BUY_NOW);
    withhold(&mut process);
    process.quote(201, BUY_NOW);
    withhold(&mut process);
    let state = process.document();
    let restarted = process.restart_with(RestoreFrom::Genesis, shadow());
    assert_eq!(restarted.document(), state);
}
