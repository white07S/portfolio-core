use std::sync::Arc;

use clock::Timestamp;
use ids::{InstrumentId, PhaseId, SessionId, VenueId};

use crate::bars::{BarIntervals, BarSchedule, BarScheduleId};
use crate::phases::{PhaseIntervals, PhaseRecord};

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
    /// A listing, a bar schedule or a phase names it.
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
    #[error("{} is given twice", Described(*id))]
    DuplicatePhase { id: PhaseId },
    #[error("an interval of {} must end after it starts", Described(*id))]
    EmptyPhaseInterval { id: PhaseId },
    #[error("an interval of {} is not within the coverage", Described(*id))]
    PhaseOutsideCoverage { id: PhaseId },
    /// Order entry must start no later than execution does, and end no later.
    #[error("order entry of {} starts or ends later than its execution", Described(*id))]
    EntryAfterExecution { id: PhaseId },
    #[error("the cut-off of {} must be later than the entry start and not after its end", Described(*id))]
    CutOffOutsideEntry { id: PhaseId },
    /// It executes before the lower-numbered occurrence of the same phase has ended.
    #[error("{} executes before the previous occurrence's execution ends", Described(*id))]
    UnorderedPhase { id: PhaseId },
    #[error("{} does not start and end its execution in session time", Described(*id))]
    ContinuousOutsideSession { id: PhaseId },
}

struct Described(PhaseId);

impl std::fmt::Display for Described {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let PhaseId {
            session,
            occurrence,
            phase,
        } = self.0;
        write!(
            f,
            "{phase:?} of occurrence {occurrence} of session {}",
            session.get()
        )
    }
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
    /// Shared by clones of the calendar, so that a record needs no `Clone` of its own.
    phases: Arc<[PhaseRecord]>,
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
            phases: Arc::default(),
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

    /// Check and take the execution phases, in place of any the calendar has. They may be given
    /// in any order. See the crate documentation for the rules.
    pub fn with_phases(mut self, mut phases: Vec<PhaseIntervals>) -> Result<Self, CalendarError> {
        // By session and phase first, so that neighbours are successive occurrences.
        phases.sort_by_key(|p| (p.id.session, p.id.phase, p.id.occurrence));
        let mut previous: Option<PhaseIntervals> = None;
        let mut records = Vec::with_capacity(phases.len());
        for phase in phases {
            let id = phase.id;
            let session = self
                .schedule(id.session)
                .ok_or(CalendarError::UnknownSession { session: id.session })?;
            records.push(PhaseRecord::new(phase, session, self.coverage)?);
            if let Some(previous) = previous
                && (previous.id.session, previous.id.phase) == (id.session, id.phase)
            {
                if previous.id == id {
                    return Err(CalendarError::DuplicatePhase { id });
                }
                if phase.execution.start < previous.execution.end {
                    return Err(CalendarError::UnorderedPhase { id });
                }
            }
            previous = Some(phase);
        }
        records.sort_by_key(PhaseRecord::id);
        self.phases = records.into();
        Ok(self)
    }

    /// Every execution phase, ordered by session, occurrence and phase.
    #[must_use]
    pub fn phases(&self) -> &[PhaseRecord] {
        &self.phases
    }

    /// The record of exactly this phase of this occurrence; `None` if the calendar has none. No
    /// other phase or occurrence stands in for it.
    #[must_use]
    pub fn phase(&self, id: PhaseId) -> Option<&PhaseRecord> {
        let index = self.phases.binary_search_by_key(&id, PhaseRecord::id).ok()?;
        self.phases.get(index)
    }

    /// [`Self::phase`] for an instrument at a venue: `None` also if it is not listed in the
    /// session stream that `id` names.
    #[must_use]
    pub fn phase_for(&self, venue: &VenueId, instrument: &InstrumentId, id: PhaseId) -> Option<&PhaseRecord> {
        if self.schedule_for(venue, instrument)?.id() != id.session {
            return None;
        }
        self.phase(id)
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
