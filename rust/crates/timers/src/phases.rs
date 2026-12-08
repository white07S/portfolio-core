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

/// A validated phase of a [`Calendar`](crate::Calendar). Lookups do not allocate, whatever the
/// phase holds: they hand out references to the calendar's own records, and a record, which owns
/// its session breaks, cannot be copied out:
///
/// ```compile_fail,E0277
/// fn copyable<T: Clone>() {}
///
/// copyable::<timers::PhaseRecord>();
/// ```
///
/// Only a calendar builds one, so every record has been checked:
///
/// ```compile_fail,E0451
/// use timers::{PhaseIntervals, PhaseRecord};
///
/// fn forge(intervals: PhaseIntervals) -> PhaseRecord {
///     PhaseRecord { intervals, breaks: Box::default() }
/// }
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct PhaseRecord {
    intervals: PhaseIntervals,
    /// For continuous trading, when its session is closed within the execution interval.
    breaks: Box<[Interval]>,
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
        let breaks = match id.phase {
            ExecutionPhase::Continuous => {
                if !session.is_open_at_ends(execution) {
                    return Err(CalendarError::ContinuousOutsideSession { id });
                }
                breaks_within(session.intervals(), execution)
            }
            ExecutionPhase::ClosingAuction => Box::default(),
        };
        Ok(Self { intervals, breaks })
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

    /// Whether orders of this phase may execute at `now`: within the execution interval and,
    /// for continuous trading, while its session is open. A resting order stays eligible after
    /// the cut-off.
    #[must_use]
    pub fn executes_at(&self, now: Timestamp) -> bool {
        let next = self.breaks.partition_point(|b| b.end <= now);
        self.intervals.execution.contains(now) && !self.breaks.get(next).is_some_and(|b| b.contains(now))
    }
}

/// The closed times between the open intervals that fall within `span`, in time order.
fn breaks_within(open: &[Interval], span: Interval) -> Box<[Interval]> {
    open.windows(2)
        .filter_map(|pair| match pair {
            [before, after] => Some(Interval {
                start: before.end,
                end: after.start,
            }),
            _ => None,
        })
        .filter(|gap| !gap.is_empty() && gap.start < span.end && gap.end > span.start)
        .collect()
}
