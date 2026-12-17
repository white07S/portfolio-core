//! The startup configuration: the `portfolio.*` settings.

use ids::{AccountId, InvalidId, VenueId};
use market_data::SourceTag;
use money::{Currency, MoneyError};
use orders::Scope;
use portfolio::{ApplyError, Balance, Book, Limits};
use rust_decimal::Decimal;
use serde::Deserialize;

use crate::accounting::AccountingKind;

/// The sources bound to one book, each with the bits of the kinds it may report.
pub(crate) type Sources = Box<[(SourceTag, u16)]>;

/// A book with the immutable bindings that follow it into scope order.
pub(crate) type ConfiguredBook<'a> = (Book, Sources, &'a [portfolio::LeftOut]);

/// The `portfolio` section of a node's manifest. Unknown keys are refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// One book per venue and account; not empty.
    pub books: Vec<BookSettings>,
    /// The most fees, cash movements and conversions each book remembers; positive. None is evicted.
    pub accounting_capacity: usize,
    /// The most fees each book holds waiting for their execution; positive, at most
    /// `accounting_capacity`.
    pub waiting_fee_capacity: usize,
    /// Nanoseconds from its first admission a fee may wait for its execution before it is overdue
    /// and its account is asked to halt; positive.
    pub fee_execution_grace: u64,
    /// Nanoseconds from a report's cutoff its agreement lasts; at the end the account is asked to
    /// halt unless a later report agreed. Positive.
    pub report_max_age: u64,
    /// The storage and per-turn work of reports.
    pub capacity: ReportCapacity,
}

/// What each book reserves for reports, and how much of a comparison one turn does.
#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ReportCapacity {
    /// The most position, cash and execution rows of one report, together; positive.
    pub report_rows: usize,
    /// The most comparison steps of one turn; positive. A step visits one row or compares one
    /// cash balance.
    pub comparison_step: usize,
    /// The most executions a book holds foreign evidence for; positive. None is evicted.
    pub foreign_evidence: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct BookSettings {
    /// Venue id.
    #[cfg_attr(test, schemars(with = "String"))]
    pub venue: VenueId,
    /// Account id.
    #[cfg_attr(test, schemars(with = "String"))]
    pub account: AccountId,
    /// The cash the book opens with. It must be given; an empty list is zero cash.
    pub opening_cash: Vec<CashSettings>,
    /// Immutable report expectations supplied by the composition from orders_client.left_out.
    #[serde(skip)]
    pub left_out: Vec<portfolio::LeftOut>,
    /// What the book may hold, reserved at startup.
    pub limits: LimitSettings,
    /// Which sources may report which fees, movements, conversions and adoptions of this book, and confirm
    /// its executions. An empty list accepts none. A source bound for `confirmation` is bound for no
    /// other kind of this book.
    pub accounting_sources: Vec<SourceSettings>,
}

/// One source bound to a book. The input port gives the source tag; a payload cannot.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct SourceSettings {
    /// The source tag the input port gives its inputs; each once per book.
    pub source: u16,
    /// The kinds it may report; not empty.
    pub kinds: Vec<AccountingKind>,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CashSettings {
    /// Currency code.
    pub currency: String,
    /// Decimal places the currency settles in.
    pub scale: u32,
    /// A decimal number as text; it may be negative.
    pub amount: String,
}

impl CashSettings {
    /// The configured balance.
    ///
    /// # Errors
    /// A currency or an amount that is not exact.
    pub fn balance(&self) -> Result<Balance, MoneyError> {
        let currency = Currency::new(&self.currency, self.scale)?;
        let amount = Decimal::from_str_exact(&self.amount).map_err(|_| MoneyError::Inexact)?;
        Ok(Balance::new(amount, currency))
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct LimitSettings {
    /// The most instruments with a position, flat ones included; positive.
    pub positions: usize,
    /// The most open FIFO lots in one position; positive.
    pub lots_per_position: usize,
    /// The most cash currencies, opening ones included; positive.
    pub currencies: usize,
}

/// A configuration refused at startup. `book` is the position in `portfolio.books`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SettingsError {
    #[error("portfolio.books must not be empty")]
    NoBooks,
    #[error("portfolio.books[{book}] repeats the venue and account of an earlier book")]
    DuplicateBook { book: usize },
    #[error("portfolio.books[{book}]: {source}")]
    Scope { book: usize, source: InvalidId },
    #[error("portfolio.books[{book}].opening_cash: {source}")]
    Cash { book: usize, source: MoneyError },
    #[error("portfolio.books[{book}]: {source}")]
    Book { book: usize, source: ApplyError },
    #[error("portfolio.fee_execution_grace must be positive")]
    ZeroGrace,
    #[error("portfolio.report_max_age must be positive")]
    ZeroReportAge,
    #[error("every portfolio.capacity must be positive")]
    ZeroReportCapacity,
    #[error("portfolio.books[{book}].accounting_sources: each source once, with kinds, each kind once")]
    Sources { book: usize },
    #[error(
        "portfolio.books[{book}].accounting_sources: source {tag} is bound for confirmation, so it may report no other kind of this book"
    )]
    ConfirmationNotAlone { book: usize, tag: u16 },
    #[error("the memory of the portfolio partition cannot be reserved")]
    Memory,
}

