//! The booking of one fill and the accounting fact that follows it.

use contracts::OrderSide;
use ids::{ClientOrderId, ExecutionId, InstrumentId};
use money::{Price, Quantity};
use orders::{Applied, Execution, FillRefused, NewExecution, Order, Scope};
use portfolio::{ApplyError, Balance};
use rust_decimal::Decimal;

use crate::state::PortfolioState;

/// What a booked fill did to its book. Every value but the execution's own is read from the
/// book after the booking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortfolioChange {
    pub scope: Scope,
    pub instrument: InstrumentId,
    pub execution_id: ExecutionId,
    pub client_order_id: ClientOrderId,
    pub side: OrderSide,
    /// The quantity this fill added or removed.
    pub filled: Quantity,
    pub price: Price,
    /// The signed position after booking.
    pub quantity: Decimal,
    /// The account's cash in the execution's currency.
    pub cash: Balance,
    /// The instrument's realized profit, before fees.
    pub realized: Balance,
    /// The book's revision.
    pub revision: u64,
}

/// What the engine emits. The composition implements it over its own bus.
pub trait Output {
    type Error: std::error::Error;

    /// A fill was booked.
    fn booked(&mut self, change: PortfolioChange) -> Result<(), Self::Error>;
}

/// Why the books refused a booking. Nothing changed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BookingError {
    #[error("no book is configured for the execution's venue and account")]
    UnknownBook,
    #[error("the book's revision cannot go higher")]
    RevisionExhausted,
    #[error(transparent)]
    Book(#[from] ApplyError),
}

/// Why [`fill`] failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FillError<E: std::error::Error> {
    /// The order or the book refused. Nothing changed and the execution is still new.
    #[error(transparent)]
    Refused(#[from] FillRefused<BookingError>),
    /// The fill is booked but its fact was refused. Discard the whole turn.
    #[error("the accounting fact was refused: {0}")]
    Output(E),
}

/// Apply a new execution to its order and its book, then emit what changed. This is
/// [`NewExecution::apply`] over the books, so a duplicate execution never gets here, and no
/// fact is emitted for a refused one.
pub fn fill<O: Output>(
    state: &mut PortfolioState,
    new: NewExecution<'_>,
    order: &mut Order,
    out: &mut O,
) -> Result<Applied, FillError<O::Error>> {
    let execution = Execution::clone(new.execution());
    let applied = new.apply(order, state)?;
    // The booking succeeded, so the book, its position and its cash currency exist.
    if let Some(change) = change(state, &execution) {
        out.booked(change).map_err(FillError::Output)?;
    }
    Ok(applied)
}

fn change(state: &PortfolioState, execution: &Execution) -> Option<PortfolioChange> {
    let book = state.book(&execution.scope)?;
    let position = book.position(&execution.instrument)?;
    let cash = book
        .cash()
        .iter()
        .find(|held| held.currency() == execution.currency)?;
    Some(PortfolioChange {
        scope: execution.scope,
        instrument: execution.instrument,
        execution_id: execution.fill.execution_id,
        client_order_id: execution.client_order_id,
        side: execution.side,
        filled: execution.fill.quantity,
        price: execution.fill.price,
        quantity: position.quantity(),
        cash: *cash,
        realized: position.realized_profit(),
        revision: state.revision(&execution.scope)?,
    })
}
