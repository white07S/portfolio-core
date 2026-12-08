use clock::Timestamp;
use ids::{InstrumentId, VenueId};

use crate::bars::{BarIntervals, BarSchedule, BarScheduleId};

/// The caller's name for a session stream, such as a venue's regular or evening trading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(u64);

impl SessionId {
    #[must_use]
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// The half-open UTC interval `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interval {
    pub start: Timestamp,
    pub end: Timestamp,
}

impl Interval {
    pub(crate) fn is_empty(self) -> bool {
        self.start >= self.end
    }

    pub(crate) fn contains(self, at: Timestamp) -> bool {
        self.start <= at && at < self.end
    }
}

/// The open intervals of one session stream, as supplied to [`Calendar::new`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionIntervals {
    pub id: SessionId,
    pub intervals: Vec<Interval>,
}

/// An instrument at a venue, and the session stream it trades in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Listing {
    pub venue: VenueId,
    pub instrument: InstrumentId,
    pub session: SessionId,
}

impl Listing {
    fn key(&self) -> (VenueId, InstrumentId) {
        (self.venue, self.instrument)
    }
}

/// Whether a session stream is open at some time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Open,
    Closed,
    /// The time is outside the calendar's coverage: neither open nor closed.
    Unknown,
}

/// The next time at which an interval starts or ends, or the coverage does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Boundary {
    pub at: Timestamp,
    /// The status from `at` on. It equals the one before where one interval ends as the next
    /// starts.
    pub status: Status,
}

/// Why a calendar was refused. `index` counts a session's intervals, or a schedule's bars, from
/// zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CalendarError {
    #[error("the coverage must end after it starts")]
    EmptyCoverage,
    #[error("session {} is given twice", session.get())]
    DuplicateSession { session: SessionId },
    #[error("interval {index} of session {} must end after it starts", session.get())]
    EmptyInterval { session: SessionId, index: usize },
    #[error("interval {index} of session {} is not within the coverage", session.get())]
    OutsideCoverage { session: SessionId, index: usize },
    /// The interval overlaps the one before it, or starts earlier.
    #[error("interval {index} of session {} starts before the previous one ends", session.get())]
    Unordered { session: SessionId, index: usize },
    #[error("instrument {instrument} at venue {venue} is listed twice")]
    DuplicateListing {
        venue: VenueId,
        instrument: InstrumentId,
    },
    /// A listing or a bar schedule names it.
    #[error("session {} is named but not given", session.get())]
    UnknownSession { session: SessionId },
    #[error("bar schedule {} is given twice", schedule.get())]
    DuplicateBarSchedule { schedule: BarScheduleId },
    #[error("bar {index} of bar schedule {} must close after it opens", schedule.get())]
    EmptyBar { schedule: BarScheduleId, index: usize },
    /// The bar overlaps the one before it, or opens earlier.
    #[error("bar {index} of bar schedule {} opens before the previous one closes", schedule.get())]
    UnorderedBar { schedule: BarScheduleId, index: usize },
    #[error("bar {index} of bar schedule {} does not open and close in session time", schedule.get())]
    BarOutsideSession { schedule: BarScheduleId, index: usize },
}

/// One session stream of a [`Calendar`]. Lookups take logarithmic time and do not allocate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    id: SessionId,
    coverage: Interval,
    intervals: Box<[Interval]>,
}

impl Schedule {
    fn new(session: SessionIntervals, coverage: Interval) -> Result<Self, CalendarError> {
        let SessionIntervals { id, intervals } = session;
        let mut previous_end = coverage.start;
        for (index, interval) in intervals.iter().enumerate() {
            let session = id;
            if interval.is_empty() {
                return Err(CalendarError::EmptyInterval { session, index });
            }
            if interval.start < coverage.start || interval.end > coverage.end {
                return Err(CalendarError::OutsideCoverage { session, index });
            }
            if interval.start < previous_end {
                return Err(CalendarError::Unordered { session, index });
            }
            previous_end = interval.end;
        }
        Ok(Self {
            id,
            coverage,
            intervals: intervals.into_boxed_slice(),
        })
    }

    #[must_use]
    pub fn id(&self) -> SessionId {
        self.id
    }

    /// The open intervals, in time order.
    #[must_use]
    pub fn intervals(&self) -> &[Interval] {
        &self.intervals
    }

    #[must_use]
    pub fn status(&self, at: Timestamp) -> Status {
        if !self.coverage.contains(at) {
            Status::Unknown
        } else if self.current_or_next(at).is_some_and(|i| i.contains(at)) {
            Status::Open
        } else {
            Status::Closed
        }
    }

    /// The first boundary later than `after`; `None` from the end of the coverage on.
    #[must_use]
    pub fn next_boundary(&self, after: Timestamp) -> Option<Boundary> {
        if after >= self.coverage.end {
            return None;
        }
        let at = if after < self.coverage.start {
            self.coverage.start
        } else {
            match self.current_or_next(after) {
                Some(next) if next.start > after => next.start,
                Some(current) => current.end,
                None => self.coverage.end,
            }
        };
        Some(Boundary {
            at,
            status: self.status(at),
        })
    }

