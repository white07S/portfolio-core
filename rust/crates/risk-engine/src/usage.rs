use std::collections::VecDeque;
use std::time::Duration;

use clock::Timestamp;
use ids::InstrumentId;
use money::{Currency, Notional, Price, Quantity, Size, notional};

use crate::config::WindowConfig;
use crate::refusal::Refusal;
use crate::reservation::{Owner, RiskScope, size_of};

/// One risk admission as a window remembers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageEntry {
    pub at: Timestamp,
    pub instrument: InstrumentId,
    pub currency: Currency,
    pub quantity: Quantity,
    /// Absolute: `|price| × quantity`.
    pub notional: Notional,
}

/// What a window holds over `(now - window, now]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// Every admission in the window, whatever its instrument or currency.
    pub admissions: usize,
    /// Quantity admitted for the instrument asked about.
    pub quantity: Size,
    /// Absolute notional admitted in the currency asked about.
    pub notional: Notional,
}

#[derive(Debug)]
pub(crate) struct Window {
    scope: RiskScope,
    retention: Duration,
    pub(crate) limit: usize,
    pub(crate) entries: VecDeque<UsageEntry>,
}

impl Window {
    pub(crate) fn try_new(config: &WindowConfig) -> Result<Self, std::collections::TryReserveError> {
        let mut entries = VecDeque::new();
        entries.try_reserve_exact(config.entries.get())?;
        Ok(Self {
            scope: config.scope,
            retention: config.retention,
            limit: config.entries.get(),
            entries,
        })
    }

    pub(crate) fn copy_from(&mut self, source: &Self) {
        self.entries.clear();
        self.entries.extend(source.entries.iter().copied());
    }

    pub(crate) fn scope(&self) -> RiskScope {
        self.scope
    }

    pub(crate) fn entries(&self) -> impl ExactSizeIterator<Item = &UsageEntry> {
        self.entries.iter()
    }

    fn expired(&self, entry: &UsageEntry, now: Timestamp) -> bool {
        now.since(entry.at) >= self.retention
    }

    /// Whether `entry` could be recorded now. Changes nothing.
    fn check(&self, entry: &UsageEntry) -> Result<(), Refusal> {
        if self.entries.back().is_some_and(|last| entry.at < last.at) {
            return Err(Refusal::TimeRegression);
        }
        let live = self
            .entries
            .iter()
            .filter(|held| !self.expired(held, entry.at))
            .count();
        if live >= self.limit {
            return Err(Refusal::UsageFull);
        }
        Ok(())
    }

    /// Drop what has expired by `entry.at`, then add it. Call only after [`Self::check`].
    fn push(&mut self, entry: UsageEntry) {
        while let Some(front) = self.entries.front() {
            if !self.expired(front, entry.at) {
                break;
            }
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }

    pub(crate) fn usage(
        &self,
        now: Timestamp,
        window: Duration,
        instrument: &InstrumentId,
        currency: Currency,
    ) -> Result<Usage, Refusal> {
        if window > self.retention {
            return Err(Refusal::WindowTooLong);
        }
        let mut usage = Usage::default();
        for entry in self
            .entries
            .iter()
            .filter(|entry| entry.at <= now && now.since(entry.at) < window)
        {
            usage.admissions = usage.admissions.checked_add(1).ok_or(Refusal::Arithmetic)?;
            if entry.instrument == *instrument {
                usage.quantity = usage.quantity.checked_add(size_of(entry.quantity)?)?;
            }
            if entry.currency == currency {
                usage.notional = usage.notional.checked_add(entry.notional)?;
            }
        }
        Ok(usage)
    }
}

/// Charge an admission to every window covering `owner`, or to none.
pub(crate) fn record(
    windows: &mut [Window],
    owner: &Owner,
    at: Timestamp,
    price: Price,
    quantity: Quantity,
    currency: Currency,
) -> Result<(), Refusal> {
    let signed = notional(price, quantity);
    let entry = UsageEntry {
        at,
        instrument: owner.instrument,
        currency,
        quantity,
        notional: if signed < Notional::ZERO {
            Notional::ZERO.checked_sub(signed)?
        } else {
            signed
        },
    };
    for window in windows.iter().filter(|window| owner.is_in(window.scope)) {
        window.check(&entry)?;
    }
    for window in windows.iter_mut().filter(|window| owner.is_in(window.scope)) {
        window.push(entry);
    }
    Ok(())
}
