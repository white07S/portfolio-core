#![doc = include_str!("../README.md")]

mod adoption;
mod book;
mod change;
mod conversion;
mod fee;
mod movement;
mod position;
mod reconcile;

pub use adoption::{AdoptedLot, Adoption, AdoptionDisposition, AdoptionRecord, MAX_ADOPTED_LOTS};
pub use book::{Book, Limits, RestoredAccounting, RestoredFee, RestoredPosition, RestoredWaiting};
pub use change::{ConversionChange, ConversionLeg, FeeChange, MovementChange};
pub use conversion::CashConversion;
pub use fee::{ExecutionConfirmation, ExecutionFee, FeeDisposition, FeeStatus, WaitingFee};
pub use movement::{CashMovement, MovementDisposition, MovementKind, MovementTotals};
pub use position::Position;
pub use reconcile::ComparisonStage;
pub use reconcile::{
    Comparison, Difference, Finding, ForeignPolicy, LeftOut, Progress, Reconciliation, Report,
    ReportedPosition, SavedComparison, Snapshot, SnapshotError, Unattributed,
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

/// Which of a book's [`Limits`] a refused change would exceed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capacity {
    Positions,
    Lots,
    Currencies,
    /// Fees, movements and conversions remembered: [`Limits::accounting_identities`].
    AccountingIdentities,
    /// Fees waiting for their execution: [`Limits::waiting_fees`].
    WaitingFees,
}

/// Why a book cannot be opened or refuses a fill. A refusal changes nothing. Retain the input
/// and this error in the caller's unapplied event log, and reconcile.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApplyError {
    #[error("execution belongs to a different venue/account")]
    ScopeMismatch,
    #[error(transparent)]
    Arithmetic(#[from] MoneyError),
    #[error("duplicate opening cash currency")]
    DuplicateCurrency,
    #[error("a fee amount must not be negative")]
    InvalidFee,
    /// The lots of an adoption are none, are zero, mix long and short, or are off the instrument's
    /// lot grid; or a further adoption of an instrument has another sign or owner than the ones
    /// before it.
    #[error("an adoption's lots are not valid for the instrument")]
    InvalidAdoption,
    /// An adoption needs an instrument that has no position, or one made by adoptions alone: not
    /// one that was opened by a fill, or opened and closed again.
    #[error("the book holds a position of the instrument that adoptions did not make")]
    PositionHeld,
    #[error("a cash movement is zero or its sign does not fit its kind")]
    InvalidCashMovement,
    #[error("a conversion sells one currency and buys another, each a nonzero amount of the right sign")]
    InvalidConversion,
    /// A conversion names a currency the book holds no cash balance of.
    #[error("the book holds no cash in a currency of the conversion")]
    CurrencyNotHeld,
    /// The input is dated after `now`. Submit it again once it is effective.
    #[error("the input is not yet effective")]
    NotEffective,
    /// Same id, different contents. The original stands. Halt and reconcile.
    #[error("an id was reused with different contents")]
    AccountingConflict,
    #[error("the confirmation names another execution or scope than the fee")]
    AssociationMismatch,
    #[error("a book cannot wait for more fees than it remembers")]
    WaitingFeesExceedIdentities,
    /// A waiting entry has no fee record: the book was corrupted. Halt.
    #[error("the book's fee tables disagree")]
    BrokenState,
    #[error("every limit of a book must be above zero")]
    ZeroCapacity,
    #[error("the memory for the book's limits cannot be reserved")]
    CapacityTooLarge,
    /// Halt and reconcile. Nothing is evicted or merged to make room.
    #[error("the book has no room left: {0:?}")]
    CapacityReached(Capacity),
}
