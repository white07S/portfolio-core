//! The node's source of the positions an account already holds, from a file read once.
//!
//! The file holds one row for each lot. The rows of one `evidence` are one holding of one
//! instrument; the source cuts a holding into adoptions of at most [`MAX_ADOPTED_LOTS`] lots and
//! names them `<evidence>#<part>`, counting parts from 1. The file is read when the source starts,
//! whole or not at all: a holding is not adopted in part. The source decides nothing about the
//! book: it takes an adoption only in the opening of a stream, answers a repeat as a duplicate
//! and other contents as a conflict.

use std::collections::{BTreeSet, VecDeque};
use std::path::Path;
use std::task::{Context, Poll};

use csv::StringRecord;
use ids::{EvidenceId, InstrumentId, StrategyTag};
use instruments::InstrumentSet;
use money::Price;
use node::{AccountingInput, Input, SourceTag};
use node_runtime::{Arrivals, External};
use orders::Scope;
use portfolio::{AdoptedLot, Adoption, MAX_ADOPTED_LOTS};
use portfolio_engine::AccountingKind;
use rust_decimal::Decimal;

use crate::file::{Common, column, csv_reader, line_of, read};
use crate::poll::{NoBook, find_book};
use crate::settings::AdoptionsSettings;

/// Why the file, or one row of it, is refused. Nothing carries a path, a quantity or an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AdoptionsFaultKind {
    #[error("the file is not there")]
    Missing,
    #[error("the file cannot be read or is not a regular file")]
    Unreadable,
    #[error("the file is longer than max_rows allows")]
    TooLarge,
    #[error("the file was written while it was read")]
    Changing,
    #[error("the file does not end with a line break, so it may be unfinished")]
    Incomplete,
    #[error("the file is not CSV with the columns evidence, instrument, quantity, cost and owner")]
    Malformed,
    #[error("the file has more than max_rows rows")]
    TooManyRows,
    #[error("the row's evidence is missing, or too long to take a part number")]
    BadEvidence,
    #[error("the row's instrument is missing or not an instrument id")]
    BadInstrument,
    #[error("the row's instrument is not one of the book's set")]
    UnknownInstrument,
    #[error("the row's quantity is not exact decimal text, or is zero")]
    BadQuantity,
    #[error("the row's cost is not a price")]
    BadCost,
    #[error("the row's owner is neither empty nor a strategy's number")]
    BadOwner,
    #[error("the rows of one evidence differ in instrument, in the sign of the quantity or in owner")]
    MixedHolding,
    #[error("the rows of one evidence are not together")]
    ScatteredHolding,
    #[error("the holding has more lots than the book's lots_per_position")]
    TooManyLots,
}

impl AdoptionsFaultKind {
    fn read(common: Common) -> Self {
        match common {
            Common::Missing => Self::Missing,
            Common::Unreadable => Self::Unreadable,
            Common::TooLarge => Self::TooLarge,
            Common::Incomplete => Self::Incomplete,
            Common::Malformed => Self::Malformed,
            Common::TooManyRows => Self::TooManyRows,
            // Rows of this file are not told apart by an id of their own, and the source is
            // not a task.
            Common::BadId | Common::Conflict | Common::TaskEnded => Self::Malformed,
        }
    }
}

/// Why the source could not start.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AdoptionsStartError {
    #[error("adoptions.max_rows must be above zero")]
    ZeroRows,
    #[error("adoptions.venue and adoptions.account are not those of a book in portfolio.books")]
    NoBook,
    #[error("portfolio.books must bind adoptions.source_tag for an adoption of the book")]
    NotBound,
    /// The file is refused whole; `row` is the line at fault, if one line is.
    #[error("the adoptions file is refused: {kind}")]
    Refused {
        kind: AdoptionsFaultKind,
        row: Option<u64>,
    },
}

/// An [`Arrivals`] source of adoptions read from a file once.
///
/// The adoptions are sent in the file's order. A second start sends them again: the book takes
/// an adoption only in the opening of a stream, so after it they are refused as outside the
/// opening, which changes nothing.
#[derive(Debug)]
pub struct AdoptionsSource {
    waiting: VecDeque<External>,
}

