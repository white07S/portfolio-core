//! The production chain driven by the commit runner, and restarted from what it committed.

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

use chain::common::{self, account};
use chain::{Setup, data, ms};
use contracts::{ClientOrderId, CommandId};
use controls_engine::{Reason as HoldReason, TradingState};
use execution_engine::SendState;
use harness::{BUY_NOW, Process, commands, filled, run};
use node::{Code, Fact, Input, LifecycleInput, OperatorCommand, OutputData, Scope, VenueFact};
use node_runtime::{Dispatched, Query, RequestError, RestoreFrom, SendResult, Transport};
use orders::{CommandOutcome, OrderEvent, Status};

/// A history with a snapshot in its middle: orders before and after it, and a fill.
fn lived() -> Process {
    let mut process = Process::active();
    process.quote(200, BUY_NOW);
    process.quote(201, BUY_NOW);
    run(process.runner.store_snapshot()).unwrap();
    process.step(202, filled("a", "exec-1", 202));
    process.quote(203, BUY_NOW);
    process
}

#[test]
fn a_restart_from_a_snapshot_and_one_from_the_journal_alone_go_on_alike() {
    let went_on = [RestoreFrom::LatestSnapshot, RestoreFrom::Genesis].map(|from| {
        let live = lived();
        let state = live.document();
        let mut process = live.restart(from);
        assert_eq!(process.document(), state, "{from:?}");

        let mut released = process.drain();
        released.extend(process.quote(400, BUY_NOW));
        let kill = OperatorCommand::Kill { scope: Scope::Node };
        released.extend(process.step(401, Process::operator(kill, "kill-1")));
        (released, process.document())
    });
    let [(snapshot, snapshot_state), (journal, journal_state)] = went_on;
    assert!(commands(&snapshot) >= 2, "{snapshot:?}");
    assert_eq!(snapshot, journal);
    assert_eq!(snapshot_state, journal_state);
}

#[test]
fn a_restart_in_a_kills_sweep_lets_the_remaining_cancels_leave_by_themselves() {
    for from in [RestoreFrom::LatestSnapshot, RestoreFrom::Genesis] {
        let mut process = Process::in_a_sweep();
        run(process.runner.store_snapshot()).unwrap();
        let mut process = process.restart(from);
        // Nothing is queued.
        assert_eq!(commands(&process.drain()), 2, "{from:?}");
    }
}

#[test]
fn a_start_after_a_restore_is_halted_and_asks_for_waiting_work_itself() {
    let mut process = Process::in_a_sweep();
    run(process.runner.store_snapshot()).unwrap();
    let mut process = process.restart(RestoreFrom::LatestSnapshot);
    // The first turn is `Start`.
    assert_eq!(commands(&process.turn().unwrap()), 0);
    assert_eq!(process.trading(), TradingState::Halted);
    assert!(process.holds().contains(&HoldReason::Startup));
    assert_eq!(commands(&process.turn().unwrap()), 1);

    // An active node without waiting work is halted too, and has nothing to ask for.
    let mut process = Process::active().restart(RestoreFrom::Genesis);
    process.drain();
    assert_eq!(process.trading(), TradingState::Halted);
    assert!(process.holds().contains(&HoldReason::Startup));
}

#[test]
fn no_turn_of_the_runner_allocates_after_a_restore() {
    let mut process = Process::in_a_sweep();
    run(process.runner.store_snapshot()).unwrap();
    let mut process = process.restart(RestoreFrom::LatestSnapshot);
    // `Start`, then the two remaining cancels. The harness measures every turn.
    for expected in [0, 1, 1] {
        assert_eq!(commands(&process.turn().unwrap()), expected);
    }
}

#[test]
fn a_place_the_guard_holds_is_closed_as_never_sent() {
    let mut process = Process::active();
    assert_eq!(commands(&process.quote(200, BUY_NOW)), 1);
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
    assert_eq!(process.dispatch(), Dispatched::Idle);
    assert_eq!(process.sent(), 0);

    // The check is replayed from the journal like any other input.
    let state = process.document();
    let process = process.restart(RestoreFrom::Genesis);
    assert_eq!(process.document(), state);
}

