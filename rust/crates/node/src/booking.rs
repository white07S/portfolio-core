//! The fill-booking bridge: execution applies a fill, the books are in the portfolio partition.

use std::convert::Infallible;

use orders::{Applied, NewExecution, Order};
use portfolio::ApplyError;
use portfolio_engine::{BookingError, FillError, Output, PortfolioChange, PortfolioState};

use crate::Code;

/// The books, for the one fill of a turn. [`crate::Engines::fill`] is given it and nothing else
/// can make one, so no other call reaches the portfolio partition's write handle and the
/// engine that holds this can do no more than apply a new execution.
///
/// [`Books::apply`] takes it by value, so a call books at most one execution. What it booked is
/// published by the node, as the accounting fact, once the call returns.
#[derive(Debug)]
pub struct Books<'a, B> {
    books: &'a mut B,
    booked: &'a mut Option<PortfolioChange>,
}

impl<'a, B> Books<'a, B> {
    pub(crate) fn new(books: &'a mut B, booked: &'a mut Option<PortfolioChange>) -> Self {
        Self { books, booked }
    }

    /// The portfolio partition, to read.
    #[must_use]
    pub fn read(&self) -> &B {
        self.books
    }
}

impl Books<'_, PortfolioState> {
    /// Apply `new` to `order` and to the book of its venue and account, all or nothing, through
    /// [`NewExecution::apply`]. A refusal changes nothing and publishes nothing.
    pub fn apply(self, new: NewExecution<'_>, order: &mut Order) -> Result<Applied, FillError<Infallible>> {
        portfolio_engine::fill(self.books, new, order, &mut Pending(self.booked))
    }
}

/// Holds the fact until execution has finished emitting.
struct Pending<'a>(&'a mut Option<PortfolioChange>);

impl Output for Pending<'_> {
    type Error = Infallible;

    fn booked(&mut self, change: PortfolioChange) -> Result<(), Infallible> {
        *self.0 = Some(change);
        Ok(())
    }
}

/// The code a turn fails with when the books refuse a booking.
#[must_use]
pub fn booking_code(error: &BookingError) -> Code {
    match error {
        BookingError::Book(ApplyError::CapacityReached(_)) | BookingError::RevisionExhausted => {
            Code::CapacityReached
        }
        BookingError::Book(ApplyError::Arithmetic(_)) => Code::ArithmeticOverflow,
        BookingError::Book(ApplyError::AccountingConflict) => Code::DuplicateConflict,
        BookingError::UnknownBook | BookingError::Book(_) => Code::InvariantViolation,
    }
}
