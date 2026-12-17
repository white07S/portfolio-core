//! The partition: the books and how often each has changed.

use std::time::Duration;

use cache::State;
use clock::Timestamp;
use ids::FeeId;
use money::Price;
use orders::{Booking, FillBook, Scope};
use portfolio::{
    AdoptionRecord, ApplyError, Balance, Book, CashConversion, CashMovement, MovementTotals,
    RestoredAccounting, RestoredFee, RestoredPosition,
};
use rust_decimal::Decimal;

use crate::fill::BookingError;
use crate::report::Reports;
use crate::settings::{Settings, SettingsError, Sources};

/// A book and its revision.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Held {
    pub(crate) book: Book,
    pub(crate) revision: u64,
    /// From the settings: it does not change and is not copied.
    pub(crate) sources: Sources,
    pub(crate) reports: Reports,
    pub(crate) left_out: Box<[portfolio::LeftOut]>,
}

/// The portfolio engine's partition: one [`Book`] per configured venue and account. The book
/// stays the only owner of lots, positions, cash and realized profit; beside each is a
/// revision that counts the changes made to it here.
///
/// All storage is reserved by [`State::try_new`], so booking a fill and
/// [`State::copy_from`] do not allocate.
///
/// Books are read through [`Self::book`] and changed only through [`FillBook::book`], whose
/// [`Booking`] only `orders::NewExecution::apply` can make, and through
/// [`Self::restore_book`] from saved state. Fees and movements reach a book through
/// [`crate::accounting`].
#[derive(Debug)]
pub struct PortfolioState {
    /// In scope order.
    books: Box<[Held]>,
    pub(crate) grace: Duration,
    pub(crate) report_max_age: Duration,
    pub(crate) comparison_step: usize,
    /// Report rows and foreign evidence per book.
    report_capacity: (usize, usize),
    /// The fee ids one step is publishing, with room for every waiting fee. Empty between
    /// steps and not part of the state.
    scratch: Vec<FeeId>,
}

impl PartialEq for PortfolioState {
    fn eq(&self, other: &Self) -> bool {
        self.books == other.books
            && self.grace == other.grace
            && self.report_max_age == other.report_max_age
            && self.comparison_step == other.comparison_step
    }
}

impl Eq for PortfolioState {}

impl PortfolioState {
    /// The rows and foreign evidence each book has room for, to size a saved form.
    #[must_use]
    pub fn report_capacity(&self) -> (usize, usize) {
        self.report_capacity
    }

    /// Every book, in scope order.
    pub fn books(&self) -> impl ExactSizeIterator<Item = &Book> {
        self.books.iter().map(|held| &held.book)
    }

    /// The book of `scope`, if it is configured.
    #[must_use]
    pub fn book(&self, scope: &Scope) -> Option<&Book> {
        self.held(scope).map(|held| &held.book)
    }

    /// How many changes the book of `scope` has had.
    #[must_use]
    pub fn revision(&self, scope: &Scope) -> Option<u64> {
        self.held(scope).map(|held| held.revision)
    }

    /// Replace the book of `scope` and its revision with saved ones, as [`Book::restore`]
    /// does. Each fill that opened a position and each admitted fee, movement and conversion raised
    /// the revision, so a lower revision than their number is refused. A refusal changes nothing.
    pub fn restore_book<C, P, L, F, M, V, FT, MT, A>(
        &mut self,
        scope: &Scope,
        revision: u64,
        cash: C,
        positions: P,
        accounting: RestoredAccounting<F, M, V, FT, MT, A>,
    ) -> Result<(), BookingError>
    where
        C: IntoIterator<Item = Balance> + Clone,
        P: IntoIterator<Item = RestoredPosition<L>> + Clone,
        L: IntoIterator<Item = (Decimal, Price, Option<Timestamp>)> + Clone,
        F: IntoIterator<Item = RestoredFee> + Clone,
        M: IntoIterator<Item = CashMovement> + Clone,
        V: IntoIterator<Item = CashConversion> + Clone,
        FT: IntoIterator<Item = Balance> + Clone,
        MT: IntoIterator<Item = MovementTotals> + Clone,
        A: IntoIterator<Item = AdoptionRecord> + Clone,
    {
        let held = self
            .find(scope)
            .and_then(|index| self.books.get_mut(index))
            .ok_or(BookingError::UnknownBook)?;
        let opened = u64::try_from(
            positions
                .clone()
                .into_iter()
                .count()
                .saturating_add(accounting.fees.clone().into_iter().count())
                .saturating_add(accounting.movements.clone().into_iter().count())
                .saturating_add(accounting.conversions.clone().into_iter().count()),
        );
        if opened.map_or(true, |opened| opened > revision) {
            return Err(ApplyError::BrokenState.into());
        }
        held.book.restore(cash, positions, accounting)?;
        held.revision = revision;
        Ok(())
    }