#[test]
fn an_eligible_place_is_sent_once_and_what_the_port_answers_never_refuses_it() {
    let unsent = Transport::NotSent(Code::VenueUnreachable);
    let unknown = Transport::Called(CommandOutcome::Unknown);
    for transport in [unsent, unknown] {
        let mut process = Process::active();
        process.quote(200, BUY_NOW);
        let Dispatched::Sent { record } = process.dispatch() else {
            panic!("eligible")
        };
        assert_eq!(process.sent(), 1);
        let result = SendResult {
            record,
            transport: transport.clone(),
        };
        process.runner.release_mut().port_mut().results.push_back(result);
        process.dispatch();
        process.drain();
        assert_eq!(process.status("a"), Some(Status::PendingNew), "{transport:?}");
        assert_eq!(process.reservations(), 1);
        assert_eq!(process.dispatch(), Dispatched::Idle);
        assert_eq!(process.sent(), 1);
    }
}

#[test]
fn a_command_left_by_an_earlier_process_is_never_sent_again_nor_refused() {
    let mut process = Process::active();
    process.quote(200, BUY_NOW);
    let mut process = process.restart(RestoreFrom::Genesis);
    // The Start turn hands the dispatcher what is owed.
    process.drain();
    assert!(matches!(process.dispatch(), Dispatched::Returned { .. }));
    process.drain();
    assert_eq!(process.status("a"), Some(Status::PendingNew));
    assert_eq!(process.sent(), 0);
}

#[test]
fn an_application_cannot_claim_that_a_command_was_not_sent() {
    let mut process = Process::active();
    let check = LifecycleInput::DeliveryCheck {
        record: journal::RecordSeq::FIRST,
        command_id: CommandId::new("node-a-1").unwrap(),
        client_order_id: ClientOrderId::new("a").unwrap(),
        code: Code::StaleClearance,
    };
    assert_eq!(process.runner.request(check), Err(RequestError::RunnersOwn));
}

/// A venue whose "not found" is final.
fn final_absence() -> Setup {
    Setup {
        final_absence: true,
        ..Setup::default()
    }
}

/// How a place that nothing reported as sent came to be given back.
#[derive(Debug, Clone, Copy)]
enum Lost {
    /// Committed, and the process ended before it was sent.
    Restart,
    /// The port answers that it did not send it.
    NotSent,
}

/// The venue's answer to the question about it.
#[derive(Debug, Clone, Copy)]
enum Answer {
    NotFound,
    Acknowledged,
}

/// A place given back to the node: its outcome is unknown and the venue is asked about it.
fn given_back(lost: Lost) -> (Process, CommandId) {
    let mut process = Process::activated(final_absence());
    process.quote(200, BUY_NOW);
    let released = match lost {
        Lost::Restart => {
            process = process.restart(RestoreFrom::Genesis);
            // The Start turn hands the dispatcher what is owed.
            process.drain();
            assert!(matches!(process.dispatch(), Dispatched::Returned { .. }));
            process.drain()
        }
        Lost::NotSent => {
            let Dispatched::Sent { record } = process.dispatch() else {
                panic!("eligible")
            };
            let transport = Transport::NotSent(Code::VenueUnreachable);
            let result = SendResult { record, transport };
            process.runner.release_mut().port_mut().results.push_back(result);
            process.dispatch();
            process.drain()
        }
    };
    let asked = released.iter().find_map(|output| match output {
        OutputData::Fact(Fact::VenueQuery(Query::Command {
            command_id,
            client_order_id,
            ..
        })) if client_order_id.as_str() == "a" => Some(*command_id),
        OutputData::Command(_) | OutputData::Fact(_) | OutputData::Notice(_) | OutputData::HoldRequest(_) => {
            None
        }
    });
    let command_id = asked.unwrap_or_else(|| panic!("{lost:?}: no question in {released:?}"));
    assert_eq!(commands(&released), 0);
    assert!(matches!(process.place_send("a"), Some(SendState::Unknown { .. })));
    assert_eq!(process.status("a"), Some(Status::PendingNew));
    assert_eq!(process.reservations(), 1);
    (process, command_id)
}

