use std::time::Duration;

use cache::State;
use clock::Timestamp;
use contracts::{ClientOrderId, OrderSide};
use ids::{InstrumentId, StrategyTag};
use money::{Currency, Notional, Price, Quantity, Size};
use rust_decimal::Decimal;

use crate::config::{Config, InvalidConfig};
use crate::refusal::Refusal;
use crate::reservation::{NewReservation, Released, Reservation, RiskScope, size_of};
use crate::usage::{self, Usage, Window};

/// What one strategy's accepted fills added up to for one instrument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttributedPosition {
    pub strategy: StrategyTag,
    pub instrument: InstrumentId,
    pub bought: Size,
    pub sold: Size,
}

/// Outstanding quantity of one instrument within a scope. Opposite orders do not net.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Outstanding {
    pub buy: Size,
    pub sell: Size,
}

/// What [`RiskState::apply_fill`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillOutcome {
    /// Booked into the strategy's totals. `excess` is the part beyond what the reservation held;
    /// it is booked in full, never clamped.
    Applied { excess: Size },
    /// No reservation: it was released or never made. Nothing was booked here; the fill is
    /// real, so book it with [`RiskState::book_unreserved_fill`] and reconcile.
    Unreserved,
}

/// The risk engine's partition. See the [crate documentation](crate).
#[derive(Debug)]
pub struct RiskState {
    pub(crate) reservations: Vec<Reservation>,
    pub(crate) reservation_limit: usize,
    pub(crate) positions: Vec<AttributedPosition>,
    pub(crate) position_limit: usize,
    pub(crate) windows: Vec<Window>,
    pub(crate) next_generation: u64,
}

fn table<T>(len: usize) -> Result<Vec<T>, InvalidConfig> {
    let mut table = Vec::new();
    table
        .try_reserve_exact(len)
        .map_err(|_| InvalidConfig::CapacityTooLarge)?;
    Ok(table)
}

impl State for RiskState {
    type Config = Config;
    type Error = InvalidConfig;

    fn try_new(config: &Config) -> Result<Self, InvalidConfig> {
        config.validate()?;
        let mut windows = table(config.windows.len())?;
        for window in &config.windows {
            windows.push(Window::try_new(window).map_err(|_| InvalidConfig::CapacityTooLarge)?);
        }
        Ok(Self {
            reservations: table(config.reservations.get())?,
            reservation_limit: config.reservations.get(),
            positions: table(config.positions.get())?,
            position_limit: config.positions.get(),
            windows,
            next_generation: 0,
        })
    }

    fn copy_from(&mut self, source: &Self) {
        self.reservations.clear();
        self.reservations.extend_from_slice(&source.reservations);
        self.positions.clear();
        self.positions.extend_from_slice(&source.positions);
        for (window, from) in self.windows.iter_mut().zip(&source.windows) {
            window.copy_from(from);
        }
        self.next_generation = source.next_generation;
    }
}

impl RiskState {
    /// Hold capacity for a new order and return its generation.
    pub fn reserve(&mut self, new: &NewReservation) -> Result<u64, Refusal> {
        if self.find(new.order).is_some() {
            return Err(Refusal::DuplicateReservation);
        }
        if self.reservations.len() >= self.reservation_limit {
            return Err(Refusal::ReservationsFull);
        }
        let generation = self.next_generation;
        let next = generation.checked_add(1).ok_or(Refusal::GenerationExhausted)?;
        let reservation = Reservation::new(new, generation);
        reservation.held()?;
        self.reservations.push(reservation);
        self.next_generation = next;
        Ok(generation)
    }

    /// Reserve an order and charge its admission to every covering window, or do neither.
    pub(crate) fn commit(&mut self, new: &NewReservation, now: Timestamp) -> Result<u64, Refusal> {
        let before = self.next_generation;
        let generation = self.reserve(new)?;
        if let Err(refusal) =
            self.record_admission(&new.owner, now, new.limit_price, new.quantity, new.currency)
        {
            self.reservations.pop();
            self.next_generation = before;
            return Err(refusal);
        }
        Ok(generation)
    }

