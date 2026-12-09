use std::num::NonZeroUsize;
use std::time::Duration;

use crate::reservation::RiskScope;

/// One scope's usage window: how long an admission stays, and how many may be unexpired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowConfig {
    pub scope: RiskScope,
    /// The longest window [`crate::RiskState::usage`] can ask about. Above zero.
    pub retention: Duration,
    /// The most unexpired admissions. When they are all within the retention, the next is
    /// refused.
    pub entries: NonZeroUsize,
}

/// The capacities of the partition. All are fixed for its life.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// The most reservations held at once.
    pub reservations: NonZeroUsize,
    /// The most `(strategy, instrument)` pairs with booked totals.
    pub positions: NonZeroUsize,
    /// At most one window per scope.
    pub windows: Vec<WindowConfig>,
}

/// A configuration the partition cannot be built from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidConfig {
    #[error("a window's retention must be above zero")]
    ZeroRetention,
    #[error("a scope has more than one window")]
    DuplicateWindow,
    #[error("the memory for the configured capacities cannot be reserved")]
    CapacityTooLarge,
}

impl Config {
    pub(crate) fn validate(&self) -> Result<(), InvalidConfig> {
        for (at, window) in self.windows.iter().enumerate() {
            if window.retention.is_zero() {
                return Err(InvalidConfig::ZeroRetention);
            }
            if self
                .windows
                .iter()
                .skip(at.saturating_add(1))
                .any(|other| other.scope == window.scope)
            {
                return Err(InvalidConfig::DuplicateWindow);
            }
        }
        Ok(())
    }
}
