#![expect(clippy::unwrap_used, reason = "a test helper may fail the test")]

use clock::Timestamp;
use ids::{InstrumentId, VenueId};
use std::time::Duration;

use timers::{
    BarIntervals, BarScheduleId, Boundary, Calendar, CalendarError, ExecutionPhase, Interval, Listing,
    PhaseId, PhaseIntervals, SessionId, SessionIntervals, Status,
};

fn at(nanos: i64) -> Timestamp {
    Timestamp::from_unix_nanos(nanos)
}

fn span(start: i64, end: i64) -> Interval {
    Interval {
        start: at(start),
        end: at(end),
    }
}

fn session(id: u64, intervals: &[(i64, i64)]) -> SessionIntervals {
    SessionIntervals {
        id: SessionId::new(id),
        intervals: intervals.iter().map(|&(s, e)| span(s, e)).collect(),
    }
}

fn listing(venue: &str, instrument: &str, session: u64) -> Listing {
    Listing {
        venue: VenueId::new(venue).unwrap(),
        instrument: InstrumentId::new(instrument).unwrap(),
        session: SessionId::new(session),
    }
}

fn build(sessions: Vec<SessionIntervals>, listings: Vec<Listing>) -> Result<Calendar, CalendarError> {
    Calendar::new(7, span(0, 100), sessions, listings)
}

#[test]
fn intervals_are_half_open_with_closed_gaps_and_unknown_outside_coverage() {
    let calendar = build(vec![session(1, &[(10, 20), (30, 40), (40, 50)])], vec![]).unwrap();
    let schedule = calendar.schedule(SessionId::new(1)).unwrap();
    for (time, status) in [
        (i64::MIN, Status::Unknown),
        (-1, Status::Unknown),
        (0, Status::Closed),
        (9, Status::Closed),
        (10, Status::Open),
        (19, Status::Open),
        (20, Status::Closed),
        (29, Status::Closed),
        (30, Status::Open),
        (40, Status::Open),
        (49, Status::Open),
        (50, Status::Closed),
        (99, Status::Closed),
        (100, Status::Unknown),
        (i64::MAX, Status::Unknown),
    ] {
        assert_eq!(schedule.status(at(time)), status, "at {time}");
    }
}

#[test]
fn next_boundary_is_strictly_later_and_ends_with_the_coverage() {
    let calendar = build(vec![session(1, &[(10, 20), (30, 40), (40, 50)])], vec![]).unwrap();
    let schedule = calendar.schedule(SessionId::new(1)).unwrap();
    for (after, next, status) in [
        (i64::MIN, 0, Status::Closed),
        (-1, 0, Status::Closed),
        (0, 10, Status::Open),
        (10, 20, Status::Closed),
        (19, 20, Status::Closed),
        (20, 30, Status::Open),
        (30, 40, Status::Open),
        (40, 50, Status::Closed),
        (50, 100, Status::Unknown),
        (99, 100, Status::Unknown),
    ] {
        let boundary = Boundary { at: at(next), status };
        assert_eq!(schedule.next_boundary(at(after)), Some(boundary), "after {after}");
    }
    assert_eq!(schedule.next_boundary(at(100)), None);
    assert_eq!(schedule.next_boundary(at(i64::MAX)), None);
}

#[test]
fn intervals_may_fill_the_coverage_or_be_absent() {
    let calendar = build(vec![session(2, &[]), session(1, &[(0, 100)])], vec![]).unwrap();
    let [full, none] = calendar.schedules() else {
        panic!("two schedules");
    };
    assert_eq!(full.id(), SessionId::new(1));
    assert_eq!(full.status(at(0)), Status::Open);
    assert_eq!(
        full.next_boundary(at(-1)),
        Some(Boundary {
            at: at(0),
            status: Status::Open
        })
    );
    assert_eq!(
        full.next_boundary(at(0)),
        Some(Boundary {
            at: at(100),
            status: Status::Unknown
        })
    );
    assert_eq!(none.status(at(50)), Status::Closed);
    assert_eq!(
        none.next_boundary(at(0)),
        Some(Boundary {
            at: at(100),
            status: Status::Unknown
        })
    );
}

