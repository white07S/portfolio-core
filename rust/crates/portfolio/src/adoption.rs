use ids::{EvidenceId, InstrumentId, StrategyTag};
use money::Price;
use orders::Scope;
use rust_decimal::Decimal;

use crate::ApplyError;

/// One lot of a position adopted from outside. Its quantity is signed: positive for a long lot,
/// negative for a short one. Its cost is the record's own and is checked against nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdoptedLot {
    pub quantity: Decimal,
    pub cost: Price,
}

/// The most lots one [`Adoption`] carries. An accounting input is a fixed-size message, so the
/// lots are held inline; an instrument held in more lots is adopted in several steps, since
/// merging lots cannot always keep the cost basis exact.
pub const MAX_ADOPTED_LOTS: usize = 7;

/// The positions an account already holds, for one instrument, as the opening of a book takes
/// them: its lots, oldest first, and the record that shows the holding. An instrument held in more
/// than [`MAX_ADOPTED_LOTS`] lots is adopted by several adoptions, each with its own evidence,
/// oldest lots first. It changes the position
/// and its lots only: no cash, no realized profit, no order and no execution.
///
/// It has a fixed size and is `Copy`, like every other input. [`Book::adopt`] checks it against
/// the instrument's rules; [`Adoption::new`] only that it has between one and
/// [`MAX_ADOPTED_LOTS`] lots.
///
/// [`Book::adopt`]: crate::Book::adopt
#[derive(Debug, Clone, Copy)]
pub struct Adoption {
    scope: Scope,
    instrument: InstrumentId,
    evidence: EvidenceId,
    owner: Option<StrategyTag>,
    /// The first `count` are the lots; the others repeat the first, so that the array is whole.
    lots: [AdoptedLot; MAX_ADOPTED_LOTS],
    count: u8,
}

impl Adoption {
    /// `lots` are oldest first, all of one sign. The strategy `owner` owns the position, when the
    /// record names one. No lots, or more than [`MAX_ADOPTED_LOTS`], is
    /// [`ApplyError::InvalidAdoption`].
    pub fn new(
        scope: Scope,
        instrument: InstrumentId,
        evidence: EvidenceId,
        owner: Option<StrategyTag>,
        lots: &[AdoptedLot],
    ) -> Result<Self, ApplyError> {
        let first = *lots.first().ok_or(ApplyError::InvalidAdoption)?;
        let count = u8::try_from(lots.len()).map_err(|_| ApplyError::InvalidAdoption)?;
        if lots.len() > MAX_ADOPTED_LOTS {
            return Err(ApplyError::InvalidAdoption);
        }
        // A quantity is kept in its normal form, as the journal writes it: exact arithmetic
        // depends on the scale, so a replay must see what the live turn saw.
        let mut held = [first; MAX_ADOPTED_LOTS];
        for (slot, lot) in held.iter_mut().zip(lots) {
            *slot = AdoptedLot {
                quantity: lot.quantity.normalize(),
                cost: lot.cost,
            };
        }
        Ok(Self {
            scope,
            instrument,
            evidence,
            owner,
            lots: held,
            count,
        })
    }

    pub fn scope(&self) -> &Scope {
        &self.scope
    }
    pub fn instrument(&self) -> InstrumentId {
        self.instrument
    }
    /// The record that shows the holding. It is the identity of the adoption.
    pub fn evidence(&self) -> EvidenceId {
        self.evidence
    }
    pub fn owner(&self) -> Option<StrategyTag> {
        self.owner
    }
    /// Oldest first.
    pub fn lots(&self) -> &[AdoptedLot] {
        self.lots.get(..usize::from(self.count)).unwrap_or_default()
    }
}

impl PartialEq for Adoption {
    fn eq(&self, other: &Self) -> bool {
        self.scope == other.scope
            && self.instrument == other.instrument
            && self.evidence == other.evidence
            && self.owner == other.owner
            && self.lots() == other.lots()
    }
}

impl Eq for Adoption {}

/// What a book did with an adoption it accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdoptionDisposition {
    Applied,
    /// The identical adoption was applied before, and the position still holds its lots where it
    /// put them.
    Duplicate,
}

/// What a book remembers of an applied adoption, to tell a redelivery from a conflict: which lots
/// of the instrument's position are its own. An instrument may be adopted by several adoptions,
/// each appending its lots after those already adopted, so `first` is the number of lots the
/// position held before this one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdoptionRecord {
    pub evidence: EvidenceId,
    pub instrument: InstrumentId,
    pub owner: Option<StrategyTag>,
    /// Index, oldest first, of the adoption's first lot in the position.
    pub first: usize,
    /// How many lots the adoption carried.
    pub count: usize,
}
