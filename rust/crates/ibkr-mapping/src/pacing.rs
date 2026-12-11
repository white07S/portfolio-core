//! The broker's pacing limits for historical data, kept as a pure state machine: it is told the
//! time and answers "go" or "wait this long". It never sleeps and never reads a clock; the caller
//! decides how long it may wait.
//!
//! Time is a [`Duration`] since any origin the caller chooses, such as the start of the process.
//! It must not go backwards; a reading earlier than one already seen counts as no time passed.
//!
//! The limits (the broker's "Historical Data Limitations"): no identical request within 15
//! seconds, at most 6 requests in 2 seconds, at most 60 in 10 minutes. The 2-second rule is the
//! broker's per contract; counting all contracts together is stricter, which is the safe side.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

/// At most `max` admitted requests in any span of `per`. Both must be above zero for a
/// [`Pacer`] to take it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limit {
    pub max: usize,
    pub per: Duration,
}

/// A [`Limit`] no pacer is built with: a `max` of zero allows no request, and a `per` of zero
/// spans no time, so it would hold none back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid pacing limit of {} requests per {:?}: both must be above zero", .0.max, .0.per)]
pub struct InvalidLimit(pub Limit);

/// Admits requests one by one against a set of [`Limit`]s and a gap between identical requests.
///
/// A request must satisfy every limit. An empty list sets no limit on the number of requests: only
/// the gap between identical requests then applies, and with a zero gap every request is admitted.
///
/// Each limit keeps the times of at most `max` requests. Identical requests are remembered only
/// for the gap, so the limits also bound how many kinds are held; with an empty list that is every
/// distinct kind admitted within the gap.
#[derive(Debug)]
pub struct Pacer {
    limits: Vec<(Limit, VecDeque<Duration>)>,
    identical_gap: Duration,
    last_of_kind: HashMap<String, Duration>,
}

impl Pacer {
    /// A pacer with the given limits; `identical_gap` is the least time between two requests of
    /// the same kind (zero for none).
    ///
    /// # Errors
    ///
    /// [`InvalidLimit`] names the first limit whose `max` or `per` is zero.
    pub fn new(limits: &[Limit], identical_gap: Duration) -> Result<Self, InvalidLimit> {
        if let Some(limit) = limits.iter().find(|l| l.max == 0 || l.per.is_zero()) {
            return Err(InvalidLimit(*limit));
        }
        Ok(Self::checked(limits, identical_gap))
    }

    /// For limits known to be valid: those [`Self::new`] has checked, and the presets.
    fn checked(limits: &[Limit], identical_gap: Duration) -> Self {
        Self {
            limits: limits.iter().map(|l| (*l, VecDeque::new())).collect(),
            identical_gap,
            last_of_kind: HashMap::new(),
        }
    }

    /// The broker's limits for historical bars.
    #[must_use]
    pub fn historical() -> Self {
        Self::checked(
            &[
                Limit {
                    max: 6,
                    per: Duration::from_secs(2),
                },
                Limit {
                    max: 60,
                    per: Duration::from_secs(600),
                },
            ],
            Duration::from_secs(15),
        )
    }

    /// Contract details have no published limit besides the gateway's message rate; a modest one.
    #[must_use]
    pub fn contract_details() -> Self {
        Self::checked(
            &[Limit {
                max: 20,
                per: Duration::from_secs(10),
            }],
            Duration::ZERO,
        )
    }

    /// `Ok` and the request is counted, or `Err(wait)`: nothing is counted, and the request may go
    /// after `wait`. `kind` identifies an identical request.
    pub fn admit(&mut self, now: Duration, kind: &str) -> Result<(), Duration> {
        let mut wait = Duration::ZERO;
        for (limit, hits) in &mut self.limits {
            while hits.front().is_some_and(|t| now.saturating_sub(*t) >= limit.per) {
                hits.pop_front();
            }
            if hits.len() >= limit.max
                && let Some(oldest) = hits.get(hits.len().saturating_sub(limit.max))
            {
                wait = wait.max(limit.per.saturating_sub(now.saturating_sub(*oldest)));
            }
        }
        if let Some(t) = self.last_of_kind.get(kind) {
            wait = wait.max(self.identical_gap.saturating_sub(now.saturating_sub(*t)));
        }
        if !wait.is_zero() {
            return Err(wait);
        }
        for (_, hits) in &mut self.limits {
            hits.push_back(now);
        }
        // Bounded: only kinds seen within the gap matter.
        let gap = self.identical_gap;
        self.last_of_kind.retain(|_, t| now.saturating_sub(*t) < gap);
        if !gap.is_zero() {
            self.last_of_kind.insert(kind.to_owned(), now);
        }
        Ok(())
    }

    /// Moves the stamp of the request admitted last to `now`, when its call has ended. The request
    /// left for the broker some time between admission and now; the later stamp is the one that
    /// keeps every gap the broker asks for. The caller holds the gateway session, so the last
    /// admitted request is theirs.
    pub fn settle(&mut self, now: Duration, kind: &str) {
        for (_, hits) in &mut self.limits {
            if let Some(last) = hits.back_mut() {
                *last = now;
            }
        }
        if let Some(t) = self.last_of_kind.get_mut(kind) {
            *t = now;
        }
    }

    /// Takes back the request admitted last, for one that never reached the broker (the gateway
    /// was down): it must not use up the budget. The caller holds the gateway session, so the last
    /// admitted request is theirs.
    pub fn refund(&mut self, kind: &str) {
        for (_, hits) in &mut self.limits {
            hits.pop_back();
        }
        self.last_of_kind.remove(kind);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_requests_do_not_grow_the_history() {
        let limit = |max, secs| Limit {
            max,
            per: Duration::from_secs(secs),
        };
        let gap = Duration::from_secs(15);
        let Ok(mut p) = Pacer::new(&[limit(3, 10), limit(50, 600)], gap) else {
            unreachable!("both limits are above zero");
        };
        for i in 0..10_000 {
            let _ = p.admit(Duration::ZERO, &format!("k{i}"));
        }
        let kept: Vec<usize> = p.limits.iter().map(|(_, hits)| hits.len()).collect();
        assert_eq!(kept, [3, 3]);
        assert_eq!(p.last_of_kind.len(), 3);
    }
}