#[test]
fn invalid_intervals_and_coverage_are_refused() {
    for coverage in [span(5, 5), span(6, 5)] {
        assert_eq!(
            Calendar::new(1, coverage, vec![], vec![]),
            Err(CalendarError::EmptyCoverage)
        );
    }
    let id = SessionId::new(1);
    let refused = |intervals: &[(i64, i64)]| build(vec![session(1, intervals)], vec![]).unwrap_err();
    for empty in [(10, 10), (11, 10)] {
        assert_eq!(
            refused(&[empty]),
            CalendarError::EmptyInterval {
                session: id,
                index: 0
            }
        );
    }
    for outside in [(-1, 5), (95, 101), (100, 110)] {
        assert_eq!(
            refused(&[outside]),
            CalendarError::OutsideCoverage {
                session: id,
                index: 0
            }
        );
    }
    for second in [(19, 30), (10, 20), (1, 5)] {
        assert_eq!(
            refused(&[(10, 20), second]),
            CalendarError::Unordered {
                session: id,
                index: 1
            }
        );
    }
    assert_eq!(
        build(vec![session(1, &[]), session(1, &[])], vec![]),
        Err(CalendarError::DuplicateSession { session: id })
    );
}

#[test]
fn listings_pick_a_session_stream_which_may_overlap_another() {
    let venue = VenueId::new("XEXA").unwrap();
    let calendar = build(
        vec![session(1, &[(10, 20)]), session(2, &[(15, 25)])],
        vec![
            listing("XEXB", "AAA", 1),
            listing("XEXA", "BBB", 2),
            listing("XEXA", "AAA", 1),
        ],
    )
    .unwrap();
    for (instrument, id) in [("AAA", 1), ("BBB", 2)] {
        let instrument = InstrumentId::new(instrument).unwrap();
        let schedule = calendar.schedule_for(&venue, &instrument).unwrap();
        assert_eq!(schedule.id(), SessionId::new(id));
    }
    let unlisted = InstrumentId::new("CCC").unwrap();
    assert_eq!(calendar.schedule_for(&venue, &unlisted), None);
    assert_eq!(calendar.schedule(SessionId::new(3)), None);
    assert_eq!(calendar.version(), 7);
    assert_eq!(calendar.coverage(), span(0, 100));
    assert_eq!(calendar.listings().first(), Some(&listing("XEXA", "AAA", 1)));
}

#[test]
fn invalid_listings_are_refused() {
    let first = listing("XEXA", "AAA", 1);
    assert_eq!(
        build(
            vec![session(1, &[]), session(2, &[])],
            vec![first, listing("XEXA", "AAA", 2)]
        ),
        Err(CalendarError::DuplicateListing {
            venue: first.venue,
            instrument: first.instrument,
        })
    );
    assert_eq!(
        build(vec![], vec![first]),
        Err(CalendarError::UnknownSession {
            session: first.session
        })
    );
}

#[test]
fn lookup_values_have_fixed_sizes() {
    assert_eq!(size_of::<SessionId>(), 8);
    assert_eq!(size_of::<Interval>(), 16);
    assert_eq!(size_of::<Status>(), 1);
    assert_eq!(size_of::<Boundary>(), 16);
    assert_eq!(size_of::<BarScheduleId>(), 8);
    assert_eq!(size_of::<Option<Interval>>(), 24);
}

fn bars(id: u64, session: u64, intervals: &[(i64, i64)]) -> BarIntervals {
    BarIntervals {
        id: BarScheduleId::new(id),
        session: SessionId::new(session),
        intervals: intervals.iter().map(|&(s, e)| span(s, e)).collect(),
    }
}

