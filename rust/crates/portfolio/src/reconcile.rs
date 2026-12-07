use std::collections::{BTreeMap, HashSet};

use money::Currency;
use rust_decimal::Decimal;

use ids::InstrumentId;

use orders::{Execution, ExecutionLedger, Scope};

use crate::{Balance, Book};

/// One row of an explicit venue position report. Quantity is signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportedPosition {
    pub instrument: InstrumentId,
    pub quantity: Decimal,
    pub currency: Currency,
}

/// Complete positions and cash for one scope, plus a caller-selected execution window.
/// Missing rows mean zero only in this explicitly complete report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    scope: Scope,
    positions: BTreeMap<InstrumentId, ReportedPosition>,
    cash: Vec<Balance>,
    executions: Vec<Execution>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SnapshotError {
    #[error("duplicate instrument in position report")]
    DuplicatePosition,
    #[error("duplicate currency code in cash report")]
    DuplicateCurrency,
    #[error("duplicate execution identity in report")]
    DuplicateExecution,
    #[error("report belongs to a different venue/account")]
    ScopeMismatch,
    #[error("currency code has inconsistent definitions in report")]
    CurrencyMismatch,
}

impl Snapshot {
    /// Call only after the venue explicitly marks BOTH positions and cash complete.
    /// The caller must align the report's cutoff with the book; no clock is read here.
    pub fn new(
        scope: Scope,
        positions: Vec<ReportedPosition>,
        cash: Vec<Balance>,
        executions: Vec<Execution>,
    ) -> Result<Self, SnapshotError> {
        let mut rows = BTreeMap::new();
        let mut currencies = BTreeMap::new();
        let mut record_currency = |currency: Currency| {
            if currencies
                .insert(currency.code().to_owned(), currency)
                .is_some_and(|old| old != currency)
            {
                Err(SnapshotError::CurrencyMismatch)
            } else {
                Ok(())
            }
        };
        for row in positions {
            record_currency(row.currency)?;
            if rows.insert(row.instrument, row).is_some() {
                return Err(SnapshotError::DuplicatePosition);
            }
        }
        let mut codes = HashSet::new();
        for balance in &cash {
            if !codes.insert(balance.currency().code().to_owned()) {
                return Err(SnapshotError::DuplicateCurrency);
            }
            record_currency(balance.currency())?;
        }
        let mut ids = HashSet::new();
        for execution in &executions {
            if execution.scope != scope {
                return Err(SnapshotError::ScopeMismatch);
            }
            record_currency(execution.currency)?;
            if !ids.insert(&execution.fill.execution_id) {
                return Err(SnapshotError::DuplicateExecution);
            }
        }
        Ok(Self {
            scope,
            positions: rows,
            cash,
            executions,
        })
    }
}

/// Only an explicit complete response can establish agreement.
#[derive(Debug, Clone, Copy)]
pub enum Report<'a> {
    Missing,
    Incomplete,
    Complete(&'a Snapshot),
}

