use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::time::Duration;

use clock::Timestamp;

/// The caller's name for a timer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimerId(u64);

impl TimerId {
    #[must_use]
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Tells one arming of a timer from every other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Generation(u64);

impl Generation {
    /// For reading a recorded firing back. [`Timers`] chooses the generations it arms.
    #[must_use]
    pub const fn new(generation: u64) -> Self {
        Self(generation)
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// One arming of a timer: what fires, and what an input that reports the firing carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimerFired {
    pub timer_id: TimerId,
    pub generation: Generation,
    pub scheduled_at: Timestamp,
}

/// A timer held by [`Timers`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub timer: TimerFired,
    pub suspended: bool,
}

impl Entry {
    /// Suspended timers sort after all armed ones, so the first entry is the next to fire.
    fn key(&self) -> (bool, Timestamp, TimerId, Generation) {
        let timer = self.timer;
        (
            self.suspended,
            timer.scheduled_at,
            timer.timer_id,
            timer.generation,
        )
    }
}

impl Ord for Entry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key().cmp(&other.key())
    }
}

impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Why a timer operation was refused. A refusal changes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TimerError {
    #[error("no room for another timer")]
    CapacityReached,
    #[error("a deadline must be later than now")]
    DeadlineNotLater,
    #[error("the deadline is past the latest timestamp")]
    DeadlineOverflow,
    #[error("no generation is left")]
    GenerationExhausted,
    #[error("the timer is suspended")]
    Suspended,
    #[error("the timer is not suspended")]
    NotSuspended,
    /// The timer was consumed, cancelled or replaced, or never had this deadline.
    #[error("no timer matches the firing")]
    Stale,
    #[error("the timer is not due yet")]
    NotDue,
}

/// The memory for this many timers could not be reserved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("cannot reserve memory for {capacity} timers")]
pub struct CapacityTooLarge {
    pub capacity: usize,
}

/// Why saved timers were refused. A refusal changes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RestoreError {
    #[error("more timers than there is room for")]
    CapacityReached,
    #[error("a timer id or generation is given twice")]
    Duplicate,
    #[error("a generation is zero or later than the last one given out")]
    Generation,
}

/// A bounded min-heap of one-shot timers; see the crate documentation for its rules.
#[derive(Debug)]
pub struct Timers {
    heap: BinaryHeap<Reverse<Entry>>,
    capacity: usize,
    last_generation: u64,
    /// Room for [`Self::restore`] to sort a copy of the generations or ids in.
    scratch: Vec<u64>,
}

impl Timers {
    /// Reserve room for `capacity` timers, armed or suspended.
    pub fn try_new(capacity: usize) -> Result<Self, CapacityTooLarge> {
        let mut heap = BinaryHeap::new();
        heap.try_reserve_exact(capacity)
            .map_err(|_| CapacityTooLarge { capacity })?;
        let mut scratch = Vec::new();
        scratch
            .try_reserve_exact(capacity)
            .map_err(|_| CapacityTooLarge { capacity })?;
        Ok(Self {
            heap,
            capacity,
            last_generation: 0,
            scratch,
        })
    }

    /// Replace this state with `source`, which must have been built with the same capacity.
    /// Does not allocate.
    pub fn copy_from(&mut self, source: &Self) {
        debug_assert_eq!(self.capacity, source.capacity);
        self.heap.clear();
        self.heap.extend(source.heap.iter().copied());
        self.last_generation = source.last_generation;
    }

    /// The most timers held at once.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// The generation of the latest arming, zero before the first. Save it with [`Self::iter`].
    #[must_use]
    pub fn last_generation(&self) -> u64 {
        self.last_generation
    }

    /// Replace this state with saved timers and the saved [`Self::last_generation`], keeping the
    /// capacity.
    ///
    /// To find a repeat, it sorts a copy of the generations, then one of the ids, and looks for
    /// equal neighbours: O(n log n) time for n timers. It is not for use inside a turn, so these
    /// checks are allowed to allocate.
    pub fn restore(
        &mut self,
        entries: impl Iterator<Item = Entry> + Clone,
        last_generation: u64,
    ) -> Result<(), RestoreError> {
        self.scratch.clear();
        for entry in entries.clone() {
            let generation = entry.timer.generation.0;
            if self.scratch.len() >= self.capacity {
                return Err(RestoreError::CapacityReached);
            }
            if generation == 0 || generation > last_generation {
                return Err(RestoreError::Generation);
            }
            self.scratch.push(generation);
        }
        self.check_scratch_distinct()?;
        self.scratch.clear();
        self.scratch
            .extend(entries.clone().map(|entry| entry.timer.timer_id.0));
        self.check_scratch_distinct()?;
        self.heap.clear();
        self.heap.extend(entries.map(Reverse));
        self.last_generation = last_generation;
        Ok(())
    }

    fn check_scratch_distinct(&mut self) -> Result<(), RestoreError> {
        self.scratch.sort_unstable();
        if self
            .scratch
            .windows(2)
            .any(|pair| matches!(pair, [a, b] if a == b))
        {
            return Err(RestoreError::Duplicate);
        }
        Ok(())
    }

