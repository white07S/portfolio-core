use std::collections::VecDeque;

use contracts::OrderSide;
use money::{arithmetic::exact_add, notional};
use rust_decimal::Decimal;

use ids::InstrumentId;

use orders::{Booking, FillBook, Scope};

use crate::position::Lot;
use crate::{ApplyError, Balance, Capacity, Position};

/// The most a [`Book`] holds, set when it is built. Every limit is required and above zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Instruments with a position. A position that returns to flat keeps its place, because
    /// it holds the realized profit.
    pub positions: usize,
    /// Open FIFO lots in each position.
    pub lots_per_position: usize,
    /// Cash currencies, those of the opening cash included.
    pub currencies: usize,
}

/// One venue/account book. Its state must be reconstructed by replay before accepting new
/// events after a restart. It keeps no execution ids: `orders::ExecutionLedger` does.
///
/// All its storage is reserved when it is built, so booking a fill and [`Book::copy_from`] do
/// not allocate. A clone reserves the same storage again.
#[derive(Debug)]
pub struct Book {
    pub(crate) scope: Scope,
    limits: Limits,
    /// Sorted by instrument.
    positions: Vec<(InstrumentId, Position)>,
    /// Lot storage for the positions not yet opened.
    spare: Vec<VecDeque<Lot>>,
    pub(crate) cash: Vec<Balance>,
}

impl Book {
    /// Start flat with explicit opening cash, reserving room for `limits`. An empty list means
    /// zero cash. To adopt existing positions, replay their executions, with their orders,
    /// before live processing.
    pub fn new(scope: Scope, limits: Limits, opening_cash: Vec<Balance>) -> Result<Self, ApplyError> {
        for (index, balance) in opening_cash.iter().enumerate() {
            if opening_cash
                .iter()
                .take(index)
                .any(|b| b.currency().code() == balance.currency().code())
            {
                return Err(ApplyError::DuplicateCurrency);
            }
        }
        let mut book = Self::reserve(scope, limits)?;
        if opening_cash.len() > limits.currencies {
            return Err(ApplyError::CapacityReached(Capacity::Currencies));
        }
        book.cash.extend(opening_cash);
        Ok(book)
    }

    /// An empty book with all its storage.
    fn reserve(scope: Scope, limits: Limits) -> Result<Self, ApplyError> {
        let Limits {
            positions,
            lots_per_position,
            currencies,
        } = limits;
        if positions == 0 || lots_per_position == 0 || currencies == 0 {
            return Err(ApplyError::ZeroCapacity);
        }
        // Refuse a total no address space holds before reserving it piece by piece.
        positions
            .checked_mul(lots_per_position)
            .and_then(|lots| lots.checked_mul(size_of::<Lot>()))
            .filter(|bytes| isize::try_from(*bytes).is_ok())
            .ok_or(ApplyError::CapacityTooLarge)?;
        let mut book = Self {
            scope,
            limits,
            positions: Vec::new(),
            spare: Vec::new(),
            cash: Vec::new(),
        };
        let too_large = |_| ApplyError::CapacityTooLarge;
        book.positions.try_reserve_exact(positions).map_err(too_large)?;
        book.spare.try_reserve_exact(positions).map_err(too_large)?;
        book.cash.try_reserve_exact(currencies).map_err(too_large)?;
        for _ in 0..positions {
            let mut lots = VecDeque::new();
            lots.try_reserve_exact(lots_per_position).map_err(too_large)?;
            book.spare.push(lots);
        }
        Ok(book)
    }

    /// Replace this state with `source`, which must have been built with the same limits.
    /// Does not allocate.
    pub fn copy_from(&mut self, source: &Self) {
        debug_assert_eq!(self.limits, source.limits);
        self.scope = source.scope;
        self.spare
            .extend(self.positions.drain(..).map(|(_, position)| position.into_lots()));
        for (instrument, position) in &source.positions {
            // Equal limits leave a spare for every position of the source.
            let lots = self.spare.pop().unwrap_or_default();
            let mut copy = Position::flat(position.cost_basis().currency(), lots);
            copy.copy_from(position);
            self.positions.push((*instrument, copy));
        }
        self.cash.clear();
        self.cash.extend_from_slice(&source.cash);
    }

    pub fn scope(&self) -> &Scope {
        &self.scope
    }
    pub fn limits(&self) -> Limits {
        self.limits
    }
    /// Every position, in instrument order.
    pub fn positions(&self) -> impl ExactSizeIterator<Item = (InstrumentId, &Position)> {
        self.positions
            .iter()
            .map(|(instrument, position)| (*instrument, position))
    }
    pub fn position(&self, instrument: &InstrumentId) -> Option<&Position> {
        let index = self.find(instrument).ok()?;
        self.positions.get(index).map(|(_, position)| position)
    }
    pub fn cash(&self) -> &[Balance] {
        &self.cash
    }

    /// Where `instrument` is, or where it would be inserted.
    fn find(&self, instrument: &InstrumentId) -> Result<usize, usize> {
        self.positions.binary_search_by(|(held, _)| held.cmp(instrument))
    }
}

impl Clone for Book {
    /// Reserves the full limits again; like other clones it aborts if memory runs out. To
    /// reuse a book's storage, call [`Book::copy_from`].
    fn clone(&self) -> Self {
        let mut spare = Vec::with_capacity(self.limits.positions);
        spare.resize_with(self.limits.positions, || {
            VecDeque::with_capacity(self.limits.lots_per_position)
        });
        let mut book = Self {
            scope: self.scope,
            limits: self.limits,
            positions: Vec::with_capacity(self.limits.positions),
            spare,
            cash: Vec::with_capacity(self.limits.currencies),
        };
        book.copy_from(self);
        book
    }
}

/// Books are equal when their scope, limits and accounting state are.
impl PartialEq for Book {
    fn eq(&self, other: &Self) -> bool {
        self.scope == other.scope
            && self.limits == other.limits
            && self.positions == other.positions
            && self.cash == other.cash
    }
}

impl Eq for Book {}

/// Every actual fill counts, including partial, late and overfills. Order quantity limits
/// belong to `orders`, not accounting.
impl FillBook for Book {
    type Error = ApplyError;

    /// All arithmetic, currency and capacity checks come before the first write, so a refusal
    /// changes nothing.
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
        let found = self.find(&execution.instrument);
        // `VecDeque::new` does not allocate: this stands in for a position not yet opened.
        let flat = Position::flat(execution.currency, VecDeque::new());
        let held = found.ok().and_then(|i| self.positions.get(i));
        let change = held.map_or(&flat, |(_, position)| position).plan(execution)?;
        if cash_index.is_none() && self.cash.len() >= self.limits.currencies {
            return Err(ApplyError::CapacityReached(Capacity::Currencies));
        }
        if change.lots > self.limits.lots_per_position {
            return Err(ApplyError::CapacityReached(Capacity::Lots));
        }
        // Taking the spare is the last check and the first write.
        let index = match found {
            Ok(index) => index,
            Err(index) => {
                let lots = self
                    .spare
                    .pop()
                    .ok_or(ApplyError::CapacityReached(Capacity::Positions))?;
                let position = Position::flat(execution.currency, lots);
                self.positions.insert(index, (execution.instrument, position));
                index
            }
        };
        if let Some((_, position)) = self.positions.get_mut(index) {
            position.commit(change);
        }
        if let Some(balance) = cash_index.and_then(|i| self.cash.get_mut(i)) {
            *balance = cash;
        } else {
            self.cash.push(cash);
        }
        Ok(())
    }
}
