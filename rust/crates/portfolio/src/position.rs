use std::collections::VecDeque;

use clock::Timestamp;
use contracts::OrderSide;
use money::{
    Currency, MoneyError, Price,
    arithmetic::{exact_add, exact_mul, exact_sub},
};
use rust_decimal::Decimal;

use orders::Execution;

use crate::{ApplyError, Balance, Capacity};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Lot {
    quantity: Decimal,
    price: Price,
    opened_at: Option<Timestamp>,
}

/// One net position, with FIFO cost basis and realized profit. Long quantities and
/// basis are positive, short quantities and basis negative (negative prices can
/// reverse the basis sign). Lot order is the order in which fills were accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Position {
    quantity: Decimal,
    basis: Balance,
    realized: Balance,
    /// Whether a fill has been booked on this position, as opposed to adoptions alone.
    filled: bool,
    lots: VecDeque<Lot>,
}

/// What one fill does to a position, worked out before anything is written.
pub(crate) struct Change {
    quantity: Decimal,
    basis: Balance,
    realized: Balance,
    /// Oldest lots the fill closes in full.
    closed: usize,
    /// The new quantity of the oldest remaining lot, if the fill closes only part of it.
    reduced: Option<Decimal>,
    opened: Option<Lot>,
    /// Open lots once the change is made.
    pub(crate) lots: usize,
}

impl Position {
    /// A flat position that keeps its lots in `lots`, which must be empty.
    pub(crate) fn flat(currency: Currency, lots: VecDeque<Lot>) -> Self {
        Self {
            quantity: Decimal::ZERO,
            basis: Balance::new(Decimal::ZERO, currency),
            realized: Balance::new(Decimal::ZERO, currency),
            filled: false,
            lots,
        }
    }

    pub fn quantity(&self) -> Decimal {
        self.quantity
    }
    pub fn cost_basis(&self) -> Balance {
        self.basis
    }
    pub fn realized_profit(&self) -> Balance {
        self.realized
    }
    /// Whether a fill has been booked on this position. Adoptions alone leave it false.
    pub fn filled(&self) -> bool {
        self.filled
    }
    /// How many FIFO lots are open, out of [`crate::Limits::lots_per_position`].
    pub fn open_lots(&self) -> usize {
        self.lots.len()
    }
    /// Open lots in booking order, each with its unsigned quantity, opening price and
    /// opening time (`None` when the adoption record omitted it).
    pub fn lots(&self) -> impl ExactSizeIterator<Item = (Decimal, Price, Option<Timestamp>)> + Clone {
        self.lots
            .iter()
            .map(|lot| (lot.quantity, lot.price, lot.opened_at))
    }

    /// Whether the position holds the lots of `adopted`, oldest first and of one sign, from its
    /// lot number `first` on; later lots may follow.
    pub(crate) fn holds(
        &self,
        first: usize,
        adopted: impl ExactSizeIterator<Item = crate::AdoptedLot>,
    ) -> bool {
        self.lots.len() >= first.saturating_add(adopted.len())
            && self.lots.iter().skip(first).zip(adopted).all(|(lot, adopted)| {
                lot.price == adopted.cost
                    && lot.opened_at == adopted.opened_at
                    && lot.quantity == adopted.quantity.abs()
                    && self.quantity.is_sign_negative() == adopted.quantity.is_sign_negative()
            })
    }

    /// The cost basis of a position of `quantity` held in `lots`, refusing lots that are not
    /// positive or do not add up to the quantity, and more than `limit` of them.
    pub(crate) fn basis_of(
        quantity: Decimal,
        lots: impl IntoIterator<Item = (Decimal, Price, Option<Timestamp>)>,
        limit: usize,
    ) -> Result<Decimal, ApplyError> {
        let direction = if quantity.is_sign_negative() {
            Decimal::NEGATIVE_ONE
        } else {
            Decimal::ONE
        };
        let mut held = Decimal::ZERO;
        let mut basis = Decimal::ZERO;
        for (index, (lot, price, _)) in lots.into_iter().enumerate() {
            if index >= limit {
                return Err(ApplyError::CapacityReached(Capacity::Lots));
            }
            if lot <= Decimal::ZERO {
                return Err(ApplyError::BrokenState);
            }
            held = exact_add(held, lot)?;
            basis = exact_add(basis, exact_mul(direction, exact_mul(price.to_decimal(), lot)?)?)?;
        }
        if held == quantity.abs() {
            Ok(basis)
        } else {
            Err(ApplyError::BrokenState)
        }
    }