/// Exception hook for executions absent from the ledger. Cannot change
/// balances, hide differences, or override a conflicting known id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ForeignPolicy {
    #[default]
    Foreign,
    /// Outside the caller's accounting scope; returned separately for audit.
    Excluded,
    /// Already accounted for outside retained history. Requires durable evidence
    /// from the caller; returned separately and never applied here.
    PreAdopted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Difference {
    Position {
        instrument: InstrumentId,
        book: Decimal,
        venue: Decimal,
    },
    Cash {
        currency: Currency,
        book: Decimal,
        venue: Decimal,
    },
    PositionCurrency {
        instrument: InstrumentId,
        book: Currency,
        venue: Currency,
    },
    CashCurrency {
        book: Currency,
        venue: Currency,
    },
    ConflictingExecution {
        book: Box<Execution>,
        venue: Box<Execution>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reconciliation {
    Missing,
    Incomplete,
    Compared {
        differences: Vec<Difference>,
        foreign_executions: Vec<Execution>,
        excluded: Vec<Execution>,
        pre_adopted: Vec<Execution>,
    },
}

impl Reconciliation {
    /// Unknown state, a mismatch or a foreign execution must block new exposure.
    pub fn is_reconciled(&self) -> bool {
        match self {
            Self::Missing | Self::Incomplete => false,
            Self::Compared {
                differences,
                foreign_executions,
                ..
            } => differences.is_empty() && foreign_executions.is_empty(),
        }
    }
}

impl Book {
    /// Compare without mutation. Reported executions are looked up in `ledger`; by default
    /// every one it does not hold is foreign, including one it has dropped as older than its
    /// retention horizon.
    pub fn reconcile(
        &self,
        ledger: &ExecutionLedger,
        report: Report<'_>,
    ) -> Result<Reconciliation, SnapshotError> {
        self.reconcile_with(ledger, report, |_| ForeignPolicy::Foreign)
    }

    /// Policy is called only for otherwise foreign executions. Persist its decisions
    /// with the report if reconciliation must be reproduced during recovery.
    pub fn reconcile_with(
        &self,
        ledger: &ExecutionLedger,
        report: Report<'_>,
        policy: impl Fn(&Execution) -> ForeignPolicy,
    ) -> Result<Reconciliation, SnapshotError> {
        let snapshot = match report {
            Report::Missing => return Ok(Reconciliation::Missing),
            Report::Incomplete => return Ok(Reconciliation::Incomplete),
            Report::Complete(snapshot) => snapshot,
        };
        if snapshot.scope != self.scope {
            return Err(SnapshotError::ScopeMismatch);
        }
        let mut differences = Vec::new();
        for (instrument, position) in &self.positions {
            let row = snapshot.positions.get(instrument);
            let venue = row.map_or(Decimal::ZERO, |r| r.quantity);
            if position.quantity() != venue {
                differences.push(Difference::Position {
                    instrument: *instrument,
                    book: position.quantity(),
                    venue,
                });
            }
            if let Some(row) = row
                && position.cost_basis().currency() != row.currency
            {
                differences.push(Difference::PositionCurrency {
                    instrument: *instrument,
                    book: position.cost_basis().currency(),
                    venue: row.currency,
                });
            }
        }
        for (instrument, row) in &snapshot.positions {
            if !self.positions.contains_key(instrument) && !row.quantity.is_zero() {
                differences.push(Difference::Position {
                    instrument: *instrument,
                    book: Decimal::ZERO,
                    venue: row.quantity,
                });
            }
        }
        for balance in &self.cash {
            let row = snapshot
                .cash
                .iter()
                .find(|r| r.currency().code() == balance.currency().code());
            let venue = row.map_or(Decimal::ZERO, |r| r.amount());
            if balance.amount() != venue {
                differences.push(Difference::Cash {
                    currency: balance.currency(),
                    book: balance.amount(),
                    venue,
                });
            }
            if let Some(row) = row
                && balance.currency() != row.currency()
            {
                differences.push(Difference::CashCurrency {
                    book: balance.currency(),
                    venue: row.currency(),
                });
            }
        }
        for row in &snapshot.cash {
            if !self
                .cash
                .iter()
                .any(|b| b.currency().code() == row.currency().code())
                && !row.amount().is_zero()
            {
                differences.push(Difference::Cash {
                    currency: row.currency(),
                    book: Decimal::ZERO,
                    venue: row.amount(),
                });
            }
        }
        let mut foreign_executions = Vec::new();
        let mut excluded = Vec::new();
        let mut pre_adopted = Vec::new();
        for execution in &snapshot.executions {
            match ledger.get(&execution.scope, &execution.fill.execution_id) {
                Some(previous) if previous != execution => {
                    differences.push(Difference::ConflictingExecution {
                        book: Box::new(previous.clone()),
                        venue: Box::new(execution.clone()),
                    })
                }
                Some(_) => {}
                None => match policy(execution) {
                    ForeignPolicy::Foreign => foreign_executions.push(execution.clone()),
                    ForeignPolicy::Excluded => excluded.push(execution.clone()),
                    ForeignPolicy::PreAdopted => pre_adopted.push(execution.clone()),
                },
            }
        }
        Ok(Reconciliation::Compared {
            differences,
            foreign_executions,
            excluded,
            pre_adopted,
        })
    }
}