impl AdoptionsSource {
    /// Checks the settings against the portfolio's, which say which book the file is for, how
    /// many lots a position may hold and the sources that may report its adoptions, and reads
    /// the file against `instruments`, the set the node trades. Nothing is sent unless every
    /// row is good.
    ///
    /// # Errors
    /// What cannot work, and the first row of the file that cannot be adopted.
    pub fn start(
        settings: &AdoptionsSettings,
        portfolio: &portfolio_engine::Settings,
        instruments: &InstrumentSet,
    ) -> Result<Self, AdoptionsStartError> {
        use AdoptionsStartError as Error;
        if settings.max_rows == 0 {
            return Err(Error::ZeroRows);
        }
        let held = find_book(
            portfolio,
            &settings.venue,
            &settings.account,
            settings.source_tag,
            &[AccountingKind::Adoption],
        )
        .map_err(|no| match no {
            NoBook::Missing => Error::NoBook,
            NoBook::NotBound => Error::NotBound,
        })?;
        // Both are valid ids already, so this fails for no book that could be found above.
        let scope =
            Scope::new(settings.venue.as_str(), settings.account.as_str()).map_err(|_| Error::NoBook)?;
        let book = Book {
            scope,
            lots_per_position: held.limits.lots_per_position,
            max_rows: settings.max_rows,
            instruments,
        };
        let source = SourceTag::new(settings.source_tag);
        let adoptions = adoptions(Path::new(&settings.path), &book)
            .map_err(|(kind, row)| Error::Refused { kind, row })?;
        let waiting = adoptions
            .into_iter()
            // An accounting input is always an external one.
            .filter_map(|adoption| {
                External::new(
                    source,
                    None,
                    Input::Accounting(AccountingInput::Adoption(adoption)),
                )
            })
            .collect();
        Ok(Self { waiting })
    }
}

impl Arrivals for AdoptionsSource {
    fn poll_input(&mut self, _: &mut Context<'_>) -> Poll<External> {
        // Nothing is added once started, so an empty queue never needs a wake-up.
        self.waiting.pop_front().map_or(Poll::Pending, Poll::Ready)
    }

    fn poll_gap(&mut self, _: &mut Context<'_>) -> Poll<SourceTag> {
        Poll::Pending
    }
}

/// What the file's rows are checked against.
struct Book<'a> {
    scope: Scope,
    lots_per_position: usize,
    max_rows: u32,
    instruments: &'a InstrumentSet,
}

type Refusal = (AdoptionsFaultKind, Option<u64>);

/// Where each column is.
struct Columns {
    evidence: usize,
    instrument: usize,
    quantity: usize,
    cost: usize,
    owner: usize,
}

impl Columns {
    fn find(header: &StringRecord) -> Option<Self> {
        Some(Self {
            evidence: column(header, "evidence")?,
            instrument: column(header, "instrument")?,
            quantity: column(header, "quantity")?,
            cost: column(header, "cost")?,
            owner: column(header, "owner")?,
        })
    }
}

/// The rows of one evidence so far.
struct Holding {
    evidence: EvidenceId,
    instrument: InstrumentId,
    owner: Option<StrategyTag>,
    short: bool,
    lots: Vec<AdoptedLot>,
    /// The line of its first row.
    line: u64,
}

