//! The startup configuration: the `portfolio.*` settings.

use ids::{AccountId, InvalidId, VenueId};
use money::{Currency, MoneyError};
use orders::Scope;
use portfolio::{ApplyError, Balance, Book, Limits};
use rust_decimal::Decimal;
use serde::Deserialize;

/// The `portfolio` section of a node's manifest. Unknown keys are refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// One book per venue and account; not empty.
    pub books: Vec<BookSettings>,
    /// [`Limits::accounting_identities`] of every book.
    pub accounting_capacity: usize,
    /// [`Limits::waiting_fees`] of every book.
    pub waiting_fee_capacity: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct BookSettings {
    #[cfg_attr(test, schemars(with = "String"))]
    pub venue: VenueId,
    #[cfg_attr(test, schemars(with = "String"))]
    pub account: AccountId,
    /// The cash the book opens with. It must be given; an empty list is zero cash.
    pub opening_cash: Vec<CashSettings>,
    pub limits: LimitSettings,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CashSettings {
    pub currency: String,
    /// Decimal places the currency settles in.
    pub scale: u32,
    /// A decimal number as text; it may be negative.
    pub amount: String,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct LimitSettings {
    pub positions: usize,
    pub lots_per_position: usize,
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
    #[error("the memory of the portfolio partition cannot be reserved")]
    Memory,
}

impl Settings {
    /// The empty books of these settings, in scope order.
    pub(crate) fn books(&self) -> Result<Vec<Book>, SettingsError> {
        if self.books.is_empty() {
            return Err(SettingsError::NoBooks);
        }
        let mut books: Vec<Book> = Vec::new();
        books
            .try_reserve_exact(self.books.len())
            .map_err(|_| SettingsError::Memory)?;
        for (index, settings) in self.books.iter().enumerate() {
            let book = self.book(index, settings)?;
            if books.iter().any(|other| other.scope() == book.scope()) {
                return Err(SettingsError::DuplicateBook { book: index });
            }
            books.push(book);
        }
        books.sort_unstable_by_key(|book| *book.scope());
        Ok(books)
    }

    fn book(&self, index: usize, settings: &BookSettings) -> Result<Book, SettingsError> {
        let cash = |source| SettingsError::Cash { book: index, source };
        let mut opening = Vec::new();
        opening
            .try_reserve_exact(settings.opening_cash.len())
            .map_err(|_| SettingsError::Memory)?;
        for held in &settings.opening_cash {
            let currency = Currency::new(&held.currency, held.scale).map_err(cash)?;
            let amount = Decimal::from_str_exact(&held.amount).map_err(|_| cash(MoneyError::Inexact))?;
            opening.push(Balance::new(amount, currency));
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
