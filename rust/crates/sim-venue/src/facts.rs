//! The facts a simulated venue has reported, held until the time they become visible.

use std::collections::BTreeMap;

use clock::Timestamp;
use node::VenueFact;

/// Facts in the order of their visible time; facts with the same time keep the order they
/// were queued in. Nothing leaves before its time, so a driver can merge this queue with
/// other sources by [`TimedFacts::next_at`].
#[derive(Debug)]
pub struct TimedFacts<T = VenueFact> {
    queue: BTreeMap<(Timestamp, u64), T>,
    queued: u64,
}

impl<T> TimedFacts<T> {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues `fact` to become visible at `at`.
    pub fn push(&mut self, at: Timestamp, fact: T) {
        // A counter that wraps would reorder equal times after 2^64 facts.
        self.queue.insert((at, self.queued), fact);
        self.queued = self.queued.saturating_add(1);
    }

    /// When the earliest queued fact becomes visible.
    #[must_use]
    pub fn next_at(&self) -> Option<Timestamp> {
        self.queue.keys().next().map(|(at, _)| *at)
    }

    /// The earliest fact that is visible at `now`, with its time.
    pub fn pop_due(&mut self, now: Timestamp) -> Option<(Timestamp, T)> {
        let (&(at, _), _) = self.queue.first_key_value()?;
        if at > now {
            return None;
        }
        self.queue.pop_first().map(|((at, _), fact)| (at, fact))
    }

    /// Removes and returns the facts visible after `after` and before `before`.
    pub(crate) fn take_between(&mut self, after: Timestamp, before: Timestamp) -> Vec<(Timestamp, T)> {
        let keys: Vec<_> = self
            .queue
            .keys()
            .filter(|(at, _)| *at > after && *at < before)
            .copied()
            .collect();
        keys.into_iter()
            .filter_map(|key| self.queue.remove(&key).map(|fact| (key.0, fact)))
            .collect()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

impl<T> Default for TimedFacts<T> {
    fn default() -> Self {
        Self {
            queue: BTreeMap::new(),
            queued: 0,
        }
    }
}
