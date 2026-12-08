use clock::Timestamp;
use ids::{ExecutionPhase, PhaseId};

use crate::calendar::{CalendarError, Interval, Schedule};

/// One phase of one session occurrence, as supplied to [`Calendar::with_phases`].
///
/// [`Calendar::with_phases`]: crate::Calendar::with_phases
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhaseIntervals {
    pub id: PhaseId,
    /// When orders of this phase may execute.
    pub execution: Interval,
    /// When the venue takes orders for it; for a closing auction this includes the collection
    /// period before the auction.
    pub entry: Interval,
    /// The venue's submission cut-off: no order is submitted at or after it.
    pub cut_off: Timestamp,
}

/// A validated phase of a [`Calendar`](crate::Calendar). Lookups do not allocate.
///
/// Only a calendar builds one, so every record has been checked:
///
/// ```compile_fail,E0451
/// use timers::{PhaseIntervals, PhaseRecord};
///
/// fn forge(intervals: PhaseIntervals) -> PhaseRecord {
///     PhaseRecord { intervals }
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhaseRecord {
    intervals: PhaseIntervals,
}

impl PhaseRecord {
    pub(crate) fn new(
        intervals: PhaseIntervals,
        session: &Schedule,
        coverage: Interval,
    ) -> Result<Self, CalendarError> {
        let PhaseIntervals {
            id,
            execution,
            entry,
            cut_off,
        } = intervals;
        if execution.is_empty() || entry.is_empty() {
            return Err(CalendarError::EmptyPhaseInterval { id });
        }
        if [execution, entry]
            .iter()
            .any(|i| i.start < coverage.start || i.end > coverage.end)
        {
            return Err(CalendarError::PhaseOutsideCoverage { id });
        }
        if entry.start > execution.start || entry.end > execution.end {
            return Err(CalendarError::EntryAfterExecution { id });
        }
        if cut_off <= entry.start || cut_off > entry.end {
            return Err(CalendarError::CutOffOutsideEntry { id });
        }
        match id.phase {
            ExecutionPhase::Continuous if !session.is_open_at_ends(execution) => {
                Err(CalendarError::ContinuousOutsideSession { id })
            }
            ExecutionPhase::Continuous | ExecutionPhase::ClosingAuction => Ok(Self { intervals }),
        }
    }

    /// Everything given, to record and rebuild the calendar with.
    #[must_use]
    pub fn intervals(&self) -> PhaseIntervals {
        self.intervals
    }

    #[must_use]
    pub fn id(&self) -> PhaseId {
        self.intervals.id
    }

    /// Whether an order may be submitted at `now`: from the entry start until the cut-off, the
    /// cut-off excluded.
    #[must_use]
    pub fn admits_entry(&self, now: Timestamp) -> bool {
        self.intervals.entry.contains(now) && now < self.intervals.cut_off
    }

    /// Whether orders of this phase may execute at `now`. A resting order stays eligible after
    /// the cut-off. A break in the session stream is not subtracted: see [`Schedule::status`].
    #[must_use]
    pub fn executes_at(&self, now: Timestamp) -> bool {
        self.intervals.execution.contains(now)
    }
}