/// Every adoption of the file, or the first fault.
fn adoptions(path: &Path, book: &Book<'_>) -> Result<Vec<Adoption>, Refusal> {
    let bytes = read(path, book.max_rows)
        .map_err(|common| (AdoptionsFaultKind::read(common), None))?
        .ok_or((AdoptionsFaultKind::Changing, None))?;
    let malformed = |row| (AdoptionsFaultKind::Malformed, row);
    let mut reader = csv_reader(&bytes).map_err(|common| (AdoptionsFaultKind::read(common), None))?;
    let header = reader.headers().map_err(|error| malformed(line_of(&error)))?;
    let columns = Columns::find(header).ok_or_else(|| malformed(None))?;
    let mut found = Vec::new();
    let mut done = BTreeSet::new();
    let mut open: Option<Holding> = None;
    for (index, record) in reader.records().enumerate() {
        let record = record.map_err(|error| malformed(line_of(&error)))?;
        if u64::try_from(index).map_or(true, |index| index >= u64::from(book.max_rows)) {
            return Err((AdoptionsFaultKind::TooManyRows, None));
        }
        let line = record.position().map_or(0, csv::Position::line);
        let refuse = |kind| (kind, Some(line));
        let cell = |index: usize| record.get(index).unwrap_or_default();
        let evidence =
            EvidenceId::new(cell(columns.evidence)).map_err(|_| refuse(AdoptionsFaultKind::BadEvidence))?;
        let instrument = InstrumentId::new(cell(columns.instrument))
            .map_err(|_| refuse(AdoptionsFaultKind::BadInstrument))?;
        if book.instruments.get(&instrument).is_none() {
            return Err(refuse(AdoptionsFaultKind::UnknownInstrument));
        }
        let owner = owner(cell(columns.owner)).ok_or_else(|| refuse(AdoptionsFaultKind::BadOwner))?;
        let quantity = Decimal::from_str_exact(cell(columns.quantity))
            .ok()
            .filter(|quantity| !quantity.is_zero())
            .ok_or_else(|| refuse(AdoptionsFaultKind::BadQuantity))?;
        let cost = Decimal::from_str_exact(cell(columns.cost))
            .ok()
            .and_then(|cost| Price::from_decimal(cost).ok())
            .ok_or_else(|| refuse(AdoptionsFaultKind::BadCost))?;
        let lot = AdoptedLot { quantity, cost };
        let short = quantity.is_sign_negative();
        match open.as_mut() {
            Some(holding) if holding.evidence == evidence => {
                if holding.instrument != instrument || holding.owner != owner || holding.short != short {
                    return Err(refuse(AdoptionsFaultKind::MixedHolding));
                }
                if holding.lots.len() >= book.lots_per_position {
                    return Err(refuse(AdoptionsFaultKind::TooManyLots));
                }
                holding.lots.push(lot);
            }
            _ => {
                if let Some(finished) = open.take() {
                    finish(finished, book, &mut done, &mut found)?;
                }
                if done.contains(&evidence) {
                    return Err(refuse(AdoptionsFaultKind::ScatteredHolding));
                }
                // A holding of no more lots than a position holds is checked as it grows.
                if book.lots_per_position == 0 {
                    return Err(refuse(AdoptionsFaultKind::TooManyLots));
                }
                open = Some(Holding {
                    evidence,
                    instrument,
                    owner,
                    short,
                    lots: vec![lot],
                    line,
                });
            }
        }
    }
    if let Some(finished) = open {
        finish(finished, book, &mut done, &mut found)?;
    }
    Ok(found)
}

/// An empty cell is no owner; otherwise the strategy's number.
fn owner(text: &str) -> Option<Option<StrategyTag>> {
    if text.is_empty() {
        return Some(None);
    }
    text.parse().ok().map(|tag| Some(StrategyTag(tag)))
}

/// Cut a finished holding into adoptions of at most seven lots, named by their part.
fn finish(
    holding: Holding,
    book: &Book<'_>,
    done: &mut BTreeSet<EvidenceId>,
    found: &mut Vec<Adoption>,
) -> Result<(), Refusal> {
    done.insert(holding.evidence);
    let refuse = |kind| (kind, Some(holding.line));
    for (index, lots) in holding.lots.chunks(MAX_ADOPTED_LOTS).enumerate() {
        let part = index.saturating_add(1);
        let named = EvidenceId::new(format!("{}#{part}", holding.evidence))
            .map_err(|_| refuse(AdoptionsFaultKind::BadEvidence))?;
        let adoption = Adoption::new(book.scope, holding.instrument, named, holding.owner, lots)
            .map_err(|_| refuse(AdoptionsFaultKind::MixedHolding))?;
        found.push(adoption);
    }
    Ok(())
}