    /// Book a fill the execution ledger accepted, and shrink the reservation by it.
    pub fn apply_fill(&mut self, order: ClientOrderId, quantity: Quantity) -> Result<FillOutcome, Refusal> {
        let Some(at) = self.find(order) else {
            return Ok(FillOutcome::Unreserved);
        };
        let held = self.reservations.get(at).ok_or(Refusal::UnknownReservation)?;
        let (after, excess) = held.after_fill(quantity)?;
        let (strategy, instrument, side) = (held.owner().strategy, held.owner().instrument, held.side());
        self.book(strategy, instrument, side, quantity)?;
        if let Some(reservation) = self.reservations.get_mut(at) {
            *reservation = after;
        }
        Ok(FillOutcome::Applied { excess })
    }

    /// Book a fill of an order that has no reservation: a late fill after a release. The caller
    /// knows the order's owner and side from the execution ledger; the fill is booked in full and
    /// nothing is reserved or freed. Call it only after the ledger accepted the fill.
    pub fn book_unreserved_fill(
        &mut self,
        owner: &crate::Owner,
        side: OrderSide,
        quantity: Quantity,
    ) -> Result<(), Refusal> {
        self.book(owner.strategy, owner.instrument, side, quantity)
    }

    /// Add a fill to the strategy's totals, or change nothing.
    fn book(
        &mut self,
        strategy: StrategyTag,
        instrument: InstrumentId,
        side: OrderSide,
        quantity: Quantity,
    ) -> Result<(), Refusal> {
        let slot = self
            .positions
            .iter()
            .position(|p| p.strategy == strategy && p.instrument == instrument);
        if slot.is_none() && self.positions.len() >= self.position_limit {
            return Err(Refusal::PositionsFull);
        }
        let position =
            slot.and_then(|slot| self.positions.get(slot))
                .copied()
                .unwrap_or(AttributedPosition {
                    strategy,
                    instrument,
                    bought: Size::ZERO,
                    sold: Size::ZERO,
                });
        let filled = size_of(quantity)?;
        let updated = match side {
            OrderSide::Buy => AttributedPosition {
                bought: position.bought.checked_add(filled)?,
                ..position
            },
            OrderSide::Sell => AttributedPosition {
                sold: position.sold.checked_add(filled)?,
                ..position
            },
        };
        match slot.and_then(|slot| self.positions.get_mut(slot)) {
            Some(held) => *held = updated,
            None => self.positions.push(updated),
        }
        Ok(())
    }

    /// Attribute an accepted adoption to its owner: the strategy's position of the instrument is
    /// the adopted signed `quantity`, as accepted fills of that strategy would have built it.
    /// The books accept an adoption only while no fill was booked on the instrument, so this
    /// replaces nothing a fill built. It gives the strategy no headroom: the quantity counts
    /// against its caps like any holding.
    pub fn adopt(
        &mut self,
        strategy: StrategyTag,
        instrument: InstrumentId,
        quantity: Decimal,
    ) -> Result<(), Refusal> {
        let slot = self
            .positions
            .iter()
            .position(|p| p.strategy == strategy && p.instrument == instrument);
        if slot.is_none() && self.positions.len() >= self.position_limit {
            return Err(Refusal::PositionsFull);
        }
        let held = Size::from_decimal(quantity.abs())?;
        let attributed = if quantity.is_sign_negative() {
            AttributedPosition {
                strategy,
                instrument,
                bought: Size::ZERO,
                sold: held,
            }
        } else {
            AttributedPosition {
                strategy,
                instrument,
                bought: held,
                sold: Size::ZERO,
            }
        };
        match slot.and_then(|slot| self.positions.get_mut(slot)) {
            Some(existing) => *existing = attributed,
            None => self.positions.push(attributed),
        }
        Ok(())
    }

    /// Hold the worse of the order's current and proposed exposure until the venue answers.
    pub fn begin_modify(
        &mut self,
        order: ClientOrderId,
        quantity: Quantity,
        limit_price: Price,
    ) -> Result<(), Refusal> {
        self.reservation_mut(order)?.begin_modify(quantity, limit_price)
    }

    /// The venue confirmed the modification: the proposed terms are the order's.
    pub fn confirm_modify(&mut self, order: ClientOrderId) -> Result<(), Refusal> {
        self.reservation_mut(order)?.confirm_modify()
    }

    /// The venue refused it: the order is as it was.
    pub fn refuse_modify(&mut self, order: ClientOrderId) -> Result<(), Refusal> {
        self.reservation_mut(order)?.refuse_modify()
    }

