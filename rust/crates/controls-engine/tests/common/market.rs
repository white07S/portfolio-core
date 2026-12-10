//! The calendar and market data the barrier tests run against, shared with the crates that need
//! a cleared order. The test that includes this declares `common` and `data` at its root.

#![allow(
    dead_code,
    unreachable_pub,
    clippy::unwrap_used,
    reason = "shared by test files, each using some"
)]

use std::time::Duration;

use cache::{State, Write};
use clock::Timestamp;
use data_engine::{DataState, admit};
use ids::{ExecutionPhase, PhaseId, SessionId};
use market_data::SourceTag;
use timers::{Calendar, Listing, PhaseIntervals, SessionIntervals};

use crate::common::{account, instrument};
use crate::data;

pub const CONTINUOUS: PhaseId = PhaseId {
    session: SessionId::new(1),
    occurrence: 1,
    phase: ExecutionPhase::Continuous,
};
pub const AUCTION: PhaseId = PhaseId {
    session: SessionId::new(1),
    occurrence: 1,
    phase: ExecutionPhase::ClosingAuction,
};
pub const TTL: Duration = Duration::from_nanos(100);

pub fn ns(nanos: i64) -> Timestamp {
    Timestamp::from_unix_nanos(nanos)
}

/// The data tests' calendar, whose venue is `XTST`, with continuous entry until 50000 (cut-off
/// 40000) and an auction entry window [45000, 55000) with its cut-off at 49000.
pub fn calendar() -> Calendar {
    data::calendar()
        .with_phases(vec![
            PhaseIntervals {
                id: CONTINUOUS,
                execution: data::span(0, 50_000),
                entry: data::span(0, 50_000),
                cut_off: ns(40_000),
            },
            PhaseIntervals {
                id: AUCTION,
                execution: data::span(50_000, 60_000),
                entry: data::span(45_000, 55_000),
                cut_off: ns(49_000),
            },
        ])
        .unwrap()
}

/// Data with a current quote as of `event`.
pub fn quoted(event: i64) -> DataState {
    let mut state = DataState::try_new(&data::config()).unwrap();
    let mut sink = data::Sink(Vec::new());
    admit(
        Write::new(&mut state),
        SourceTag::new(1),
        ns(event),
        &data::quote(101, event, "10.00", "10.02"),
        &mut sink,
    )
    .unwrap();
    state
}

/// The test book trades at venue `V1`; the calendar lists `XTST`.
pub fn listed() -> Calendar {
    use ids::VenueId;
    let base = calendar();
    let listing = Listing {
        venue: VenueId::new(account().venue().as_str()).unwrap(),
        instrument: instrument("ACME"),
        session: SessionId::new(1),
    };
    let sessions = vec![SessionIntervals {
        id: SessionId::new(1),
        intervals: vec![data::span(0, 100_000)],
    }];
    Calendar::new(1, data::span(0, 400_000), sessions, vec![listing])
        .unwrap()
        .with_phases(base.phases().iter().map(timers::PhaseRecord::intervals).collect())
        .unwrap()
}

/// A calendar long enough for a command to live some milliseconds: entry for 10 s, cut-off at
/// 5 s.
pub fn milliseconds() -> Calendar {
    let all = || data::span(0, 20_000_000_000);
    let sessions = vec![SessionIntervals {
        id: SessionId::new(1),
        intervals: vec![all()],
    }];
    let listing = Listing {
        venue: account().venue(),
        instrument: instrument("ACME"),
        session: SessionId::new(1),
    };
    Calendar::new(1, all(), sessions, vec![listing])
        .unwrap()
        .with_phases(vec![PhaseIntervals {
            id: CONTINUOUS,
            execution: data::span(0, 10_000_000_000),
            entry: data::span(0, 10_000_000_000),
            cut_off: ns(5_000_000_000),
        }])
        .unwrap()
}
