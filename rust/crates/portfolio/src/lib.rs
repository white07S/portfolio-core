#![doc = include_str!("../README.md")]

mod book;
mod position;
mod reconcile;

pub use book::{ApplyOutcome, Book};
pub use position::Position;
pub use reconcile::{
    Difference, ForeignPolicy, Reconciliation, Report, ReportedPosition, Snapshot, SnapshotError,
};

use contracts::{ClientOrderId, InvalidName, OrderSide, Source};
use money::{Currency, MoneyError};
use orders::Fill;
use rust_decimal::Decimal;

/// The venue and account in which execution ids are unique. Neither may be empty;
/// both use the visible ASCII name rules from `contracts`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Scope {
    venue: Source,
    account: Source,
}

impl Scope {
    pub fn new(venue: impl Into<String>, account: impl Into<String>) -> Result<Self, InvalidName> {
        Ok(Self {
            venue: Source::new(venue)?,
            account: Source::new(account)?,
        })
    }

    pub fn venue(&self) -> &str {
        self.venue.as_str()
    }
    pub fn account(&self) -> &str {
        self.account.as_str()
    }
}

/// A canonical instrument name within a venue, validated with `contracts`' name rules.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InstrumentId(String);

impl InstrumentId {
    pub fn new(raw: impl Into<String>) -> Result<Self, InvalidName> {
        Ok(Self(Source::new(raw)?.into()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A fill plus the context the order's caller supplies. The deduplication key is
/// `(scope.venue, scope.account, fill.execution_id)`, independent of order and instrument.
/// If a venue reuses trade ids per day or instrument, the adapter must encode that
/// additional scope into `ExecutionId` before constructing this record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Execution {
    pub scope: Scope,
    pub instrument: InstrumentId,
    pub client_order_id: ClientOrderId,
    pub side: OrderSide,
    pub fill: Fill,
    pub currency: Currency,
}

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

/// A failed application never changes the book or consumes the execution id.
/// Retain the input and this error in the caller's unapplied event log, and reconcile.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApplyError {
    #[error("execution belongs to a different venue/account")]
    ScopeMismatch,
    #[error("execution id was already applied with different contents")]
    ConflictingExecution,
    #[error(transparent)]
    Arithmetic(#[from] MoneyError),
    #[error("duplicate opening cash currency")]
    DuplicateCurrency,
}
