use ids::{EvidenceId, InstrumentId, StrategyTag};
use money::Price;
use orders::Scope;
use rust_decimal::Decimal;

/// One lot of a position adopted from outside. Its quantity is signed: positive for a long lot,
/// negative for a short one. Its cost is the record's own and is checked against nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdoptedLot {
    pub quantity: Decimal,
    pub cost: Price,
}

/// The positions an account already holds, for one instrument, as the opening of a book takes
/// them: its lots, oldest first, and the record that shows the holding. It changes the position
/// and its lots only: no cash, no realized profit, no order and no execution.
///
/// [`crate::Book::adopt`] checks it; the fields are what a record says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adoption {
    pub scope: Scope,
    pub instrument: InstrumentId,
    /// The record that shows the holding. It is the identity of the adoption.
    pub evidence: EvidenceId,
    /// The strategy that owns the position, when the record names one. The book keeps it with
    /// the identity; whether the strategy exists is for the caller to check.
    pub owner: Option<StrategyTag>,
    /// Oldest first, all of one sign.
    pub lots: Box<[AdoptedLot]>,
}

/// What a book did with an adoption it accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdoptionDisposition {
    Applied,
    /// The identical adoption was applied before, and the position still holds its lots.
    Duplicate,
}

/// What a book remembers of an applied adoption, to tell a redelivery from a conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdoptionRecord {
    pub evidence: EvidenceId,
    pub instrument: InstrumentId,
    pub owner: Option<StrategyTag>,
}
