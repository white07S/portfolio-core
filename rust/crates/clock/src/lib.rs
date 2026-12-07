#![doc = include_str!("../README.md")]

mod timestamp;
pub use timestamp::Timestamp;

use std::fmt;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// A source of UTC timestamps. Successive readings must not step backwards.
/// Decision code takes the returned value as an argument rather than reading a clock itself.
pub trait Clock {
    fn now(&self) -> Timestamp;
}

/// Wall time anchored once at construction, advanced only by monotonic elapsed time.
/// Wall-clock corrections after construction have no effect. Values saturate at the latest
/// representable timestamp; re-anchoring against long-term drift is not provided.
#[derive(Debug)]
pub struct RealClock {
    epoch: Timestamp,
    start: Instant,
}

impl RealClock {
    #[must_use]
    #[expect(
        clippy::disallowed_methods,
        reason = "the clock crate owns timestamp clock reads"
    )]
    pub fn new() -> Self {
        let start = Instant::now();
        let epoch = match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(elapsed) => Timestamp::from_unix_nanos(0).plus(elapsed),
            Err(before) => {
                let nanos = i128::try_from(before.duration().as_nanos()).unwrap_or(i128::MAX);
                Timestamp::from_unix_nanos(i64::try_from(nanos.saturating_neg()).unwrap_or(i64::MIN))
            }
        };
        Self { epoch, start }
    }
}

impl Default for RealClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for RealClock {
    fn now(&self) -> Timestamp {
        self.epoch.plus(self.start.elapsed())
    }
}

/// A clock that changes only through [`SimulatedClock::advance_to`].
#[derive(Debug, Clone)]
pub struct SimulatedClock {
    now: Timestamp,
}

impl SimulatedClock {
    #[must_use]
    pub const fn new(now: Timestamp) -> Self {
        Self { now }
    }

    /// Advance to `next`, or leave the clock unchanged if it would step backwards.
    /// Advancing to the current time succeeds.
    pub fn advance_to(&mut self, next: Timestamp) -> Result<(), BackwardsTime> {
        if next < self.now {
            return Err(BackwardsTime);
        }
        self.now = next;
        Ok(())
    }
}

impl Clock for SimulatedClock {
    fn now(&self) -> Timestamp {
        self.now
    }
}

/// A simulated clock was asked to step backwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackwardsTime;

impl fmt::Display for BackwardsTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a clock cannot step backwards")
    }
}

impl std::error::Error for BackwardsTime {}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_monotonic(clock: &impl Clock) {
        let mut previous = clock.now();
        for _ in 0..10_000 {
            let now = clock.now();
            assert!(now >= previous);
            previous = now;
        }
    }

    #[test]
    fn real_clock_never_steps_backwards() {
        assert_monotonic(&RealClock::new());
    }

    #[test]
    fn simulated_clock_only_advances_explicitly() {
        let initial = Timestamp::from_unix_nanos(-1);
        let mut clock = SimulatedClock::new(initial);
        assert_monotonic(&clock);
        assert_eq!(clock.now(), initial);
        assert_eq!(clock.advance_to(initial), Ok(()));
        let later = Timestamp::from_unix_nanos(1);
        assert_eq!(clock.advance_to(later), Ok(()));
        assert_eq!(clock.now(), later);
        assert_eq!(clock.advance_to(initial), Err(BackwardsTime));
        assert_eq!(clock.now(), later);
        assert_eq!(clock.advance_to(Timestamp::from_unix_nanos(i64::MAX)), Ok(()));
        assert_monotonic(&clock);
    }
}