impl Settings {
    /// The empty books of these settings with their sources, in scope order.
    pub(crate) fn books(&self) -> Result<Vec<ConfiguredBook<'_>>, SettingsError> {
        if self.books.is_empty() {
            return Err(SettingsError::NoBooks);
        }
        if self.fee_execution_grace == 0 {
            return Err(SettingsError::ZeroGrace);
        }
        if self.report_max_age == 0 {
            return Err(SettingsError::ZeroReportAge);
        }
        let capacity = self.capacity;
        if capacity.report_rows == 0 || capacity.comparison_step == 0 || capacity.foreign_evidence == 0 {
            return Err(SettingsError::ZeroReportCapacity);
        }
        let mut books: Vec<ConfiguredBook<'_>> = Vec::new();
        books
            .try_reserve_exact(self.books.len())
            .map_err(|_| SettingsError::Memory)?;
        for (index, settings) in self.books.iter().enumerate() {
            let book = self.book(index, settings)?;
            if books.iter().any(|(other, ..)| other.scope() == book.scope()) {
                return Err(SettingsError::DuplicateBook { book: index });
            }
            books.push((book, Self::sources(index, settings)?, &settings.left_out));
        }
        books.sort_unstable_by_key(|(book, ..)| *book.scope());
        Ok(books)
    }

    /// A new book of `venue` and `account` as the engine starts it: the same limits and opening
    /// cash, nothing adopted. A reader of a file that must be taken whole tries it on this book,
    /// so that the engine's own rules decide. `None` if no book has the venue and account.
    ///
    /// # Errors
    /// The same as starting the engine with these settings.
    pub fn fresh_book(&self, venue: &VenueId, account: &AccountId) -> Option<Result<Book, SettingsError>> {
        let index = self
            .books
            .iter()
            .position(|book| book.venue == *venue && book.account == *account)?;
        self.books.get(index).map(|settings| self.book(index, settings))
    }

    fn book(&self, index: usize, settings: &BookSettings) -> Result<Book, SettingsError> {
        let cash = |source| SettingsError::Cash { book: index, source };
        let mut opening = Vec::new();
        opening
            .try_reserve_exact(settings.opening_cash.len())
            .map_err(|_| SettingsError::Memory)?;
        for held in &settings.opening_cash {
            opening.push(held.balance().map_err(cash)?);
        }
        let limits = Limits {
            positions: settings.limits.positions,
            lots_per_position: settings.limits.lots_per_position,
            currencies: settings.limits.currencies,
            accounting_identities: self.accounting_capacity,
            waiting_fees: self.waiting_fee_capacity,
        };
        let scope = Scope::new(settings.venue.as_str(), settings.account.as_str())
            .map_err(|source| SettingsError::Scope { book: index, source })?;
        Book::new(scope, limits, opening).map_err(|source| SettingsError::Book { book: index, source })
    }

    /// The sources bound to the book at `index`, each with the bits of its kinds.
    fn sources(index: usize, book: &BookSettings) -> Result<Sources, SettingsError> {
        let refused = SettingsError::Sources { book: index };
        let mut sources: Vec<(SourceTag, u16)> = Vec::new();
        sources
            .try_reserve_exact(book.accounting_sources.len())
            .map_err(|_| SettingsError::Memory)?;
        for settings in &book.accounting_sources {
            let source = SourceTag::new(settings.source);
            let mut kinds = 0_u16;
            for kind in &settings.kinds {
                if kinds & kind.bit() != 0 {
                    return Err(refused);
                }
                kinds |= kind.bit();
            }
            if kinds == 0 || sources.iter().any(|(bound, _)| *bound == source) {
                return Err(refused);
            }
            let confirmation = AccountingKind::Confirmation.bit();
            if kinds & confirmation != 0 && kinds != confirmation {
                return Err(SettingsError::ConfirmationNotAlone {
                    book: index,
                    tag: settings.source,
                });
            }
            sources.push((source, kinds));
        }
        Ok(sources.into_boxed_slice())
    }
}

#[cfg(test)]
mod tests {
    use super::Settings;

    // The committed schema is what the README's configuration reference is checked against.
    #[test]
    fn the_committed_schema_is_the_schema_of_the_settings() {
        let generated = serde_json::to_string_pretty(&schemars::schema_for!(Settings)).unwrap() + "\n";
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/config-schema.json");
        if std::env::var_os("UPDATE_CONFIG_SCHEMA").is_some() {
            std::fs::write(path, &generated).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            generated,
            "run this test with UPDATE_CONFIG_SCHEMA=1, then update the README"
        );
    }
}