    pub(crate) fn held(&self, scope: &Scope) -> Option<&Held> {
        let index = self.find(scope)?;
        self.books.get(index)
    }

    /// The book of `scope` with its number.
    pub(crate) fn find_held(&mut self, scope: &Scope) -> Option<(u32, &mut Held)> {
        let index = self.find(scope)?;
        Some((u32::try_from(index).ok()?, self.books.get_mut(index)?))
    }

    /// The book numbered `index`, in scope order, and the scratch list.
    pub(crate) fn held_and_scratch(&mut self, index: u32) -> Option<(&mut Held, &mut Vec<FeeId>)> {
        let held = self.books.get_mut(usize::try_from(index).ok()?)?;
        Some((held, &mut self.scratch))
    }

    /// The fees the last booking applied, taken for publishing.
    pub(crate) fn scratch(&mut self) -> &mut Vec<FeeId> {
        &mut self.scratch
    }

    fn find(&self, scope: &Scope) -> Option<usize> {
        self.books
            .binary_search_by(|held| held.book.scope().cmp(scope))
            .ok()
    }
}

impl State for PortfolioState {
    type Config = Settings;
    type Error = SettingsError;

    fn try_new(settings: &Settings) -> Result<Self, SettingsError> {
        let books = settings.books()?;
        let mut held = Vec::new();
        held.try_reserve_exact(books.len())
            .map_err(|_| SettingsError::Memory)?;
        for ((book, sources, left_out), (view, ..)) in books.into_iter().zip(settings.books()?) {
            let reports = Reports::try_new(
                view,
                settings.capacity.report_rows,
                settings.capacity.foreign_evidence,
            )
            .ok_or(SettingsError::Memory)?;
            held.push(Held {
                left_out: left_out.into(),
                book,
                revision: 0,
                sources,
                reports,
            });
        }
        let mut scratch = Vec::new();
        scratch
            .try_reserve_exact(settings.waiting_fee_capacity)
            .map_err(|_| SettingsError::Memory)?;
        Ok(Self {
            books: held.into_boxed_slice(),
            grace: Duration::from_nanos(settings.fee_execution_grace),
            report_max_age: Duration::from_nanos(settings.report_max_age),
            comparison_step: settings.capacity.comparison_step,
            report_capacity: (settings.capacity.report_rows, settings.capacity.foreign_evidence),
            scratch,
        })
    }

    /// `source` must have been built from the same settings.
    fn copy_from(&mut self, source: &Self) {
        debug_assert_eq!(self.books.len(), source.books.len());
        for (held, from) in self.books.iter_mut().zip(&source.books) {
            held.book.copy_from(&from.book);
            held.reports.copy_from(&from.reports);
            held.revision = from.revision;
        }
    }
}

/// Books the fill in the book of its venue and account, through [`Book`]'s own `FillBook`,
/// which applies the fees waiting for the execution in the same step.
impl FillBook for PortfolioState {
    type Error = BookingError;

    fn book(&mut self, booking: Booking<'_>) -> Result<(), BookingError> {
        let scope = booking.execution().scope;
        let held = self
            .find(&scope)
            .and_then(|index| self.books.get_mut(index))
            .ok_or(BookingError::UnknownBook)?;
        // Checked before the book changes: a refusal changes nothing.
        let revision = held
            .revision
            .checked_add(1)
            .ok_or(BookingError::RevisionExhausted)?;
        // Noted before booking applies them, in the fee-id order it uses.
        self.scratch.clear();
        let execution = booking.execution().fill.execution_id;
        self.scratch
            .extend(held.book.waiting_for(&execution).map(portfolio::ExecutionFee::id));
        let executed_at = booking.execution().fill.executed_at;
        held.book.book(booking)?;
        // What this booking posted, for the reports' alignment.
        held.reports.posted(executed_at);
        for id in &self.scratch {
            if let Some((fee, _)) = held.book.fee(id) {
                held.reports.posted(fee.effective_at());
            }
        }
        held.revision = revision;
        Ok(())
    }
}
