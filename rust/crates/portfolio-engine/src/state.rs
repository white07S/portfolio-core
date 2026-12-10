//! The partition: the books and how often each has changed.

use cache::State;
use money::Price;
use orders::{Booking, FillBook, Scope};
use portfolio::{ApplyError, Balance, Book, RestoredPosition};
use rust_decimal::Decimal;

use crate::fill::BookingError;
use crate::settings::{Settings, SettingsError};

/// A book and its revision.
#[derive(Debug, PartialEq, Eq)]
struct Held {
    book: Book,
    revision: u64,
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
/// [`Self::restore_book`] from saved state.
#[derive(Debug, PartialEq, Eq)]
pub struct PortfolioState {
    /// In scope order.
    books: Box<[Held]>,
}

impl PortfolioState {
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
    /// does. Each fill that opened a position raised the revision, so a lower revision than
    /// the number of positions is refused. A refusal changes nothing.
    pub fn restore_book<C, P, L>(
        &mut self,
        scope: &Scope,
        revision: u64,
        cash: C,
        positions: P,
    ) -> Result<(), BookingError>
    where
        C: IntoIterator<Item = Balance> + Clone,
        P: IntoIterator<Item = RestoredPosition<L>> + Clone,
        L: IntoIterator<Item = (Decimal, Price)> + Clone,
    {
        let held = self
            .find(scope)
            .and_then(|index| self.books.get_mut(index))
            .ok_or(BookingError::UnknownBook)?;
        let opened = u64::try_from(positions.clone().into_iter().count());
        if opened.map_or(true, |opened| opened > revision) {
            return Err(ApplyError::BrokenState.into());
        }
        held.book.restore(cash, positions)?;
        held.revision = revision;
        Ok(())
    }

    fn held(&self, scope: &Scope) -> Option<&Held> {
        let index = self.find(scope)?;
        self.books.get(index)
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
        held.extend(books.into_iter().map(|book| Held { book, revision: 0 }));
        Ok(Self {
            books: held.into_boxed_slice(),
        })
    }

    /// `source` must have been built from the same settings.
    fn copy_from(&mut self, source: &Self) {
        debug_assert_eq!(self.books.len(), source.books.len());
        for (held, from) in self.books.iter_mut().zip(&source.books) {
            held.book.copy_from(&from.book);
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
        held.book.book(booking)?;
        held.revision = revision;
        Ok(())
    }
}
