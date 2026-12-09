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

/// At most `max` admitted requests in any span of `per`.
#[derive(Debug, Clone, Copy)]
pub struct Limit {
    pub max: usize,
    pub per: Duration,
}

/// Admits requests one by one against a set of [`Limit`]s and a gap between identical requests.
#[derive(Debug)]
pub struct Pacer {
    limits: Vec<(Limit, VecDeque<Duration>)>,
    identical_gap: Duration,
    last_of_kind: HashMap<String, Duration>,
}

impl Pacer {
    /// A pacer with the given limits; `identical_gap` is the least time between two requests of
    /// the same kind (zero for none).
    #[must_use]
    pub fn new(limits: &[Limit], identical_gap: Duration) -> Self {
        Self {
            limits: limits.iter().map(|l| (*l, VecDeque::new())).collect(),
            identical_gap,
            last_of_kind: HashMap::new(),
        }
    }

    /// The broker's limits for historical bars.
    #[must_use]
    pub fn historical() -> Self {
        Self::new(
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
        Self::new(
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