/// A day with a break, a holiday from 40 to 60, and a short day.
fn trading_days() -> Calendar {
    build(vec![session(1, &[(10, 20), (25, 35), (60, 70)])], vec![]).unwrap()
}

#[test]
fn previous_and_next_bars_skip_holidays_and_follow_short_sessions() {
    let calendar = trading_days()
        .with_bars(vec![bars(1, 1, &[(10, 35), (60, 70)])])
        .unwrap();
    let daily = calendar.bar_schedule(BarScheduleId::new(1)).unwrap();
    let (first, short) = (Some(span(10, 35)), Some(span(60, 70)));
    for (time, previous, next) in [
        (-1, None, None),
        (0, None, first),
        (34, None, first),
        (35, first, short),
        (50, first, short),
        (69, first, short),
        (70, short, None),
        (99, short, None),
        (100, None, None),
    ] {
        assert_eq!(daily.previous_bar(at(time)), previous, "at {time}");
        assert_eq!(daily.next_bar(at(time)), next, "after {time}");
    }
}

#[test]
fn a_bar_is_due_from_its_close_plus_grace_within_the_coverage() {
    let calendar = trading_days()
        .with_bars(vec![bars(1, 1, &[(10, 20), (25, 35), (60, 70)])])
        .unwrap();
    let schedule = calendar.bar_schedule(BarScheduleId::new(1)).unwrap();
    let (a, b, c) = (Some(span(10, 20)), Some(span(25, 35)), Some(span(60, 70)));
    let grace = Duration::from_nanos(5);
    for (now, last, next) in [
        (-1, None, None),
        (20, None, a),
        (24, None, a),
        (25, a, b),
        (39, a, b),
        (40, b, c),
        // The holiday and the next session's open make nothing due.
        (74, b, c),
        (75, c, None),
        (100, None, None),
    ] {
        assert_eq!(schedule.last_due(at(now), grace), last, "at {now}");
        assert_eq!(schedule.next_due(at(now), grace), next, "at {now}");
    }
    assert_eq!(schedule.last_due(at(20), Duration::ZERO), a);
    // A deadline past the coverage, or past the timestamp range, is never reached inside it.
    for grace in [Duration::from_nanos(90), Duration::MAX] {
        assert_eq!(schedule.last_due(at(99), grace), None);
        assert_eq!(schedule.next_due(at(99), grace), a);
    }
}

#[test]
fn bars_must_be_ordered_and_open_and_close_in_session_time() {
    let schedule = BarScheduleId::new(1);
    let refused =
        |intervals: &[(i64, i64)]| trading_days().with_bars(vec![bars(1, 1, intervals)]).unwrap_err();
    for empty in [(12, 12), (13, 12)] {
        assert_eq!(refused(&[empty]), CalendarError::EmptyBar { schedule, index: 0 });
    }
    for second in [(14, 18), (10, 15), (1, 5)] {
        assert_eq!(
            refused(&[(10, 15), second]),
            CalendarError::UnorderedBar { schedule, index: 1 }
        );
    }
    for outside in [
        (9, 15),
        (20, 30),
        (15, 21),
        (15, 25),
        // On the holiday, and past the short day's close.
        (45, 50),
        (65, 75),
        (-5, 15),
        (65, 101),
    ] {
        assert_eq!(
            refused(&[outside]),
            CalendarError::BarOutsideSession { schedule, index: 0 },
            "{outside:?}"
        );
    }
}