#[test]
fn a_place_given_back_is_unknown_until_the_venue_answers_and_then_start_up_can_be_released() {
    for lost in [Lost::Restart, Lost::NotSent] {
        for answer in [Answer::NotFound, Answer::Acknowledged] {
            let (mut process, command_id) = given_back(lost);
            let client_order_id = ClientOrderId::new("a").unwrap();
            let at = process.clock.0.get() + 10;
            let fact = match answer {
                Answer::NotFound => VenueFact::CommandNotFound {
                    scope: account(),
                    command_id,
                    client_order_id,
                    observed_at: ms(at),
                },
                Answer::Acknowledged => VenueFact::Order {
                    scope: account(),
                    client_order_id,
                    event: OrderEvent::Acknowledged,
                },
            };
            process.step(at, Input::Venue(fact));
            let (status, reserved, working) = match answer {
                Answer::NotFound => (Status::NeverSent, 0, None),
                Answer::Acknowledged => (Status::Working, 1, Some("a")),
            };
            assert_eq!(process.status("a"), Some(status), "{lost:?} {answer:?}");
            assert_eq!(process.reservations(), reserved, "{lost:?} {answer:?}");

            // A restart holds the node again, and what it recorded replays.
            let state = process.document();
            let mut process = process.restart(RestoreFrom::Genesis);
            assert_eq!(process.document(), state);
            process.drain();
            // The process ended before the give-back was settled, so it returns once more.
            assert!(matches!(process.dispatch(), Dispatched::Returned { .. }));
            process.drain();
            assert_eq!(process.dispatch(), Dispatched::Idle);
            assert_eq!(process.status("a"), Some(status), "{lost:?} {answer:?}");
            assert_eq!(process.sent(), 0);
            process.release_startup(working);
            assert!(
                !process.holds().contains(&HoldReason::Startup),
                "{lost:?} {answer:?}"
            );
        }
    }
}

#[test]
fn without_final_absence_a_command_given_back_stays_unknown_when_not_found() {
    let mut process = Process::active();
    process.quote(200, BUY_NOW);
    let mut process = process.restart(RestoreFrom::Genesis);
    process.drain();
    process.dispatch();
    process.drain();
    let fact = VenueFact::CommandNotFound {
        scope: account(),
        command_id: CommandId::new("node-a-1").unwrap(),
        client_order_id: ClientOrderId::new("a").unwrap(),
        observed_at: ms(process.clock.0.get() + 10),
    };
    process.step(process.clock.0.get() + 10, Input::Venue(fact));
    assert_eq!(process.status("a"), Some(Status::PendingNew));
    assert_eq!(process.reservations(), 1);
}

#[test]
fn an_operators_cancel_held_past_its_deadline_is_reported_and_the_order_still_works() {
    let mut process = Process::active();
    process.quote(200, BUY_NOW);
    assert!(matches!(process.dispatch(), Dispatched::Sent { .. }));
    let client_order_id = ClientOrderId::new("a").unwrap();
    let acknowledged = VenueFact::Order {
        scope: account(),
        client_order_id,
        event: OrderEvent::Acknowledged,
    };
    process.step(201, Input::Venue(acknowledged));
    let cancel = OperatorCommand::Cancel { client_order_id };
    assert_eq!(
        commands(&process.step(202, Process::operator(cancel, "cancel-1"))),
        1
    );

    process.clock.0.set(60_000);
    let Dispatched::Held { code, command_id, .. } = process.dispatch() else {
        panic!("past its deadline")
    };
    assert_eq!(code, Code::CommandExpired);
    let released = process.drain();
    let reported = released.iter().any(|output| {
        matches!(output, OutputData::Fact(Fact::Rejected(error))
            if error.code == code
                && error.correlation.command_id == Some(command_id)
                && error.correlation.client_order_id == Some(client_order_id))
    });
    assert!(reported, "{released:?}");
    assert_eq!(process.status("a"), Some(Status::Working));
    assert_eq!(process.sent(), 1);
}
