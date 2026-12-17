//! Test engines wired over the mailbox and the state banks.

#![allow(
    unreachable_pub,
    reason = "the test engines are written as separate crates would be"
)]
#![allow(clippy::unwrap_used, reason = "test helpers fail the test by panicking")]
#![allow(clippy::arithmetic_side_effects, reason = "small test counters")]

mod engines;
#[path = "engines/wiring.rs"]
mod wiring;

use cache::{Banks, State};
use clock::Timestamp;
use journal::{RecordSeq, TurnId};
use node::{
    Code, Correlation, Engine, Input, LifecycleInput, Mailbox, Message, NodeState, Output, OutputEnvelope,
    Reason, Restriction, Scope, Severity, StateConfig,
};
use timers::TimerId;
use wiring::Test;

fn config() -> StateConfig<Test> {
    StateConfig {
        timers: 4,
        calendars: [].into(),
        data: (),
        strategy: (),
        risk: (),
        controls: (),
        execution: (),
        portfolio: (),
    }
}

fn turn(seq: u64) -> TurnId {
    TurnId::new(RecordSeq::new(seq).unwrap()).unwrap()
}

/// Run the test chain for one input and return the command's quantity.
fn run(banks: &mut Banks<NodeState<Test>>, mailbox: &mut Mailbox<Test>) -> u32 {
    banks.reset();
    mailbox
        .begin(turn(1), Input::Lifecycle(LifecycleInput::Start))
        .unwrap();
    let mut command = 0;
    let mut expected_index = 0;
    while let Some(delivery) = mailbox.deliver() {
        assert_eq!((delivery.turn, delivery.index), (turn(1), expected_index));
        expected_index += 1;
        banks.with_working(|state| match delivery.message {
            Message::Input(_) => {
                engines::strategy::decide(state.strategy().0, &mut mailbox.strategy()).unwrap();
            }
            Message::Intent(intent) => {
                engines::risk::check(intent, state.risk().0, &mut mailbox.risk()).unwrap();
            }
            Message::Passed(order) => engines::controls::clear(order, &mut mailbox.controls()).unwrap(),
            Message::Cleared(order) => {
                engines::execution::place(order, state.execution().0, &mut mailbox.execution()).unwrap();
            }
            Message::Command(value) => command = value.quantity(),
            Message::Fact(_)
            | Message::Notice(_)
            | Message::StrategyRecord(_)
            | Message::HoldRequest(_)
            | Message::Timer(_) => {}
        });
    }
    command
}

#[test]
fn engines_are_composed_over_the_working_bank() {
    let mut banks = Banks::<NodeState<Test>>::try_new(&config()).unwrap();
    let mut mailbox = Mailbox::<Test>::new(8).unwrap();
    assert_eq!(run(&mut banks, &mut mailbox), 1);
    banks.read(|state| assert_eq!(state.get().views().strategy.get().0, 0));
    banks.commit();
    banks.read(|state| {
        let views = state.get().views();
        let seen = (
            views.strategy.get().0,
            views.risk.get().0,
            views.execution.get().0,
        );
        assert_eq!(seen, (1, 1, 1));
    });
    assert_eq!(run(&mut banks, &mut mailbox), 2);
}

#[test]
fn a_whole_chain_allocates_nothing_after_construction() {
    let mut banks = Banks::<NodeState<Test>>::try_new(&config()).unwrap();
    let mut mailbox = Mailbox::<Test>::new(8).unwrap();
    banks.with_working(|state| {
        let (now, later) = (Timestamp::from_unix_nanos(0), Timestamp::from_unix_nanos(1));
        for id in 0..4 {
            state
                .kernel()
                .get_mut()
                .timers
                .schedule(TimerId::new(id), later, now)
                .unwrap();
        }
    });
    banks.commit();
    let allocated = allocation_counter::measure(|| {
        for _ in 0..100 {
            run(&mut banks, &mut mailbox);
            banks.commit();
        }
    });
    assert_eq!(allocated.count_total, 0);
}

#[test]
fn every_partition_is_restored() {
    let mut committed = NodeState::<Test>::try_new(&config()).unwrap();
    let mut working = NodeState::<Test>::try_new(&config()).unwrap();
    committed.data().0.get_mut().0 = 1;
    committed.strategy().0.get_mut().0 = 2;
    committed.risk().0.get_mut().0 = 3;
    committed.controls().0.get_mut().0 = 4;
    committed.execution().0.get_mut().0 = 5;
    committed.portfolio().0.get_mut().0 = 6;
    committed.kernel().get_mut().position = RecordSeq::FIRST;
    working.copy_from(&committed);
    let views = working.views();
    let copied = [
        views.data.get().0,
        views.strategy.get().0,
        views.risk.get().0,
        views.controls.get().0,
        views.execution.get().0,
        views.portfolio.get().0,
    ];
    assert_eq!(copied, [1, 2, 3, 4, 5, 6]);
    assert_eq!(views.kernel.get().position, RecordSeq::FIRST);
}

#[test]
fn emitters_fix_their_source_and_report_a_full_turn() {
    let mut mailbox = Mailbox::<Test>::new(3).unwrap();
    mailbox
        .begin(turn(1), Input::Lifecycle(LifecycleInput::Stop))
        .unwrap();
    mailbox
        .portfolio()
        .request_hold(
            Scope::Node,
            Reason::Fault(Code::CapacityReached),
            Restriction::Halt,
        )
        .unwrap();
    mailbox
        .data()
        .notice(
            Severity::Warning,
            Code::StaleData,
            Scope::Node,
            Correlation::default(),
        )
        .unwrap();
    assert!(mailbox.strategy().intent(engines::strategy::Intent(1)).is_err());

    mailbox.deliver().unwrap();
    assert!(matches!(
        mailbox.deliver().unwrap().message,
        Message::HoldRequest(request) if request.source == Engine::Portfolio
    ));
    assert!(matches!(
        mailbox.deliver().unwrap().message,
        Message::Notice(notice) if notice.source == Engine::Data
    ));
    assert!(mailbox.deliver().is_none());
}

#[test]
fn an_output_sits_after_its_input_and_earlier_outputs() {
    let output = Output::<()>::Fact(node::Fact::Command {
        command_id: ids::CommandId::new("cmd-1").unwrap(),
        result: node::CommandResult::Released,
    });
    let envelope = OutputEnvelope::new(turn(7), 2, output);
    assert_eq!(envelope.seq().unwrap().get(), 10);
}

#[test]
fn codes_have_distinct_stable_names() {
    let names: std::collections::BTreeSet<_> = Code::ALL.iter().map(|code| code.wire_name()).collect();
    assert_eq!(names.len(), Code::ALL.len());
}

#[test]
#[cfg(target_pointer_width = "64")]
fn message_sizes_are_pinned() {
    use node::{Delivery, MAX_ENVELOPE_ALIGN, MAX_ENVELOPE_BYTES, ReceivedInput, TurnError};
    let sizes = [
        size_of::<Input>(),
        size_of::<ReceivedInput>(),
        size_of::<OutputEnvelope<engines::execution::Command>>(),
        size_of::<Delivery<Test>>(),
        size_of::<TurnError>(),
    ];
    assert_eq!(sizes, [408, 496, 456, 456, 212]);
    assert!(sizes.iter().all(|size| *size <= MAX_ENVELOPE_BYTES));
    assert!(align_of::<ReceivedInput>() <= MAX_ENVELOPE_ALIGN);
    assert!(align_of::<Delivery<Test>>() <= MAX_ENVELOPE_ALIGN);
}
