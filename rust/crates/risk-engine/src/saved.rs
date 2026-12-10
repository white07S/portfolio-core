//! The partition as plain data, to be written durably and put back after a restart.

use contracts::{ClientOrderId, OrderSide};
use money::Notional;
use money::{Currency, Price, Quantity};

use crate::reservation::{Owner, Reservation, RiskScope};
use crate::state::{AttributedPosition, RiskState};
use crate::usage::UsageEntry;

/// What an order may still fill, at what limit price. `None` is nothing left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SavedTerms {
    pub remaining: Option<Quantity>,
    pub price: Price,
}

/// One reservation as plain data, from [`Reservation::saved`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SavedReservation {
    pub order: ClientOrderId,
    pub generation: u64,
    pub owner: Owner,
    pub side: OrderSide,
    pub currency: Currency,
    pub terms: SavedTerms,
    /// The proposal of the one unresolved modification.
    pub proposed: Option<SavedTerms>,
}

/// One usage window: its scope and the admissions it remembers, oldest first.
#[derive(Debug, Clone)]
pub struct SavedWindow<E> {
    pub scope: RiskScope,
    pub entries: E,
}

/// Saved data that breaks a rule or capacity of the partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the saved risk state does not fit the configuration")]
pub struct StateRefused;

impl RiskState {
    /// The most reservations the partition holds.
    #[must_use]
    pub fn reservation_capacity(&self) -> usize {
        self.reservation_limit
    }

    /// The most strategy and instrument totals the partition holds.
    #[must_use]
    pub fn position_capacity(&self) -> usize {
        self.position_limit
    }

    /// The next reservation's generation.
    #[must_use]
    pub fn next_generation(&self) -> u64 {
        self.next_generation
    }

    /// Every configured window, in configuration order, with the most admissions it holds. Its
    /// entries include those that expired and have not been dropped yet.
    pub fn windows(
        &self,
    ) -> impl ExactSizeIterator<Item = (usize, SavedWindow<impl ExactSizeIterator<Item = &UsageEntry>>)> {
        self.windows.iter().map(|window| {
            (
                window.limit,
                SavedWindow {
                    scope: window.scope(),
                    entries: window.entries(),
                },
            )
        })
    }

    /// Replace the partition with saved data made under the same configuration, without
    /// allocating. Reservations and admissions keep the order they are given in.
    ///
    /// # Errors
    /// [`StateRefused`] for more than a table holds, other windows than the configured ones, a
    /// repeated order, generation or total, a generation not given out yet, terms without a
    /// worst case, or admissions out of time order or of a negative notional. The partition may
    /// then hold part of the data: discard it.
    pub fn restore<E>(
        &mut self,
        reservations: impl ExactSizeIterator<Item = SavedReservation>,
        positions: impl ExactSizeIterator<Item = AttributedPosition>,
        windows: impl ExactSizeIterator<Item = SavedWindow<E>>,
        next_generation: u64,
    ) -> Result<(), StateRefused>
    where
        E: ExactSizeIterator<Item = UsageEntry>,
    {
        if reservations.len() > self.reservation_limit
            || positions.len() > self.position_limit
            || windows.len() != self.windows.len()
        {
            return Err(StateRefused);
        }
        self.reservations.clear();
        for saved in reservations {
            let twin = self
                .reservations
                .iter()
                .any(|held| held.order() == saved.order || held.generation() == saved.generation);
            if twin || saved.generation >= next_generation {
                return Err(StateRefused);
            }
            let reservation = Reservation::from_saved(&saved).map_err(|_| StateRefused)?;
            self.reservations.push(reservation);
        }
        self.positions.clear();
        for saved in positions {
            if self.position(saved.strategy, &saved.instrument).is_some() {
                return Err(StateRefused);
            }
            self.positions.push(saved);
        }
        for (window, saved) in self.windows.iter_mut().zip(windows) {
            if saved.scope != window.scope() || saved.entries.len() > window.limit {
                return Err(StateRefused);
            }
            window.entries.clear();
            for entry in saved.entries {
                if entry.notional < Notional::ZERO
                    || window.entries.back().is_some_and(|last| entry.at < last.at)
                {
                    return Err(StateRefused);
                }
                window.entries.push_back(entry);
            }
        }
        self.next_generation = next_generation;
        Ok(())
    }
}
