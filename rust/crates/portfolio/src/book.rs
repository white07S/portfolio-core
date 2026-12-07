use std::collections::BTreeMap;

use contracts::OrderSide;
use money::{arithmetic::exact_add, notional};
use rust_decimal::Decimal;

use ids::InstrumentId;

use orders::{Booking, FillBook, Scope};

use crate::{ApplyError, Balance, Position};

/// One venue/account book. Its state must be reconstructed by replay before accepting new
/// events after a restart. It keeps no execution ids: `orders::ExecutionLedger` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Book {
    pub(crate) scope: Scope,
    pub(crate) positions: BTreeMap<InstrumentId, Position>,
    pub(crate) cash: Vec<Balance>,
}

impl Book {
    /// Start flat with explicit opening cash. An empty list means zero cash.
    /// To adopt existing positions, replay their executions, with their orders, before live
    /// processing.
    pub fn new(scope: Scope, opening_cash: Vec<Balance>) -> Result<Self, ApplyError> {
        for (index, balance) in opening_cash.iter().enumerate() {
            if opening_cash
                .iter()
                .take(index)
                .any(|b| b.currency().code() == balance.currency().code())
            {
                return Err(ApplyError::DuplicateCurrency);
            }
        }
        Ok(Self {
            scope,
            positions: BTreeMap::new(),
            cash: opening_cash,
        })
    }

    pub fn scope(&self) -> &Scope {
        &self.scope
    }
    pub fn positions(&self) -> &BTreeMap<InstrumentId, Position> {
        &self.positions
    }
    pub fn cash(&self) -> &[Balance] {
        &self.cash
    }
}

/// Every actual fill counts, including partial, late and overfills. Order quantity limits
/// belong to `orders`, not accounting.
impl FillBook for Book {
    type Error = ApplyError;

    /// All arithmetic and currency checks come before the first write, so a refusal changes
    /// nothing.
    fn book(&mut self, booking: Booking<'_>) -> Result<(), ApplyError> {
        let execution = booking.execution();
        if execution.scope != self.scope {
            return Err(ApplyError::ScopeMismatch);
        }
        let cash_index = self
            .cash
            .iter()
            .position(|b| b.currency().code() == execution.currency.code());
        let previous_cash = match cash_index.and_then(|i| self.cash.get(i)) {
            Some(balance) => {
                balance.check_currency(execution.currency)?;
                balance.amount()
            }
            None => Decimal::ZERO,
        };
        let amount = notional(execution.fill.price, execution.fill.quantity).to_decimal()?;
        let delta = match execution.side {
            OrderSide::Buy => -amount,
            OrderSide::Sell => amount,
        };
        let cash = Balance::new(exact_add(previous_cash, delta)?, execution.currency);
        let position = self
            .positions
            .get(&execution.instrument)
            .cloned()
            .unwrap_or_else(|| Position::flat(execution.currency))
            .after(execution)?;
        if let Some(balance) = cash_index.and_then(|i| self.cash.get_mut(i)) {
            *balance = cash;
        } else {
            self.cash.push(cash);
        }
        self.positions.insert(execution.instrument, position);
        Ok(())
    }
}
