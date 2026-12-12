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

use chain::{common, data};
use harness::{BUY_NOW, LARGE_NOW, Process, commands, limits, run};
use journal::{Codec, Frame, Journal as _, MemoryStore, RecordSeq};
use node::{
    Code, CommandData, DurableTurn, Input, LifecycleInput, OperatorCommand, OutputData, Scope, decode_turn,
};
use node_runtime::{Dispatched, RestoreFrom, ShadowOrders};
use orders::Status;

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

#[test]
fn a_placement_is_withheld_and_the_order_closed_as_never_sent_with_no_hold() {
    let mut process = active();
    let holds = process.holds();
    assert_eq!(commands(&process.quote(200, BUY_NOW)), 1);
    withhold(&mut process);
    assert_eq!(process.status("a"), Some(Status::NeverSent));
    assert_eq!(process.reservations(), 0);
    assert_eq!(process.holds(), holds);
    assert_eq!(process.trading(), controls_engine::TradingState::Active);
    assert_eq!(process.dispatch(), Dispatched::Idle);

    // Cleared again: a second placement is withheld the same way.
    assert_eq!(commands(&process.quote(201, BUY_NOW)), 1);
    withhold(&mut process);
    assert_eq!(process.status("a"), Some(Status::NeverSent));
    assert_eq!(process.reservations(), 0);
    assert_eq!(process.trading(), controls_engine::TradingState::Active);
    assert_eq!(process.holds(), holds);
}

fn journalled(journal: &mut MemoryStore) -> Vec<DurableTurn<CommandData>> {
    let codec = Codec::new(limits());
    let mut bytes = vec![0; 1024 * 1024];
    let mut frames = vec![Frame::default(); 256];
    let page = run(journal.read(RecordSeq::BEFORE_FIRST, &mut bytes, &mut frames)).unwrap();
    let mut scratch = vec![0; limits().turn_bytes()];
    let mut rest = bytes.as_slice();
    frames[..page.turns]
        .iter()
        .map(|frame| {
            let (document, after) = rest.split_at(frame.len);
            rest = after;
            decode_turn(codec, document, &mut scratch).unwrap()
        })
        .collect()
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
    assert_eq!(commands(&process.quote(200, LARGE_NOW)), 0);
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
fn a_halt_by_controls_stops_the_placement_before_the_port() {
    let mut process = active();
    process.step(
        150,
        Process::operator(OperatorCommand::Halt { scope: Scope::Node }, "halt-1"),
    );
    assert_eq!(commands(&process.quote(200, BUY_NOW)), 0);
    assert_eq!(process.dispatch(), Dispatched::Idle);
    assert_eq!(process.status("a"), None);
}

#[test]
fn a_kill_finds_nothing_to_cancel_and_completes() {
    let mut process = active();
    process.quote(200, BUY_NOW);
    withhold(&mut process);
    let kill = OperatorCommand::Kill { scope: Scope::Node };
    let released = process.step(300, Process::operator(kill, "kill-1"));
    assert_eq!(commands(&released), 0);
    assert_eq!(commands(&process.drain()), 0);
    assert_eq!(process.dispatch(), Dispatched::Idle);
    assert_eq!(process.status("a"), Some(Status::NeverSent));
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
