//! Rollback and the fault reserve, over bounded partitions that book real fills.

#![allow(
    unreachable_pub,
    dead_code,
    reason = "the test engines are shared with other tests, as separate crates would be"
)]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers fail the test by panicking"
)]
#![allow(clippy::arithmetic_side_effects, reason = "small test counters")]
#![allow(
    clippy::result_large_err,
    reason = "the trait returns a fixed-size turn error"
)]

#[path = "engines/booking.rs"]
mod booking;
mod engines;

use booking::{Booker, FillsConfig, Test, error, execution, order, received};
use clock::Timestamp;
use journal::Disposition;
use node::{
    Code, CommandResult, Engine, Fact, HoldChange, HoldRequest, Node, Notice, Output, Reason, Restriction,
    Scope, Severity, SubscriptionError, Subscriptions, Tag, TradingState,
};
use orders::Execution;
use rust_decimal::Decimal;

fn node(ledger: usize, outputs: usize) -> Node<Test> {
    // One position and one lot: the book is full after one fill.
    booking::node(FillsConfig { ledger, lots: 1 }, outputs, 1, Vec::new())
}

/// What the committed state holds: data calls, ledger entries, filled quantity, positions,
/// and whether the node is held.
fn committed(node: &Node<Test>) -> (u32, usize, Decimal, usize, bool) {
    node.read(|state| {
        let views = state.get().views();
        let fills = views.execution.get();
        (
            views.data.get().0,
            fills.ledger.len(),
            fills.order.filled().to_decimal(),
            fills.book.positions().len(),
            views.controls.get().trading_state() == TradingState::Halted,
        )
    })
}

/// The three reserved outputs of a turn that failed with `code` on `execution`.
fn assert_faulted(outputs: &[node::OutputEnvelope<bool>], code: Code, execution: &Execution) {
    let cause = error(code, execution);
    let hold = HoldRequest {
        source: Engine::Kernel,
        scope: Scope::Node,
        reason: Reason::Fault(code),
        restriction: Restriction::Halt,
    };
    let [notice, request, change] = outputs else {
        panic!("{outputs:?}");
    };
    assert_eq!([notice.index(), request.index(), change.index()], [0, 1, 2]);
    assert!(matches!(
        notice.output(),
        Output::Notice(sent) if *sent == Notice {
            hold_reason: None,
            source: Engine::Kernel,
            severity: Severity::Critical,
            code,
            scope: cause.scope,
            correlation: cause.correlation,
        }
    ));
    assert!(matches!(request.output(), Output::HoldRequest(sent) if *sent == hold));
    assert!(matches!(
        change.output(),
        Output::Fact(Fact::Hold(sent)) if *sent == HoldChange {
            hold,
            placed: true,
            state: TradingState::Halted,
        }
    ));
}

#[test]
fn a_fill_the_book_cannot_take_rolls_the_whole_turn_back() {
    let mut node = node(2, 8);
    node.step(&received(execution("exec-1", "FIRST")), &mut Booker::default())
        .commit();
    let before = committed(&node);
    assert_eq!(before, (1, 1, Decimal::ONE, 1, false));

    // The book has no room for a second position.
    let second = execution("exec-2", "SECOND");
    let mut engines = Booker {
        order: Some(order("SECOND", 10)),
        ..Booker::default()
    };
    let candidate = node.step(&received(second.clone()), &mut engines);
    assert_eq!(candidate.disposition(), Disposition::NotApplied);
    assert_eq!(candidate.fault(), Some(error(Code::CapacityReached, &second)));
    assert_faulted(candidate.outputs(), Code::CapacityReached, &second);
    candidate.commit();
    assert_eq!(committed(&node), (1, 1, Decimal::ONE, 1, true));
}