#[test]
fn bar_schedules_are_unique_name_a_session_and_rebuild_the_calendar() {
    let given = || vec![bars(2, 1, &[]), bars(1, 1, &[(10, 20), (25, 35)])];
    let calendar = trading_days().with_bars(given()).unwrap();
    let rebuilt = calendar
        .bar_schedules()
        .iter()
        .map(|schedule| BarIntervals {
            id: schedule.id(),
            session: schedule.session(),
            intervals: schedule.intervals().to_vec(),
        })
        .collect();
    assert_eq!(trading_days().with_bars(rebuilt), Ok(calendar.clone()));
    assert_ne!(calendar, trading_days());
    assert_eq!(calendar.bar_schedule(BarScheduleId::new(3)), None);
    let empty = calendar.bar_schedule(BarScheduleId::new(2)).unwrap();
    assert_eq!(empty.next_bar(at(0)), None);

    assert_eq!(
        trading_days().with_bars(vec![bars(1, 1, &[]), bars(1, 1, &[])]),
        Err(CalendarError::DuplicateBarSchedule {
            schedule: BarScheduleId::new(1)
        })
    );
    assert_eq!(
        trading_days().with_bars(vec![bars(1, 2, &[])]),
        Err(CalendarError::UnknownSession {
            session: SessionId::new(2)
        })
    );
}

fn phase(occurrence: u64, phase: ExecutionPhase) -> PhaseId {
    PhaseId {
        session: SessionId::new(1),
        occurrence,
        phase,
    }
}

fn phase_intervals(id: PhaseId, execution: (i64, i64), entry: (i64, i64), cut_off: i64) -> PhaseIntervals {
    PhaseIntervals {
        id,
        execution: span(execution.0, execution.1),
        entry: span(entry.0, entry.1),
        cut_off: at(cut_off),
    }
}

/// Two days, each with continuous trading and then a closing auction.
fn two_days() -> Vec<PhaseIntervals> {
    use ExecutionPhase::{ClosingAuction, Continuous};
    vec![
        phase_intervals(phase(2, ClosingAuction), (80, 85), (75, 80), 78),
        phase_intervals(phase(1, Continuous), (10, 30), (5, 30), 30),
        phase_intervals(phase(1, ClosingAuction), (35, 40), (30, 35), 33),
        phase_intervals(phase(2, Continuous), (50, 75), (45, 75), 75),
    ]
}

fn phase_calendar() -> Calendar {
    build(
        vec![session(1, &[(10, 30), (50, 75)]), session(2, &[])],
        vec![listing("XEXA", "AAA", 1), listing("XEXA", "BBB", 2)],
    )
    .unwrap()
}

#[test]
fn entry_closes_at_the_cut_off_while_the_phase_still_executes() {
    let calendar = phase_calendar().with_phases(two_days()).unwrap();
    let auction = calendar.phase(phase(1, ExecutionPhase::ClosingAuction)).unwrap();
    for (now, entry, execution) in [
        (29, false, false),
        (30, true, false),
        (32, true, false),
        (33, false, false),
        (34, false, false),
        (35, false, true),
        (39, false, true),
        (40, false, false),
    ] {
        assert_eq!(auction.admits_entry(at(now)), entry, "entry at {now}");
        assert_eq!(auction.executes_at(at(now)), execution, "execution at {now}");
    }
    // A cut-off at the entry end: the end itself is excluded.
    let continuous = calendar.phase(phase(1, ExecutionPhase::Continuous)).unwrap();
    assert!(continuous.admits_entry(at(5)));
    assert!(continuous.admits_entry(at(29)));
    assert!(!continuous.admits_entry(at(30)));
}

#[test]
fn continuous_trading_does_not_execute_while_its_session_is_closed() {
    let id = phase(1, ExecutionPhase::Continuous);
    let calendar = build(
        vec![session(1, &[(10, 20), (30, 40), (40, 50), (60, 70)])],
        vec![],
    )
    .unwrap()
    .with_phases(vec![phase_intervals(id, (10, 70), (5, 70), 70)])
    .unwrap();
    let continuous = calendar.phase(id).unwrap();
    for (now, execution) in [
        (9, false),
        (10, true),
        (19, true),
        (20, false),
        (29, false),
        (30, true),
        (40, true),
        (50, false),
        (59, false),
        (60, true),
        (69, true),
        (70, false),
    ] {
        assert_eq!(continuous.executes_at(at(now)), execution, "execution at {now}");
    }
    // Entry is the venue's own interval: a break does not close it.
    assert!(continuous.admits_entry(at(25)));
}

