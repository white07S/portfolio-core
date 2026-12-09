//! The snapshot form of the portfolio partition.

use ids::InstrumentId;
use money::Price;
use portfolio::{Balance, Book, RestoredPosition};
use portfolio_engine::PortfolioState;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use journal::wire::decimal;

use crate::wire::{account, balance, price};
use crate::{Persist, StateRefused};

/// The portfolio partition as plain data: every book, in scope order. The books of this
/// partition are changed by fills only, so they hold no fee or cash movement to save.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortfolioSnapshot {
    books: Vec<SavedBook>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedBook {
    #[serde(with = "account")]
    scope: orders::Scope,
    revision: u64,
    cash: Vec<SavedCash>,
    positions: Vec<SavedPosition>,
    /// The lots of every position, in the order of `positions`.
    lots: Vec<SavedLot>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(transparent)]
struct SavedCash(#[serde(with = "balance")] Balance);

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedPosition {
    instrument: InstrumentId,
    #[serde(with = "decimal")]
    quantity: Decimal,
    #[serde(with = "balance")]
    realized: Balance,
    /// How many of the book's lots are this position's.
    lots: usize,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedLot {
    #[serde(with = "decimal")]
    quantity: Decimal,
    #[serde(with = "price")]
    price: Price,
}

impl Persist for PortfolioState {
    type Data = PortfolioSnapshot;

    fn empty_data(&self) -> PortfolioSnapshot {
        PortfolioSnapshot {
            books: self
                .books()
                .map(|book| {
                    let limits = book.limits();
                    SavedBook {
                        scope: *book.scope(),
                        revision: 0,
                        cash: Vec::with_capacity(limits.currencies),
                        positions: Vec::with_capacity(limits.positions),
                        // `Book` has reserved this many lots, so the product fits.
                        lots: Vec::with_capacity(limits.positions.saturating_mul(limits.lots_per_position)),
                    }
                })
                .collect(),
        }
    }

    fn save(&self, data: &mut PortfolioSnapshot) {
        for (saved, book) in data.books.iter_mut().zip(self.books()) {
            saved.scope = *book.scope();
            // Every book of the partition has a revision.
            saved.revision = self.revision(book.scope()).unwrap_or_default();
            save_book(saved, book);
        }
    }

    fn restore(&mut self, data: &PortfolioSnapshot) -> Result<(), StateRefused> {
        // The configured books, each once and in order.
        if !self
            .books()
            .map(Book::scope)
            .eq(data.books.iter().map(|saved| &saved.scope))
        {
            return Err(StateRefused);
        }
        for saved in &data.books {
            restore_book(self, saved)?;
        }
        Ok(())
    }
}

fn save_book(saved: &mut SavedBook, book: &Book) {
    saved.cash.clear();
    saved.cash.extend(book.cash().iter().copied().map(SavedCash));
    saved.positions.clear();
    saved.lots.clear();
    for (instrument, position) in book.positions() {
        saved.positions.push(SavedPosition {
            instrument,
            quantity: position.quantity(),
            realized: position.realized_profit(),
            lots: position.open_lots(),
        });
        saved.lots.extend(
            position
                .lots()
                .map(|(quantity, price)| SavedLot { quantity, price }),
        );
    }
}

fn restore_book(state: &mut PortfolioState, saved: &SavedBook) -> Result<(), StateRefused> {
    // Every lot belongs to exactly one position.
    let lots = saved
        .positions
        .iter()
        .try_fold(0_usize, |sum, position| sum.checked_add(position.lots));
    if lots != Some(saved.lots.len()) {
        return Err(StateRefused);
    }
    let positions = saved.positions.iter().scan(0_usize, |start, position| {
        let from = *start;
        *start = from.checked_add(position.lots)?;
        Some(RestoredPosition {
            instrument: position.instrument,
            quantity: position.quantity,
            realized: position.realized,
            lots: saved
                .lots
                .get(from..*start)?
                .iter()
                .map(|lot| (lot.quantity, lot.price)),
        })
    });
    let cash = saved.cash.iter().map(|cash| cash.0);
    state
        .restore_book(&saved.scope, saved.revision, cash, positions)
        .map_err(|_| StateRefused)
}