    /// Free the reservation. Only on a terminal fact; see the [crate documentation](crate).
    /// Returns `None` if there is none, so a repeated release frees nothing twice.
    pub fn release(&mut self, order: ClientOrderId) -> Result<Option<Released>, Refusal> {
        let Some(at) = self.find(order) else {
            return Ok(None);
        };
        let held = self.reservations.get(at).ok_or(Refusal::UnknownReservation)?;
        let released = Released {
            generation: held.generation(),
            held: held.held()?,
        };
        self.reservations.remove(at);
        Ok(Some(released))
    }

    /// Charge a successful risk admission, at the turn's `now`, to every window covering its
    /// owner, or to none. Modifications charge their complete proposed size.
    pub fn record_admission(
        &mut self,
        owner: &crate::Owner,
        at: Timestamp,
        price: Price,
        quantity: Quantity,
        currency: Currency,
    ) -> Result<(), Refusal> {
        usage::record(&mut self.windows, owner, at, price, quantity, currency)
    }

    /// What `scope`'s window holds over `(now - window, now]`, for one instrument's quantity
    /// and one currency's notional.
    pub fn usage(
        &self,
        scope: RiskScope,
        now: Timestamp,
        window: Duration,
        instrument: &InstrumentId,
        currency: Currency,
    ) -> Result<Usage, Refusal> {
        self.windows
            .iter()
            .find(|held| held.scope() == scope)
            .ok_or(Refusal::UnknownWindow)?
            .usage(now, window, instrument, currency)
    }

    #[must_use]
    pub fn reservation(&self, order: ClientOrderId) -> Option<&Reservation> {
        self.reservations.iter().find(|held| held.order() == order)
    }

    pub fn reservations(&self) -> impl ExactSizeIterator<Item = &Reservation> {
        self.reservations.iter()
    }

    /// Outstanding quantity of `instrument` held by reservations in `scope`.
    pub fn outstanding(&self, scope: RiskScope, instrument: &InstrumentId) -> Result<Outstanding, Refusal> {
        let mut total = Outstanding::default();
        for held in self
            .in_scope(scope)
            .filter(|held| held.owner().instrument == *instrument)
        {
            let quantity = held.held()?.quantity;
            match held.side() {
                OrderSide::Buy => total.buy = total.buy.checked_add(quantity)?,
                OrderSide::Sell => total.sell = total.sell.checked_add(quantity)?,
            }
        }
        Ok(total)
    }

    /// Cash debits held by reservations in `scope`, in one currency.
    pub fn reserved_cash(&self, scope: RiskScope, currency: Currency) -> Result<Notional, Refusal> {
        let mut total = Notional::ZERO;
        for held in self.in_scope(scope).filter(|held| held.currency() == currency) {
            total = total.checked_add(held.held()?.cash_debit)?;
        }
        Ok(total)
    }

    pub fn positions(&self) -> impl ExactSizeIterator<Item = &AttributedPosition> {
        self.positions.iter()
    }

    #[must_use]
    pub fn position(&self, strategy: StrategyTag, instrument: &InstrumentId) -> Option<&AttributedPosition> {
        self.positions
            .iter()
            .find(|p| p.strategy == strategy && p.instrument == *instrument)
    }

    /// The unexpired admissions one scope's window holds, oldest first.
    pub fn admissions(
        &self,
        scope: RiskScope,
    ) -> Result<impl ExactSizeIterator<Item = &crate::UsageEntry>, Refusal> {
        Ok(self
            .windows
            .iter()
            .find(|held| held.scope() == scope)
            .ok_or(Refusal::UnknownWindow)?
            .entries())
    }

    fn in_scope(&self, scope: RiskScope) -> impl Iterator<Item = &Reservation> {
        self.reservations
            .iter()
            .filter(move |held| held.owner().is_in(scope))
    }

    fn find(&self, order: ClientOrderId) -> Option<usize> {
        self.reservations.iter().position(|held| held.order() == order)
    }

    fn reservation_mut(&mut self, order: ClientOrderId) -> Result<&mut Reservation, Refusal> {
        self.reservations
            .iter_mut()
            .find(|held| held.order() == order)
            .ok_or(Refusal::UnknownReservation)
    }
}
