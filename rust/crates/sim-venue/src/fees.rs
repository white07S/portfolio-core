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

/// A fee schedule, in the instrument's settlement currency, exact and unrounded. An order's
/// fee is `per_unit` for each unit filled plus `rate` of the notional filled, and at least
/// `minimum` once the order has any fill. Each execution is charged what the order's fee
/// grows by with it, so the charges of an order's executions add up to the order's fee.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeeSchedule {
    pub(crate) per_unit: Decimal,
    pub(crate) rate: Decimal,
    pub(crate) minimum: Decimal,
    pub(crate) timing: FeeTiming,
}

/// A fee schedule the simulator cannot work with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidFees {
    #[error("the fee per unit, the rate and the minimum must not be negative")]
    Negative,
    #[error("a fee that comes before its fill needs a lead above zero")]
    ZeroLead,
}

impl FeeSchedule {
    pub fn new(
        per_unit: Decimal,
        rate: Decimal,
        minimum: Decimal,
        timing: FeeTiming,
    ) -> Result<Self, InvalidFees> {
        if [per_unit, rate, minimum]
            .iter()
            .any(|v| v.is_sign_negative() && !v.is_zero())
        {
            return Err(InvalidFees::Negative);
        }
        if timing == FeeTiming::Before(Duration::ZERO) {
            return Err(InvalidFees::ZeroLead);
        }
        Ok(Self {
            per_unit,
            rate,
            minimum,
            timing,
        })
    }

    /// What an order with this much filled in total owes: zero before its first fill.
    pub(crate) fn owed(&self, quantity: Decimal, notional: Decimal) -> Option<Decimal> {
        if quantity.is_zero() {
            return Some(Decimal::ZERO);
        }
        let charge = quantity
            .checked_mul(self.per_unit)?
            .checked_add(notional.checked_mul(self.rate)?)?;
        Some(charge.max(self.minimum))
    }
}