#[test]
fn no_other_phase_occurrence_or_stream_stands_in() {
    let mut given = two_days();
    given.retain(|p| p.id != phase(2, ExecutionPhase::ClosingAuction));
    let calendar = phase_calendar().with_phases(given).unwrap();
    let venue = VenueId::new("XEXA").unwrap();
    let listed = InstrumentId::new("AAA").unwrap();
    let elsewhere = InstrumentId::new("BBB").unwrap();
    let first = phase(1, ExecutionPhase::ClosingAuction);
    assert_eq!(calendar.phase_for(&venue, &listed, first), calendar.phase(first));
    assert!(calendar.phase(first).is_some());
    assert_eq!(calendar.phase_for(&venue, &elsewhere, first), None);
    assert_eq!(calendar.phase(phase(2, ExecutionPhase::ClosingAuction)), None);
    assert_eq!(calendar.phase(phase(3, ExecutionPhase::Continuous)), None);
    assert_eq!(phase_calendar().phase(first), None);
}

#[test]
fn phases_rebuild_the_calendar() {
    let calendar = phase_calendar().with_phases(two_days()).unwrap();
    let recorded = calendar.phases().iter().map(|p| p.intervals()).collect();
    assert_eq!(phase_calendar().with_phases(recorded), Ok(calendar.clone()));
    assert_ne!(calendar, phase_calendar());
}

#[test]
fn phases_are_refused_at_each_boundary() {
    use ExecutionPhase::{ClosingAuction, Continuous};
    let id = phase(1, ClosingAuction);
    let refused = |given: &[PhaseIntervals]| phase_calendar().with_phases(given.to_vec()).unwrap_err();
    let one = |execution, entry, cut_off| refused(&[phase_intervals(id, execution, entry, cut_off)]);
    assert_eq!(
        one((35, 35), (30, 35), 33),
        CalendarError::EmptyPhaseInterval { id }
    );
    assert_eq!(
        one((35, 40), (30, 30), 30),
        CalendarError::EmptyPhaseInterval { id }
    );
    assert_eq!(
        one((35, 101), (30, 35), 33),
        CalendarError::PhaseOutsideCoverage { id }
    );
    assert_eq!(
        one((35, 40), (-1, 35), 33),
        CalendarError::PhaseOutsideCoverage { id }
    );
    assert_eq!(
        one((35, 40), (36, 39), 37),
        CalendarError::EntryAfterExecution { id }
    );
    assert_eq!(
        one((35, 40), (30, 41), 33),
        CalendarError::EntryAfterExecution { id }
    );
    assert_eq!(
        one((35, 40), (30, 35), 30),
        CalendarError::CutOffOutsideEntry { id }
    );
    assert_eq!(
        one((35, 40), (30, 35), 36),
        CalendarError::CutOffOutsideEntry { id }
    );

    let good = phase_intervals(id, (35, 40), (30, 35), 33);
    assert_eq!(refused(&[good, good]), CalendarError::DuplicatePhase { id });
    let next = phase(2, ClosingAuction);
    let overlapping = phase_intervals(next, (39, 45), (30, 39), 33);
    assert_eq!(
        refused(&[overlapping, good]),
        CalendarError::UnorderedPhase { id: next }
    );

    let continuous = phase(1, Continuous);
    assert_eq!(
        refused(&[phase_intervals(continuous, (35, 40), (30, 35), 33)]),
        CalendarError::ContinuousOutsideSession { id: continuous }
    );
    let session = SessionId::new(9);
    let unknown = PhaseId { session, ..id };
    assert_eq!(
        refused(&[phase_intervals(unknown, (35, 40), (30, 35), 33)]),
        CalendarError::UnknownSession { session }
    );
}