    /// Whether the session is open from `span.start` and up to `span.end`. It may close in between.
    pub(crate) fn is_open_at_ends(&self, span: Interval) -> bool {
        let closing = self.intervals.partition_point(|i| i.end < span.end);
        self.status(span.start) == Status::Open
            && self.intervals.get(closing).is_some_and(|i| i.start < span.end)
    }

    /// The first interval that ends after `at`.
    fn current_or_next(&self, at: Timestamp) -> Option<Interval> {
        let index = self.intervals.partition_point(|i| i.end <= at);
        self.intervals.get(index).copied()
    }
}

/// A validated, immutable trading calendar; see the crate documentation for its rules.
/// Construction may allocate; lookups do not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Calendar {
    version: u64,
    coverage: Interval,
    schedules: Box<[Schedule]>,
    listings: Box<[Listing]>,
    bar_schedules: Box<[BarSchedule]>,
}

impl Calendar {
    /// Check and take the sessions and listings. Each session's intervals must already be in
    /// time order; the sessions and listings themselves may be given in any order.
    pub fn new(
        version: u64,
        coverage: Interval,
        mut sessions: Vec<SessionIntervals>,
        mut listings: Vec<Listing>,
    ) -> Result<Self, CalendarError> {
        if coverage.is_empty() {
            return Err(CalendarError::EmptyCoverage);
        }
        sessions.sort_by_key(|session| session.id);
        for pair in sessions.windows(2) {
            if let [left, right] = pair
                && left.id == right.id
            {
                return Err(CalendarError::DuplicateSession { session: left.id });
            }
        }
        let schedules = sessions
            .into_iter()
            .map(|session| Schedule::new(session, coverage))
            .collect::<Result<Box<[_]>, _>>()?;

        listings.sort_by_key(Listing::key);
        for pair in listings.windows(2) {
            if let [left, right] = pair
                && left.key() == right.key()
            {
                return Err(CalendarError::DuplicateListing {
                    venue: left.venue,
                    instrument: left.instrument,
                });
            }
        }
        let calendar = Self {
            version,
            coverage,
            schedules,
            listings: listings.into_boxed_slice(),
            bar_schedules: Box::default(),
        };
        for listing in &calendar.listings {
            if calendar.schedule(listing.session).is_none() {
                return Err(CalendarError::UnknownSession {
                    session: listing.session,
                });
            }
        }
        Ok(calendar)
    }

    /// Check and take the expected bars, in place of any the calendar has. Each schedule's bars
    /// must already be in time order, without overlap, and open and close in its session's open
    /// time; the schedules themselves may be given in any order.
    pub fn with_bars(mut self, mut bars: Vec<BarIntervals>) -> Result<Self, CalendarError> {
        bars.sort_by_key(|bars| bars.id);
        for pair in bars.windows(2) {
            if let [left, right] = pair
                && left.id == right.id
            {
                return Err(CalendarError::DuplicateBarSchedule { schedule: left.id });
            }
        }
        self.bar_schedules = bars
            .into_iter()
            .map(|bars| {
                let session = self.schedule(bars.session).ok_or(CalendarError::UnknownSession {
                    session: bars.session,
                })?;
                BarSchedule::new(bars, session, self.coverage)
            })
            .collect::<Result<_, _>>()?;
        Ok(self)
    }

    /// The supplier's version of this data, to record with it.
    #[must_use]
    pub fn version(&self) -> u64 {
        self.version
    }

    /// The only range the calendar knows anything about.
    #[must_use]
    pub fn coverage(&self) -> Interval {
        self.coverage
    }

    /// Every session stream, ordered by id.
    #[must_use]
    pub fn schedules(&self) -> &[Schedule] {
        &self.schedules
    }

    /// Every listing, ordered by venue and instrument.
    #[must_use]
    pub fn listings(&self) -> &[Listing] {
        &self.listings
    }

    #[must_use]
    pub fn schedule(&self, session: SessionId) -> Option<&Schedule> {
        let index = self.schedules.binary_search_by_key(&session, Schedule::id).ok()?;
        self.schedules.get(index)
    }

    /// Every expected-bar schedule, ordered by id.
    #[must_use]
    pub fn bar_schedules(&self) -> &[BarSchedule] {
        &self.bar_schedules
    }

    #[must_use]
    pub fn bar_schedule(&self, id: BarScheduleId) -> Option<&BarSchedule> {
        let index = self
            .bar_schedules
            .binary_search_by_key(&id, BarSchedule::id)
            .ok()?;
        self.bar_schedules.get(index)
    }

    /// The session stream of an instrument at a venue; `None` if it is not listed.
    #[must_use]
    pub fn schedule_for(&self, venue: &VenueId, instrument: &InstrumentId) -> Option<&Schedule> {
        let index = self
            .listings
            .binary_search_by_key(&(*venue, *instrument), Listing::key)
            .ok()?;
        self.schedule(self.listings.get(index)?.session)
    }
}