    /// Arm `id` to fire at `deadline`, replacing its deadline if it is already armed.
    pub fn schedule(
        &mut self,
        id: TimerId,
        deadline: Timestamp,
        now: Timestamp,
    ) -> Result<TimerFired, TimerError> {
        match self.find(id) {
            Some(entry) if entry.suspended => Err(TimerError::Suspended),
            None if self.heap.len() >= self.capacity => Err(TimerError::CapacityReached),
            Some(_) | None => self.arm(id, deadline, now),
        }
    }

    /// [`Self::schedule`] at `delay` after `now`.
    pub fn schedule_after(
        &mut self,
        id: TimerId,
        delay: Duration,
        now: Timestamp,
    ) -> Result<TimerFired, TimerError> {
        let deadline = i128::try_from(delay.as_nanos())
            .ok()
            .and_then(|delay| delay.checked_add(i128::from(now.unix_nanos())))
            .and_then(|nanos| i64::try_from(nanos).ok())
            .ok_or(TimerError::DeadlineOverflow)?;
        self.schedule(id, Timestamp::from_unix_nanos(deadline), now)
    }

    /// Remove the timer `id` and return it; `None` if there is none.
    pub fn cancel(&mut self, id: TimerId) -> Result<Option<TimerFired>, TimerError> {
        match self.find(id) {
            Some(entry) if entry.suspended => Err(TimerError::Suspended),
            Some(entry) => {
                self.remove(id);
                Ok(Some(entry.timer))
            }
            None => Ok(None),
        }
    }

    /// The first armed timer in `(deadline, timer_id, generation)` order that is due at `now`.
    /// It stays until [`Self::consume`] or [`Self::suspend`].
    #[must_use]
    pub fn next_due(&self, now: Timestamp) -> Option<TimerFired> {
        self.first_armed().filter(|timer| timer.scheduled_at <= now)
    }

    /// The earliest deadline of an armed timer.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Timestamp> {
        self.first_armed().map(|timer| timer.scheduled_at)
    }

    /// Remove the armed timer that `fired` names, if it is due at `now`.
    pub fn consume(&mut self, fired: TimerFired, now: Timestamp) -> Result<(), TimerError> {
        self.check_armed(fired)?;
        if fired.scheduled_at > now {
            return Err(TimerError::NotDue);
        }
        self.remove(fired.timer_id);
        Ok(())
    }

    /// Stop the armed timer that `fired` names from being selected, keeping it in its slot.
    pub fn suspend(&mut self, fired: TimerFired) -> Result<(), TimerError> {
        self.check_armed(fired)?;
        self.remove(fired.timer_id);
        self.heap.push(Reverse(Entry {
            timer: fired,
            suspended: true,
        }));
        Ok(())
    }

    /// Arm a suspended timer again, at a new deadline.
    pub fn rearm(
        &mut self,
        id: TimerId,
        deadline: Timestamp,
        now: Timestamp,
    ) -> Result<TimerFired, TimerError> {
        match self.find(id) {
            Some(entry) if entry.suspended => self.arm(id, deadline, now),
            Some(_) | None => Err(TimerError::NotSuspended),
        }
    }

    /// Every timer held, in no particular order.
    pub fn iter(&self) -> impl Iterator<Item = Entry> + Clone + '_ {
        self.heap.iter().map(|Reverse(entry)| *entry)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.heap.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.heap.is_empty()
    }

    fn find(&self, id: TimerId) -> Option<Entry> {
        self.iter().find(|entry| entry.timer.timer_id == id)
    }

    fn remove(&mut self, id: TimerId) {
        self.heap.retain(|Reverse(entry)| entry.timer.timer_id != id);
    }

    fn first_armed(&self) -> Option<TimerFired> {
        let Reverse(entry) = self.heap.peek()?;
        (!entry.suspended).then_some(entry.timer)
    }

    fn check_armed(&self, fired: TimerFired) -> Result<(), TimerError> {
        match self.find(fired.timer_id) {
            Some(entry) if entry.timer != fired => Err(TimerError::Stale),
            Some(entry) if entry.suspended => Err(TimerError::Suspended),
            Some(_) => Ok(()),
            None => Err(TimerError::Stale),
        }
    }

    /// Put `id` in the heap with a new generation. The caller has checked that there is room.
    fn arm(&mut self, id: TimerId, deadline: Timestamp, now: Timestamp) -> Result<TimerFired, TimerError> {
        if deadline <= now {
            return Err(TimerError::DeadlineNotLater);
        }
        let generation = self
            .last_generation
            .checked_add(1)
            .ok_or(TimerError::GenerationExhausted)?;
        let timer = TimerFired {
            timer_id: id,
            generation: Generation(generation),
            scheduled_at: deadline,
        };
        self.remove(id);
        self.heap.push(Reverse(Entry {
            timer,
            suspended: false,
        }));
        self.last_generation = generation;
        Ok(timer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exhausted_generations_refuse_without_changing_anything() {
        let at = Timestamp::from_unix_nanos;
        let mut timers = Timers::try_new(2).unwrap();
        timers.last_generation = u64::MAX - 1;
        let id = TimerId::new(1);
        let last = timers.schedule(id, at(1), at(0)).unwrap();
        assert_eq!(last.generation.get(), u64::MAX);
        for other in [id, TimerId::new(2)] {
            assert_eq!(
                timers.schedule(other, at(2), at(0)),
                Err(TimerError::GenerationExhausted)
            );
        }
        assert_eq!(timers.len(), 1);
        assert_eq!(timers.next_due(at(1)), Some(last));
    }
}