    /// Replace this position with one whose rules [`Self::basis_of`] has checked, keeping its
    /// own lot storage.
    pub(crate) fn restore(
        &mut self,
        quantity: Decimal,
        basis: Balance,
        realized: Balance,
        filled: bool,
        lots: impl IntoIterator<Item = (Decimal, Price, Option<Timestamp>)>,
    ) {
        self.realized = realized;
        self.filled = filled;
        self.lots.clear();
        self.append(quantity, basis, lots);
    }

    /// Add lots, which [`Self::basis_of`] has checked, after the ones held, keeping the realized
    /// profit.
    pub(crate) fn append(
        &mut self,
        quantity: Decimal,
        basis: Balance,
        lots: impl IntoIterator<Item = (Decimal, Price, Option<Timestamp>)>,
    ) {
        self.quantity = quantity;
        self.basis = basis;
        self.lots
            .extend(lots.into_iter().map(|(quantity, price, opened_at)| Lot {
                quantity,
                price,
                opened_at,
            }));
    }

    /// Replace this position with `source`, keeping its own lot storage.
    pub(crate) fn copy_from(&mut self, source: &Self) {
        self.quantity = source.quantity;
        self.basis = source.basis;
        self.realized = source.realized;
        self.filled = source.filled;
        self.lots.clear();
        self.lots.extend(source.lots.iter().copied());
    }

    /// The lot storage, emptied.
    pub(crate) fn into_lots(mut self) -> VecDeque<Lot> {
        self.lots.clear();
        self.lots
    }

    // Reads only: the book commits the change once cash and capacity also pass.
    pub(crate) fn plan(&self, execution: &Execution) -> Result<Change, MoneyError> {
        self.basis.check_currency(execution.currency)?;
        let direction = match execution.side {
            OrderSide::Buy => Decimal::ONE,
            OrderSide::Sell => Decimal::NEGATIVE_ONE,
        };
        let mut remaining = execution.fill.quantity.to_decimal();
        let quantity = exact_add(self.quantity, exact_mul(direction, remaining)?)?;
        let mut basis = self.basis;
        let mut realized = self.realized;
        let mut full = 0_usize;
        let mut reduced = None;
        if !self.quantity.is_zero() && self.quantity.is_sign_negative() != direction.is_sign_negative() {
            for lot in &self.lots {
                let closed = remaining.min(lot.quantity);
                let left = exact_sub(lot.quantity, closed)?;
                remaining = exact_sub(remaining, closed)?;
                let removed = exact_mul(-direction, exact_mul(lot.price.to_decimal(), closed)?)?;
                basis.amount = exact_sub(basis.amount, removed)?;
                let proceeds = exact_mul(-direction, exact_mul(execution.fill.price.to_decimal(), closed)?)?;
                realized.amount = exact_add(realized.amount, exact_sub(proceeds, removed)?)?;
                if left.is_zero() {
                    full = full.saturating_add(1);
                } else {
                    reduced = Some(left);
                }
                if remaining.is_zero() {
                    break;
                }
            }
        }
        let mut opened = None;
        if !remaining.is_zero() {
            basis.amount = exact_add(
                basis.amount,
                exact_mul(
                    direction,
                    exact_mul(execution.fill.price.to_decimal(), remaining)?,
                )?,
            )?;
            opened = Some(Lot {
                quantity: remaining,
                price: execution.fill.price,
                opened_at: Some(execution.fill.executed_at),
            });
        }
        Ok(Change {
            quantity,
            basis,
            realized,
            closed: full,
            reduced,
            opened,
            lots: self
                .lots
                .len()
                .saturating_sub(full)
                .saturating_add(usize::from(opened.is_some())),
        })
    }

    /// Make a change planned from this position. The caller has checked that its lots fit.
    pub(crate) fn commit(&mut self, change: Change) {
        self.quantity = change.quantity;
        self.basis = change.basis;
        self.realized = change.realized;
        self.filled = true;
        self.lots.drain(..change.closed);
        if let (Some(left), Some(lot)) = (change.reduced, self.lots.front_mut()) {
            lot.quantity = left;
        }
        if let Some(lot) = change.opened {
            self.lots.push_back(lot);
        }
    }
}