#[test]
fn a_failure_after_booking_undoes_the_ledger_the_order_and_the_book() {
    let mut node = node(1, 8);
    let first = execution("exec-1", "FIRST");
    let mut failing = Booker {
        fail_after_booking: true,
        ..Booker::default()
    };
    let candidate = node.step(&received(first.clone()), &mut failing);
    // The staged command is gone with the other ordinary outputs.
    assert_faulted(candidate.outputs(), Code::ArithmeticOverflow, &first);
    candidate.commit();
    assert_eq!(committed(&node), (0, 0, Decimal::ZERO, 0, true));

    // The id was not recorded, so a later turn books it.
    let mut cancelling = Booker {
        cancel: true,
        ..Booker::default()
    };
    let candidate = node.step(&received(first), &mut cancelling);
    assert_eq!(candidate.disposition(), Disposition::Applied);
    assert_eq!(candidate.fault(), None);
    // Controls would permit both commands, but the node holds all but the cancel.
    let outputs: Vec<_> = candidate
        .outputs()
        .iter()
        .map(node::OutputEnvelope::output)
        .collect();
    assert!(matches!(
        outputs[..],
        [
            Output::Fact(Fact::Command {
                result: CommandResult::Refused(Code::ArithmeticOverflow),
                ..
            }),
            Output::Command(true),
        ]
    ));
    candidate.commit();
    assert_eq!(committed(&node), (1, 1, Decimal::ONE, 1, true));
}

#[test]
fn a_full_ledger_faults_again_into_the_same_hold_without_allocating() {
    // One output, fewer than the reserve.
    let mut node = node(1, 1);
    node.step(&received(execution("exec-1", "FIRST")), &mut Booker::default())
        .commit();
    let second = execution("exec-2", "FIRST");
    let input = received(second.clone());
    let allocated = allocation_counter::measure(|| {
        for _ in 0..100 {
            node.step(&input, &mut Booker::default()).commit();
        }
    });
    assert_eq!(allocated.count_total, 0);
    assert_faulted(
        node.step(&input, &mut Booker::default()).outputs(),
        Code::CapacityReached,
        &second,
    );
    assert_eq!(committed(&node), (1, 1, Decimal::ONE, 1, true));
}

fn reported(node: &Node<Test>) -> (Option<(Code, Timestamp)>, TradingState) {
    node.read(|state| {
        let views = state.get().views();
        let holds = views.controls.get();
        (holds.fault, holds.trading_state())
    })
}

#[test]
fn a_second_fault_updates_the_one_hold_that_controls_reports() {
    let mut node = node(1, 8);
    let first = execution("exec-1", "FIRST");
    let mut failing = Booker {
        fail_after_booking: true,
        ..Booker::default()
    };
    let candidate = node.step(&received(first.clone()), &mut failing);
    assert_faulted(candidate.outputs(), Code::ArithmeticOverflow, &first);
    candidate.commit();
    let at = Timestamp::from_unix_nanos(2);
    assert_eq!(
        reported(&node),
        (Some((Code::ArithmeticOverflow, at)), TradingState::Halted)
    );

    node.step(&received(first), &mut Booker::default()).commit();
    let second = execution("exec-2", "FIRST");
    let mut later = received(second.clone());
    later.now = Timestamp::from_unix_nanos(3);
    let allocated = allocation_counter::measure(|| node.step(&later, &mut Booker::default()).commit());
    assert_eq!(allocated.count_total, 0);
    assert_faulted(
        node.step(&later, &mut Booker::default()).outputs(),
        Code::CapacityReached,
        &second,
    );
    assert_eq!(
        reported(&node),
        (Some((Code::CapacityReached, later.now)), TradingState::Halted)
    );
}

#[test]
fn a_full_controls_partition_still_takes_the_fault_hold() {
    let mut node = node(2, 8);
    let mut requesting = Booker {
        request_hold: true,
        ..Booker::default()
    };
    node.step(&received(execution("exec-1", "FIRST")), &mut requesting)
        .commit();
    assert_eq!(reported(&node), (None, TradingState::ReduceOnly));

    // Controls has no room for a second ordinary hold.
    let candidate = node.step(&received(execution("exec-2", "FIRST")), &mut requesting);
    assert_eq!(candidate.disposition(), Disposition::NotApplied);
    candidate.commit();
    let at = Timestamp::from_unix_nanos(2);
    assert_eq!(
        reported(&node),
        (Some((Code::CapacityReached, at)), TradingState::Halted)
    );
}

#[test]
fn a_dropped_faulted_turn_leaves_no_hold() {
    let mut node = node(1, 8);
    let mut failing = Booker {
        fail_after_booking: true,
        ..Booker::default()
    };
    let _ = node.step(&received(execution("exec-1", "FIRST")), &mut failing);
    assert_eq!(committed(&node), (0, 0, Decimal::ZERO, 0, false));
}

#[test]
fn the_kernel_cannot_subscribe() {
    assert_eq!(
        Subscriptions::new().subscribe(Tag::VenueInput, Engine::Kernel),
        Err(SubscriptionError::UnknownEngine {
            engine: Engine::Kernel
        })
    );
}
