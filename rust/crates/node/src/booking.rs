//! The fill-booking bridge: execution applies a fill, the books are in the portfolio partition.

use std::convert::Infallible;

use clock::Timestamp;
use ids::CommandId;
use orders::{Applied, NewExecution, Order, Scope};
use portfolio::ApplyError;
use portfolio_engine::{
    AccountingRefusal, AdoptionChange, Alert, BookingError, ConversionChange, FeeChange, FillError,
    MovementChange, Output, PortfolioChange, PortfolioState, Refused, ReportFinding, ReportSummary,
};

use crate::Code;

/// The books, for the one fill of a turn. [`crate::Engines::fill`] is given it and nothing else
/// can make one, so no other call reaches the portfolio partition's write handle and the
/// engine that holds this can do no more than apply a new execution.
///
/// [`Books::apply`] takes it by value, so a call books at most one execution. What it booked,
/// the waiting fees the booking applied included, is published by the node, as accounting facts,
/// once the call returns.
#[derive(Debug)]
pub struct Books<'a, B> {
    books: &'a mut B,
    booked: &'a mut Booked,
    now: Timestamp,
}

impl<'a, B> Books<'a, B> {
    pub(crate) fn new(books: &'a mut B, booked: &'a mut Booked, now: Timestamp) -> Self {
        Self { books, booked, now }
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
        let applied = portfolio_engine::fill(self.books, new, order, self.now, &mut Pending(self.booked));
        // The fill is booked, so the turn has to fail whatever the caller does with the error.
        if let Err(FillError::Fee(error)) = &applied {
            self.booked.lost = Some(booking_code(&BookingError::Book(error.clone())));
        }
        applied
    }
}

/// What one fill did, held until execution has finished emitting.
#[derive(Debug)]
pub(crate) struct Booked {
    pub(crate) change: Option<PortfolioChange>,
    /// The fees the booking applied, with room for as many as a turn can append.
    pub(crate) fees: Vec<FeeChange>,
    /// The book whose grace timer moves, and to when.
    pub(crate) timer: Option<(u32, Option<Timestamp>)>,
    /// Something of the booking could not be held: the turn must fail.
    pub(crate) lost: Option<Code>,
}

impl Booked {
    pub(crate) fn try_new(capacity: usize) -> Option<Self> {
        let mut fees = Vec::new();
        fees.try_reserve_exact(capacity).ok()?;
        Some(Self {
            change: None,
            fees,
            timer: None,
            lost: None,
        })
    }

    pub(crate) fn clear(&mut self) {
        self.change = None;
        self.fees.clear();
        self.timer = None;
        self.lost = None;
    }
}

struct Pending<'a>(&'a mut Booked);

impl Output for Pending<'_> {
    type Error = Infallible;

    fn booked(&mut self, change: PortfolioChange) -> Result<(), Infallible> {
        self.0.change = Some(change);
        Ok(())
    }

    fn fee(&mut self, change: FeeChange) -> Result<(), Infallible> {
        if self.0.fees.len() < self.0.fees.capacity() {
            self.0.fees.push(change);
        } else {
            self.0.lost = Some(Code::CapacityReached);
        }
        Ok(())
    }

    // A booking admits no input and raises no alert.
    fn adopted(&mut self, _: AdoptionChange) -> Result<(), Infallible> {
        self.0.lost = Some(Code::InvariantViolation);
        Ok(())
    }

    fn movement(&mut self, _: MovementChange) -> Result<(), Infallible> {
        self.0.lost = Some(Code::InvariantViolation);
        Ok(())
    }

    fn conversion(&mut self, _: ConversionChange) -> Result<(), Infallible> {
        self.0.lost = Some(Code::InvariantViolation);
        Ok(())
    }

    fn refused(&mut self, _: Refused) -> Result<(), Infallible> {
        self.0.lost = Some(Code::InvariantViolation);
        Ok(())
    }

    fn alert(&mut self, _: Scope, _: Alert) -> Result<(), Infallible> {
        self.0.lost = Some(Code::InvariantViolation);
        Ok(())
    }

    fn fee_timer(&mut self, book: u32, deadline: Option<Timestamp>) -> Result<(), Infallible> {
        self.0.timer = Some((book, deadline));
        Ok(())
    }

    // Nor does it report anything.
    fn report_finding(&mut self, _: ReportFinding) -> Result<(), Infallible> {
        self.0.lost = Some(Code::InvariantViolation);
        Ok(())
    }

    fn reported(&mut self, _: ReportSummary) -> Result<(), Infallible> {
        self.0.lost = Some(Code::InvariantViolation);
        Ok(())
    }

    fn report_pending(&mut self, _: CommandId, _: Scope) -> Result<(), Infallible> {
        self.0.lost = Some(Code::InvariantViolation);
        Ok(())
    }

    fn report_timer(&mut self, _: u32, _: Timestamp) -> Result<(), Infallible> {
        self.0.lost = Some(Code::InvariantViolation);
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

/// The code of an accounting input that changed nothing.
#[must_use]
pub fn accounting_code(refusal: AccountingRefusal) -> Code {
    match refusal {
        AccountingRefusal::UnknownBook | AccountingRefusal::CurrencyNotHeld => Code::InvalidInput,
        AccountingRefusal::EvidenceMissing => Code::AccountingEvidenceMissing,
        AccountingRefusal::NotEffective => Code::AccountingNotEffective,
        AccountingRefusal::Conflict => Code::AccountingConflict,
        AccountingRefusal::Duplicate => Code::DuplicateAccounting,
        AccountingRefusal::NothingWaiting => Code::AccountingNothingWaiting,
        AccountingRefusal::OutsideOpening => Code::AdoptionOutsideOpening,
        AccountingRefusal::UnknownInstrument => Code::UnknownInstrument,
        AccountingRefusal::UnknownOwner => Code::StrategyScope,
        AccountingRefusal::InvalidAdoption => Code::InvalidInput,
        AccountingRefusal::PositionHeld => Code::AdoptionPositionHeld,
    }
}
