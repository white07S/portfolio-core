use contracts::{ClientOrderId, OrderSide};
use ids::{InstrumentId, StrategyTag};
use money::{Currency, Notional, Price, Quantity, Size, notional};
use orders::Scope as AccountScope;

use crate::refusal::Refusal;
use crate::saved::{SavedReservation, SavedTerms};

/// A scope a limit or a usage window applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RiskScope {
    Node,
    Account(AccountScope),
    Strategy(StrategyTag),
    Instrument(InstrumentId),
}

/// Whose order it is: the account it trades in, the strategy that owns it and its instrument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Owner {
    pub account: AccountScope,
    pub strategy: StrategyTag,
    pub instrument: InstrumentId,
}

impl Owner {
    /// Whether the order counts toward `scope`.
    #[must_use]
    pub fn is_in(&self, scope: RiskScope) -> bool {
        match scope {
            RiskScope::Node => true,
            RiskScope::Account(account) => self.account == account,
            RiskScope::Strategy(strategy) => self.strategy == strategy,
            RiskScope::Instrument(instrument) => self.instrument == instrument,
        }
    }
}

/// The worst case of one order: what it can still fill and what that can cost.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Exposure {
    pub quantity: Size,
    /// `|price| × quantity`.
    pub notional: Notional,
    /// What a full fill pays out: `max(0, price × quantity)` for a buy, `max(0, -price × quantity)`
    /// for a sell, so a negative price creates no spending capacity.
    pub cash_debit: Notional,
}

impl Exposure {
    /// The larger of each component. Neither input is necessarily the larger overall.
    #[must_use]
    pub fn worst(self, other: Self) -> Self {
        Self {
            quantity: self.quantity.max(other.quantity),
            notional: self.notional.max(other.notional),
            cash_debit: self.cash_debit.max(other.cash_debit),
        }
    }
}

/// What an order may still fill, at what limit price. `None` is nothing left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Terms {
    remaining: Option<Quantity>,
    price: Price,
}

impl Terms {
    fn exposure(self, side: OrderSide) -> Result<Exposure, Refusal> {
        let Some(quantity) = self.remaining else {
            return Ok(Exposure::default());
        };
        let signed = notional(self.price, quantity);
        let magnitude = if signed < Notional::ZERO {
            Notional::ZERO.checked_sub(signed)?
        } else {
            signed
        };
        let cash_debit = match side {
            OrderSide::Buy => signed.max(Notional::ZERO),
            OrderSide::Sell if signed < Notional::ZERO => magnitude,
            OrderSide::Sell => Notional::ZERO,
        };
        Ok(Exposure {
            quantity: size_of(quantity)?,
            notional: magnitude,
            cash_debit,
        })
    }

    /// Shrink by a fill. A fill beyond what remains leaves nothing and returns the excess.
    fn fill(self, filled: Quantity) -> Result<(Self, Size), Refusal> {
        let (remaining, excess) = match self.remaining {
            Some(left) if filled < left => (Some(left.checked_sub(filled)?), Size::ZERO),
            Some(left) => (None, size_of(filled)?.checked_sub(size_of(left)?)?),
            None => (None, size_of(filled)?),
        };
        Ok((Self { remaining, ..self }, excess))
    }
}

pub(crate) fn size_of(quantity: Quantity) -> Result<Size, Refusal> {
    Ok(Size::from_decimal(quantity.to_decimal())?)
}

/// The order to hold capacity for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewReservation {
    pub order: ClientOrderId,
    pub owner: Owner,
    pub side: OrderSide,
    pub currency: Currency,
    pub quantity: Quantity,
    pub limit_price: Price,
}

/// The capacity one working order holds. Built and changed only by [`crate::RiskState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reservation {
    order: ClientOrderId,
    generation: u64,
    owner: Owner,
    side: OrderSide,
    currency: Currency,
    terms: Terms,
    /// The proposal of the one unresolved modification.
    proposed: Option<Terms>,
}

impl Reservation {
    pub(crate) fn new(new: &NewReservation, generation: u64) -> Self {
        Self {
            order: new.order,
            generation,
            owner: new.owner,
            side: new.side,
            currency: new.currency,
            terms: Terms {
                remaining: Some(new.quantity),
                price: new.limit_price,
            },
            proposed: None,
        }
    }

