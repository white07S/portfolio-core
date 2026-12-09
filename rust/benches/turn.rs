//! Whole turns through the node's booking test engines: applied, rolled back and the state copy
//! alone, all over the same committed state.
//!
//! Not part of the library: generics are compiled in the crate that calls them, so code added
//! there can change what is inlined into the library's workloads and move their counts.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::result_large_err,
    dead_code,
    unreachable_pub,
    reason = "test engines and fixtures that only checks and benchmarks run"
)]

#[path = "../crates/node/tests/engines/mod.rs"]
mod engines;

#[path = "../crates/node/tests/engines/booking.rs"]
mod booking;

use std::hint::black_box;

use booking::{Booker, FillsConfig, Test, execution, node, order, received, state_config};
use cache::State;
use clock::Timestamp;
use journal::Disposition;
use node::{Code, Input, Node, NodeState, ReceivedInput, Selection};
use timers::{Calendar, Interval};

/// The room for ledger entries and open lots, all but one taken, and the armed timers.
const SIZE: usize = 64;

/// A calendar with no sessions, covered until `end`.
fn calendar(end: i64) -> Calendar {
    let coverage = Interval {
        start: Timestamp::from_unix_nanos(0),
        end: Timestamp::from_unix_nanos(end),
    };
    Calendar::new(1, coverage, Vec::new(), Vec::new()).unwrap()
}

/// A node one fill short of full, and two banks of the same state for the copy alone.
pub struct Turns {
    node: Node<Test>,
    next: ReceivedInput,
    source: NodeState<Test>,
    target: NodeState<Test>,
}

impl Default for Turns {
    fn default() -> Self {
        Self::new()
    }
}

impl Turns {
    pub fn new() -> Self {
        let config = FillsConfig {
            ledger: SIZE,
            lots: SIZE,
        };
        // Each calendar arms one timer at the end of its coverage.
        let calendars = vec![calendar(1_000); SIZE];
        let mut node = node(config, 8, SIZE, calendars.clone());
        let config = state_config(config, SIZE, calendars);
        let mut source = NodeState::try_new(&config).unwrap();
        let target = NodeState::try_new(&config).unwrap();
        for index in 1..SIZE {
            let fill = execution(&format!("exec-{index}"), "FIRST");
            node.step(&received(fill.clone()), &mut Booker::default())
                .commit();
            let (mut fills, _) = source.execution();
            let booking::Fills { order, ledger, book } = fills.get_mut();
            let now = Timestamp::from_unix_nanos(2);
            let Ok(orders::Admission::New(new)) = ledger.admit(fill, now) else {
                panic!("a new execution");
            };
            new.apply(order, book).unwrap();
        }
        Self {
            node,
            next: received(execution("exec-next", "FIRST")),
            source,
            target,
        }
    }

    /// Book one fill and release its command. The candidate is dropped, so every call starts
    /// from the same state.
    pub fn applied(&mut self) -> Disposition {
        let candidate = self.node.step(black_box(&self.next), &mut Booker::default());
        let disposition = candidate.disposition();
        assert_eq!(disposition, Disposition::Applied);
        disposition
    }

    /// Fail after booking: roll everything back and take the fault path.
    pub fn failed(&mut self) -> Disposition {
        let mut engines = Booker {
            fail_after_booking: true,
            ..Booker::default()
        };
        let candidate = self.node.step(black_box(&self.next), &mut engines);
        let disposition = candidate.disposition();
        assert_eq!(disposition, Disposition::NotApplied);
        disposition
    }

    /// The bank reset that every turn starts with, once.
    pub fn copy_state(&mut self) {
        self.target.copy_from(black_box(&self.source));
    }
}

/// One way for a turn to fail, ready to be stepped again and again.
pub struct Failure {
    node: Node<Test>,
    input: ReceivedInput,
    engines: Booker,
}

impl Failure {
    /// A full book, a full ledger, a full output list, a full controls partition and a failed
    /// timer turn.
    pub fn all() -> [Self; 5] {
        let failure = |ledger, lots, outputs, engines: Booker, instrument| {
            let mut node = node(FillsConfig { ledger, lots }, outputs, 1, Vec::new());
            // One committed fill, with the same hold request as the failing turn.
            let mut first = Booker {
                request_hold: engines.request_hold,
                ..Booker::default()
            };
            node.step(&received(execution("exec-1", "FIRST")), &mut first)
                .commit();
            Self {
                node,
                input: received(execution("exec-2", instrument)),
                engines,
            }
        };
        let second_instrument = Booker {
            order: Some(order("SECOND", 10)),
            ..Booker::default()
        };
        let cancelling = Booker {
            cancel: true,
            ..Booker::default()
        };
        let holding = Booker {
            request_hold: true,
            ..Booker::default()
        };
        [
            failure(2, 1, 8, second_instrument, "SECOND"),
            failure(1, 2, 8, Booker::default(), "FIRST"),
            // The command and the cancel are one output too many.
            failure(2, 2, 1, cancelling, "FIRST"),
            failure(2, 2, 8, holding, "FIRST"),
            Self::timer(),
        ]
    }

    /// The end of a calendar's coverage asks for a hold that controls has no room for, so the
    /// timer's turn fails and the fault path suspends it.
    fn timer() -> Self {
        let config = FillsConfig { ledger: 1, lots: 1 };
        let mut node = node(config, 8, 1, vec![calendar(1)]);
        let mut holding = Booker {
            request_hold: true,
            ..Booker::default()
        };
        node.step(&received(execution("exec-1", "FIRST")), &mut holding)
            .commit();
        let Selection::Timer(fired) = node.select(Timestamp::from_unix_nanos(2), false) else {
            panic!("the coverage timer is due");
        };
        let mut input = received(execution("exec-2", "FIRST"));
        input.input = Input::Timer(fired);
        Self {
            node,
            input,
            engines: Booker::default(),
        }
    }

    /// Step the failing input without installing the turn.
    pub fn step(&mut self) {
        let candidate = self.node.step(&self.input, &mut self.engines);
        let code = candidate.fault().map(|fault| fault.code);
        assert_eq!(code, Some(Code::CapacityReached));
    }

    /// Install the failed turn: a suspended timer is then no longer selected.
    pub fn check(mut self) {
        self.step();
        self.node.step(&self.input, &mut self.engines).commit();
        assert_eq!(self.node.select(self.input.now, false), Selection::Idle);
    }
}
