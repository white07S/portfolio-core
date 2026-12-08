#![expect(clippy::unwrap_used, reason = "a test helper may fail the test")]

use clock::Timestamp;
use ids::{InstrumentId, VenueId};
use timers::{Boundary, Calendar, CalendarError, Interval, Listing, SessionId, SessionIntervals, Status};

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
}