    #[must_use]
    pub fn order(&self) -> ClientOrderId {
        self.order
    }
    /// Unique among this partition's reservations over its whole life.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }
    #[must_use]
    pub fn owner(&self) -> &Owner {
        &self.owner
    }
    #[must_use]
    pub fn side(&self) -> OrderSide {
        self.side
    }
    #[must_use]
    pub fn currency(&self) -> Currency {
        self.currency
    }
    /// Whether it holds the whole of an order of `quantity` at `limit`, with nothing filled or
    /// being modified.
    pub(crate) fn held_for(&self, quantity: Quantity, limit: Price) -> bool {
        self.proposed.is_none() && self.terms.remaining == Some(quantity) && self.terms.price == limit
    }
    /// Whether a modification is unresolved.
    #[must_use]
    pub fn modify_pending(&self) -> bool {
        self.proposed.is_some()
    }

    /// What the order holds: the worse of the current and any proposed terms.
    pub fn held(&self) -> Result<Exposure, Refusal> {
        let current = self.terms.exposure(self.side)?;
        match self.proposed {
            Some(proposed) => Ok(current.worst(proposed.exposure(self.side)?)),
            None => Ok(current),
        }
    }

    /// The largest absolute limit price the order may still trade at: its current terms or the
    /// proposed ones.
    pub(crate) fn worst_limit(&self) -> rust_decimal::Decimal {
        let current = self.terms.price.to_decimal().abs();
        match self.proposed {
            Some(proposed) => current.max(proposed.price.to_decimal().abs()),
            None => current,
        }
    }

    pub(crate) fn begin_modify(&mut self, quantity: Quantity, limit_price: Price) -> Result<(), Refusal> {
        if self.proposed.is_some() {
            return Err(Refusal::ModifyPending);
        }
        let proposed = Terms {
            remaining: Some(quantity),
            price: limit_price,
        };
        proposed.exposure(self.side)?;
        self.proposed = Some(proposed);
        Ok(())
    }

    pub(crate) fn confirm_modify(&mut self) -> Result<(), Refusal> {
        self.terms = self.proposed.take().ok_or(Refusal::NoModifyPending)?;
        Ok(())
    }

    pub(crate) fn refuse_modify(&mut self) -> Result<(), Refusal> {
        self.proposed.take().map(|_| ()).ok_or(Refusal::NoModifyPending)
    }

    /// The reservation after a fill, and the part of the fill beyond what it held. Nothing
    /// changes here: the caller stores the result once everything else has succeeded.
    pub(crate) fn after_fill(&self, filled: Quantity) -> Result<(Self, Size), Refusal> {
        let (terms, excess) = self.terms.fill(filled)?;
        let proposed = match self.proposed {
            Some(proposed) => Some(proposed.fill(filled)?.0),
            None => None,
        };
        Ok((
            Self {
                terms,
                proposed,
                ..*self
            },
            excess,
        ))
    }
}

/// What a released reservation held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Released {
    pub generation: u64,
    pub held: Exposure,
}

impl Reservation {
    /// What the reservation holds, as plain data for a snapshot.
    #[must_use]
    pub fn saved(&self) -> SavedReservation {
        SavedReservation {
            order: self.order,
            generation: self.generation,
            owner: self.owner,
            side: self.side,
            currency: self.currency,
            terms: self.terms.saved(),
            proposed: self.proposed.map(Terms::saved),
        }
    }

    /// The reservation `saved` describes, if its terms have a worst case.
    pub(crate) fn from_saved(saved: &SavedReservation) -> Result<Self, Refusal> {
        let reservation = Self {
            order: saved.order,
            generation: saved.generation,
            owner: saved.owner,
            side: saved.side,
            currency: saved.currency,
            terms: Terms::from(saved.terms),
            proposed: saved.proposed.map(Terms::from),
        };
        reservation.held()?;
        Ok(reservation)
    }
}

impl Terms {
    fn saved(self) -> SavedTerms {
        SavedTerms {
            remaining: self.remaining,
            price: self.price,
        }
    }
}

impl From<SavedTerms> for Terms {
    fn from(saved: SavedTerms) -> Self {
        Self {
            remaining: saved.remaining,
            price: saved.price,
        }
    }
}
