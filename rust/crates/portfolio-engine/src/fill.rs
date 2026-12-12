//! The booking of one fill and the accounting fact that follows it.

use clock::Timestamp;
use contracts::OrderSide;
use ids::{ClientOrderId, CommandId, ExecutionId, FeeId, InstrumentId};
use money::{Price, Quantity};
use orders::{Applied, Execution, FillRefused, NewExecution, Order, Scope};
use portfolio::{ApplyError, Balance};
use rust_decimal::Decimal;

use portfolio::{ConversionChange, FeeChange, MovementChange};

use crate::accounting::{AdoptionChange, Alert, Refused, fee_change, rearm};
use crate::report::{ReportFinding, ReportSummary};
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

    /// A fee was admitted, applied or became overdue.
    fn fee(&mut self, change: FeeChange) -> Result<(), Self::Error>;

    /// A cash movement was applied.
    fn movement(&mut self, change: MovementChange) -> Result<(), Self::Error>;
    /// A conversion was applied, both legs.
    fn conversion(&mut self, change: ConversionChange) -> Result<(), Self::Error>;

    /// An adoption was applied.
    fn adopted(&mut self, change: AdoptionChange) -> Result<(), Self::Error>;

    /// A fee, movement, conversion or adoption changed nothing.
    fn refused(&mut self, refused: Refused) -> Result<(), Self::Error>;

    /// Ask for a halt of the account `scope`.
    fn alert(&mut self, scope: Scope, alert: Alert) -> Result<(), Self::Error>;

    /// Arm the grace timer of the book numbered `book` for `deadline`, moving it if it is
    /// armed, or cancel it for `None`. Give the firing to [`crate::fee_timer`].
    fn fee_timer(&mut self, book: u32, deadline: Option<Timestamp>) -> Result<(), Self::Error>;

    /// A comparison found a difference, or an execution that evidence keeps out of it.
    fn report_finding(&mut self, finding: ReportFinding) -> Result<(), Self::Error>;

    /// A report ended.
    fn reported(&mut self, summary: ReportSummary) -> Result<(), Self::Error>;

    /// The comparison of the report `request_id` has more to do: call
    /// [`crate::report_continue`] in a later turn.
    fn report_pending(&mut self, request_id: CommandId, scope: Scope) -> Result<(), Self::Error>;

    /// Arm the report timer of the book numbered `book` for `deadline`, moving it if it is
    /// armed. Give the firing to [`crate::report_timer`].
    fn report_timer(&mut self, book: u32, deadline: Timestamp) -> Result<(), Self::Error>;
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
    /// The fill is booked but the fact of a fee it applied could not be made. Discard the whole
    /// turn.
    #[error("a fee fact could not be made: {0}")]
    Fee(ApplyError),
}

/// Apply a new execution to its order and its book, then emit what changed. This is
/// [`NewExecution::apply`] over the books, so a duplicate execution never gets here, and no
/// fact is emitted for a refused one.
///
/// Booking applies every fee waiting for the execution, in fee-id order, in the same step; each
/// follows the fill's fact as its own, and the book's grace timer is moved or cancelled. `now`
/// is the turn's time.
pub fn fill<O: Output>(
    state: &mut PortfolioState,
    new: NewExecution<'_>,
    order: &mut Order,
    now: Timestamp,
    out: &mut O,
) -> Result<Applied, FillError<O::Error>> {
    let execution = Execution::clone(new.execution());
    let before = state
        .book(&execution.scope)
        .and_then(portfolio::Book::next_fee_deadline);
    let applied = new.apply(order, state)?;
    // The booking succeeded, so the book, its position and its cash currency exist.
    if let Some(change) = change(state, &execution) {
        out.booked(change).map_err(FillError::Output)?;
        publish_fees(state, &execution, before, now, out)?;
    }
    Ok(applied)
}

/// The facts of the fees the booking applied, and the timer they leave behind.
fn publish_fees<O: Output>(
    state: &mut PortfolioState,
    execution: &Execution,
    before: Option<Timestamp>,
    now: Timestamp,
    out: &mut O,
) -> Result<(), FillError<O::Error>> {
    let scope = &execution.scope;
    let Some((index, _)) = state.find_held(scope) else {
        return Ok(());
    };
    // Taken so that the book can be read beside it, and given back with its room.
    let mut applied = std::mem::take(state.scratch());
    let published = publish(state, execution, &applied, out);
    applied.clear();
    *state.scratch() = applied;
    published?;
    let after = state.book(scope).and_then(portfolio::Book::next_fee_deadline);
    rearm(index, before, after, now, out).map_err(FillError::Output)
}

fn publish<O: Output>(
    state: &PortfolioState,
    execution: &Execution,
    applied: &[FeeId],
    out: &mut O,
) -> Result<(), FillError<O::Error>> {
    let scope = &execution.scope;
    let (Some(book), Some(revision)) = (state.book(scope), state.revision(scope)) else {
        return Ok(());
    };
    for id in applied {
        let change =
            fee_change(book, *id, Some(execution.client_order_id), true, revision).map_err(FillError::Fee)?;
        out.fee(change).map_err(FillError::Output)?;
    }
    Ok(())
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
