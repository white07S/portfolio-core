#![doc = include_str!("../README.md")]

mod book;
mod position;
mod reconcile;

pub use book::{ApplyOutcome, Book};
pub use position::Position;
pub use reconcile::{
    Difference, ForeignPolicy, Reconciliation, Report, ReportedPosition, Snapshot, SnapshotError,
};

use money::{Currency, MoneyError};
use rust_decimal::Decimal;

/// Currency-aware, unrounded accounting balance. Use `Money::settle` only at the
/// application's settlement boundary; fills are never rounded independently here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Balance {
    amount: Decimal,
    currency: Currency,
}

impl Balance {
    pub fn new(amount: Decimal, currency: Currency) -> Self {
        Self { amount, currency }
    }
    pub fn amount(self) -> Decimal {
        self.amount
    }
    pub fn currency(self) -> Currency {
        self.currency
    }

    fn check_currency(self, currency: Currency) -> Result<(), MoneyError> {
        if self.currency == currency {
            Ok(())
        } else {
            Err(MoneyError::CurrencyMismatch {
                left: self.currency,
                right: currency,
            })
        }
    }
}

/// A failed application never changes the book. Drop the `NewExecution` uncommitted.
/// Retain the input and this error in the caller's unapplied event log, and reconcile.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApplyError {
    #[error("execution belongs to a different venue/account")]
    ScopeMismatch,
    #[error(transparent)]
    Arithmetic(#[from] MoneyError),
    #[error("duplicate opening cash currency")]
    DuplicateCurrency,
}
