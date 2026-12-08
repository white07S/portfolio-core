use std::time::Duration;

use clock::Timestamp;
use ids::SessionId;

use crate::calendar::{CalendarError, Interval, Schedule};

/// The caller's name for one expected-bar schedule, such as a session's one-minute or daily bars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BarScheduleId(u64);

impl BarScheduleId {
    #[must_use]
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// The expected bars of one schedule, as supplied to [`Calendar::with_bars`]. Each interval is a
/// bar's open and close time.
///
/// [`Calendar::with_bars`]: crate::Calendar::with_bars
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarIntervals {
    pub id: BarScheduleId,
    pub session: SessionId,
    pub intervals: Vec<Interval>,
}

/// The validated expected bars of a [`Calendar`](crate::Calendar). Each bar is returned as its
/// open and close time, the close being [`Interval::end`]. Lookups take logarithmic time and do
/// not allocate.
///
/// `None` from a lookup means that the calendar knows of no such bar, either because the time is
/// outside the coverage or because the coverage holds none. It never means that no bar is due.
///
/// Only a calendar builds one, so every bar schedule has been checked against its session:
///
/// ```compile_fail,E0451
/// use timers::{BarSchedule, BarScheduleId, SessionId};
///
/// fn forge(real: BarSchedule) -> BarSchedule {
///     BarSchedule { id: BarScheduleId::new(1), session: SessionId::new(1), ..real }
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarSchedule {
    id: BarScheduleId,
    session: SessionId,
    coverage: Interval,
    intervals: Box<[Interval]>,
}

impl BarSchedule {
    pub(crate) fn new(
        bars: BarIntervals,
        session: &Schedule,
        coverage: Interval,
    ) -> Result<Self, CalendarError> {
        let BarIntervals { id, intervals, .. } = bars;
        let mut previous_end = None;
        for (index, bar) in intervals.iter().enumerate() {
            let schedule = id;
            if bar.is_empty() {
                return Err(CalendarError::EmptyBar { schedule, index });
            }
            if previous_end.is_some_and(|end| bar.start < end) {
                return Err(CalendarError::UnorderedBar { schedule, index });
            }
            if !session.is_open_at_ends(*bar) {
                return Err(CalendarError::BarOutsideSession { schedule, index });
            }
            previous_end = Some(bar.end);
        }
        Ok(Self {
            id,
            session: session.id(),
            coverage,
            intervals: intervals.into_boxed_slice(),
        })
    }

    #[must_use]
    pub fn id(&self) -> BarScheduleId {
        self.id
    }

    /// The session stream whose open time the bars lie in.
    #[must_use]
    pub fn session(&self) -> SessionId {
        self.session
    }

    /// The expected bars, in time order.
    #[must_use]
    pub fn intervals(&self) -> &[Interval] {
        &self.intervals
    }

    /// The last bar that closes at or before `at`.
    #[must_use]
    pub fn previous_bar(&self, at: Timestamp) -> Option<Interval> {
        self.last_where(at, |bar| bar.end <= at)
    }

    /// The first bar that closes later than `after`.
    #[must_use]
    pub fn next_bar(&self, after: Timestamp) -> Option<Interval> {
        self.first_where_not(after, |bar| bar.end <= after)
    }

    /// The last bar whose grace deadline, its close plus `grace`, has been reached at `now`: the
    /// latest one that must have arrived.
    #[must_use]
    pub fn last_due(&self, now: Timestamp, grace: Duration) -> Option<Interval> {
        self.last_where(now, |bar| bar.end.plus(grace) <= now)
    }

    /// The first bar whose grace deadline is later than `now`: the next one to fall due. It may
    /// have closed already. Its deadline may lie beyond the coverage.
    #[must_use]
    pub fn next_due(&self, now: Timestamp, grace: Duration) -> Option<Interval> {
        self.first_where_not(now, |bar| bar.end.plus(grace) <= now)
    }

    /// The last bar of the leading run for which `passed` holds, if `at` is covered.
    fn last_where(&self, at: Timestamp, passed: impl Fn(&Interval) -> bool) -> Option<Interval> {
        if !self.coverage.contains(at) {
            return None;
        }
        let index = self.intervals.partition_point(passed).checked_sub(1)?;
        self.intervals.get(index).copied()
    }

    /// The first bar after the leading run for which `passed` holds, if `at` is covered.
    fn first_where_not(&self, at: Timestamp, passed: impl Fn(&Interval) -> bool) -> Option<Interval> {
        if !self.coverage.contains(at) {
            return None;
        }
        let index = self.intervals.partition_point(passed);
        self.intervals.get(index).copied()
    }
}
