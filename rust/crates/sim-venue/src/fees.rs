//! What the simulated venue charges for an execution, and when it reports the charge.

use std::time::Duration;

use rust_decimal::Decimal;

/// When a fee becomes visible, relative to the report of the execution it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeeTiming {
    /// At the same time, queued after the execution.
    WithFill,
    /// This long after the execution becomes visible.
    After(Duration),
    /// This long before the execution becomes visible: the fee reaches the book first and
    /// waits for its execution. The execution report is held back by the same time, so the
    /// fee is visible at the time of the fill and the execution at the time plus the lead.
    /// The lead must be above zero.
    Before(Duration),
}

/// A fee schedule: for each execution, `rate` of its notional plus `per_fill`, in the
/// instrument's settlement currency, exact and unrounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeeSchedule {
    pub(crate) rate: Decimal,
    pub(crate) per_fill: Decimal,
    pub(crate) timing: FeeTiming,
}

/// A fee schedule the simulator cannot work with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidFees {
    #[error("the rate and the fee per fill must not be negative")]
    Negative,
    #[error("a fee that comes before its fill needs a lead above zero")]
    ZeroLead,
}

impl FeeSchedule {
    pub fn new(rate: Decimal, per_fill: Decimal, timing: FeeTiming) -> Result<Self, InvalidFees> {
        if rate.is_sign_negative() && !rate.is_zero() || per_fill.is_sign_negative() && !per_fill.is_zero() {
            return Err(InvalidFees::Negative);
        }
        if timing == FeeTiming::Before(Duration::ZERO) {
            return Err(InvalidFees::ZeroLead);
        }
        Ok(Self {
            rate,
            per_fill,
            timing,
        })
    }
}
