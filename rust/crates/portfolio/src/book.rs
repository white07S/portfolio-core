use std::collections::{BTreeMap, HashMap};

use contracts::{ExecutionId, OrderSide};
use money::{arithmetic::exact_add, notional};
use rust_decimal::Decimal;

use crate::{ApplyError, Balance, Execution, InstrumentId, Position, Scope};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyOutcome {
    Applied,
    Duplicate,
}

/// One venue/account book. All state, including full deduplication records, must
/// be reconstructed by replay before accepting new events after a restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Book {
    pub(crate) scope: Scope,
    pub(crate) positions: BTreeMap<InstrumentId, Position>,
    pub(crate) cash: Vec<Balance>,
    pub(crate) executions: HashMap<ExecutionId, Execution>,
}

impl Book {
    /// Start flat with explicit opening cash. An empty list means zero cash.
    /// To adopt existing positions, replay their executions before live processing.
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
            executions: HashMap::new(),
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
    pub fn execution(&self, id: &ExecutionId) -> Option<&Execution> {
        self.executions.get(id)
    }

    /// Apply every actual fill, including partial, late and overfills, regardless
    /// of order status. Order quantity limits belong to `orders`, not accounting.
    /// All arithmetic and currency checks finish before any field changes.
    pub fn apply(&mut self, execution: &Execution) -> Result<ApplyOutcome, ApplyError> {
        if execution.scope != self.scope {
            return Err(ApplyError::ScopeMismatch);
        }
        if let Some(previous) = self.execution(&execution.fill.execution_id) {
            return if previous == execution {
                Ok(ApplyOutcome::Duplicate)
            } else {
                Err(ApplyError::ConflictingExecution)
            };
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
        // No fallible work below this point.
        if let Some(balance) = cash_index.and_then(|i| self.cash.get_mut(i)) {
            *balance = cash;
        } else {
            self.cash.push(cash);
        }
        self.positions.insert(execution.instrument.clone(), position);
        self.executions
            .insert(execution.fill.execution_id.clone(), execution.clone());
        Ok(ApplyOutcome::Applied)
    }
}
