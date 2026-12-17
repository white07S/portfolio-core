//! The node's source of the positions an account already holds, from a file read once.
//!
//! The file holds one row for each lot. The rows of one `evidence` are one holding of one
//! instrument; the source cuts a holding into adoptions of at most [`MAX_ADOPTED_LOTS`] lots and
//! names them `<evidence>#<part>`, counting parts from 1. The file is read when the source starts,
//! whole or not at all: a holding is not adopted in part, and neither is the file. To keep that,
//! the start applies every adoption, in order, to a scratch book of the settings' limits and
//! opening cash, so that the book's own rules refuse what it would refuse. The source decides
//! nothing else about the book: the book takes an adoption only in the opening of a stream,
//! answers a repeat as a duplicate and other contents as a conflict.

use std::collections::{BTreeSet, VecDeque};
use std::path::Path;
use std::task::{Context, Poll};

use csv::StringRecord;
use ids::{EvidenceId, InstrumentId, StrategyTag};
use instruments::InstrumentSet;
use jiff::fmt::temporal::{DateTimePrinter, Pieces, PiecesOffset};
use money::Price;
use node::{AccountingInput, Input, SourceTag};
use node_runtime::{Arrivals, External};
use orders::Scope;
use portfolio::{AdoptedLot, Adoption, ApplyError, Capacity, MAX_ADOPTED_LOTS};
use portfolio_engine::AccountingKind;
use rust_decimal::Decimal;

use crate::file::{Common, column, csv_reader, line_of, optional_column, read};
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
    #[error("the row's evidence is missing, not an id, or too long to take a part number")]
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
    #[error("the row's opened_at is not an RFC 3339 instant representable in Unix nanoseconds")]
    BadOpenedAt,
    #[error("the rows of one evidence differ in instrument, in the sign of the quantity or in owner")]
    MixedHolding,
    #[error("the rows of one evidence are not together")]
    ScatteredHolding,
    #[error("the instrument would hold more lots than the book's lots_per_position")]
    TooManyLots,
    #[error("the file holds more instruments than the book's limits.positions")]
    TooManyInstruments,
    #[error(
        "the book would refuse the holding: a lot off the instrument's lot grid or out of range, or a sign or owner that differs from the instrument's other holdings"
    )]
    NotAdoptable,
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
    #[error("the adoptions file is refused: {kind}{}", at(.row))]
    Refused {
        kind: AdoptionsFaultKind,
        row: Option<u64>,
    },
}

fn at(row: &Option<u64>) -> String {
    row.map_or_else(String::new, |line| format!(" (line {line})"))
}

/// An [`Arrivals`] source of adoptions read from a file once.
///
/// The adoptions are sent in the file's order. A second start sends them again: the book takes
/// an adoption only in the opening of a stream, so after it they are refused as outside the
/// opening, which changes nothing.
pub struct AdoptionsSource {
    waiting: VecDeque<External>,
}

/// Only the count: the lots and the account are not for a log.
impl std::fmt::Debug for AdoptionsSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdoptionsSource")
            .field("waiting", &self.waiting.len())
            .finish()
    }
}

impl AdoptionsSource {
    /// Checks the settings against the portfolio's, which say which book the file is for, how
    /// many lots and instruments it may hold and the sources that may report its adoptions, and
    /// reads the file against `instruments`, the set the node trades. Nothing is sent unless the
    /// book of these settings would take the whole file.
    ///
    /// # Errors
    /// What cannot work, and the first row of the file that cannot be adopted.
    pub fn start(
        settings: &AdoptionsSettings,
        portfolio: &portfolio_engine::Settings,
        instruments: &InstrumentSet,
    ) -> Result<Self, AdoptionsStartError> {
        let source = SourceTag::new(settings.source_tag);
        let waiting = read_adoptions(settings, portfolio, instruments)?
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

/// The adoptions of the file, in its order, for a caller that delivers them itself, such as a
/// run on recorded data. The checks are those of [`AdoptionsSource::start`]: nothing is returned
/// unless the book of these settings would take the whole file.
///
/// # Errors
/// What cannot work, and the first row of the file that cannot be adopted.
pub fn read_adoptions(
    settings: &AdoptionsSettings,
    portfolio: &portfolio_engine::Settings,
    instruments: &InstrumentSet,
) -> Result<Vec<Adoption>, AdoptionsStartError> {
    use AdoptionsStartError as Error;
    if settings.max_rows == 0 {
        return Err(Error::ZeroRows);
    }
    find_book(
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
    let scope = Scope::new(settings.venue.as_str(), settings.account.as_str()).map_err(|_| Error::NoBook)?;
    let ledger = portfolio
        .fresh_book(&settings.venue, &settings.account)
        .and_then(Result::ok)
        .ok_or(Error::NoBook)?;
    let mut book = Book {
        scope,
        max_rows: settings.max_rows,
        instruments,
        ledger,
    };
    adoptions(Path::new(&settings.path), &mut book).map_err(|(kind, row)| Error::Refused { kind, row })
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

/// What the file's rows are checked against: the instruments, and a scratch book that takes
/// every adoption as the real one will.
struct Book<'a> {
    scope: Scope,
    max_rows: u32,
    instruments: &'a InstrumentSet,
    ledger: portfolio::Book,
}

type Refusal = (AdoptionsFaultKind, Option<u64>);

/// Where each column is.
struct Columns {
    evidence: usize,
    instrument: usize,
    quantity: usize,
    cost: usize,
    owner: usize,
    opened_at: Option<usize>,
}

impl Columns {
    fn find(header: &StringRecord) -> Option<Self> {
        Some(Self {
            evidence: column(header, "evidence")?,
            instrument: column(header, "instrument")?,
            quantity: column(header, "quantity")?,
            cost: column(header, "cost")?,
            owner: column(header, "owner")?,
            opened_at: optional_column(header, "opened_at")?,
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
fn adoptions(path: &Path, book: &mut Book<'_>) -> Result<Vec<Adoption>, Refusal> {
    let bytes = fetched(read(path, book.max_rows))?;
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
        let opened_at = match columns.opened_at.map(cell) {
            None | Some("") => None,
            Some(text) => Some(opening_time(text).ok_or_else(|| refuse(AdoptionsFaultKind::BadOpenedAt))?),
        };
        let lot = AdoptedLot {
            quantity,
            cost,
            opened_at,
        };
        let short = quantity.is_sign_negative();
        match open.as_mut() {
            Some(holding) if holding.evidence == evidence => {
                if holding.instrument != instrument || holding.owner != owner || holding.short != short {
                    return Err(refuse(AdoptionsFaultKind::MixedHolding));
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

/// The file's bytes, or why it is refused: a file written while it was read is not read at all.
fn fetched(read: Result<Option<Vec<u8>>, Common>) -> Result<Vec<u8>, Refusal> {
    read.map_err(|common| (AdoptionsFaultKind::read(common), None))?
        .ok_or((AdoptionsFaultKind::Changing, None))
}

/// Jiff also accepts abbreviated times, annotations and leap seconds mapped to :59.
/// Require a lossless RFC 3339 round trip at the supplied fractional precision.
fn opening_time(text: &str) -> Option<clock::Timestamp> {
    let pieces = Pieces::parse(text).ok()?;
    let offset = pieces.to_numeric_offset()?;
    if pieces.time_zone_annotation().is_some() || offset.seconds().unsigned_abs() >= 86_400 {
        return None;
    }
    let width = if pieces.offset() == Some(PiecesOffset::Zulu) {
        "2000-01-01T00:00:00Z".len()
    } else {
        "2000-01-01T00:00:00+00:00".len()
    };
    let digits = u8::try_from(text.len().saturating_sub(width).saturating_sub(1)).ok()?;
    let printer = DateTimePrinter::new().precision(Some(digits));
    if digits > 9 || !printer.pieces_to_string(&pieces).eq_ignore_ascii_case(text) {
        return None;
    }
    let at = offset
        .to_timestamp(pieces.date().to_datetime(pieces.time()?))
        .ok()?;
    crate::file::timestamp(at)
}

/// An empty cell is no owner; otherwise the strategy's number, in plain digits.
fn owner(text: &str) -> Option<Option<StrategyTag>> {
    if text.is_empty() {
        return Some(None);
    }
    // Only the number as it is written back: not `+7` or `007`.
    let tag: u16 = text.parse().ok()?;
    (tag.to_string() == text).then_some(Some(StrategyTag(tag)))
}

/// Cut a finished holding into adoptions of at most seven lots, named by their part.
fn finish(
    holding: Holding,
    book: &mut Book<'_>,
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
            .map_err(|_| refuse(AdoptionsFaultKind::NotAdoptable))?;
        // The instrument was found in the set when the row was read.
        let spec = book
            .instruments
            .get(&holding.instrument)
            .map(|instrument| instrument.spec)
            .ok_or_else(|| refuse(AdoptionsFaultKind::UnknownInstrument))?;
        book.ledger.adopt(&adoption, &spec).map_err(|error| {
            refuse(match error {
                ApplyError::CapacityReached(Capacity::Positions) => AdoptionsFaultKind::TooManyInstruments,
                ApplyError::CapacityReached(_) => AdoptionsFaultKind::TooManyLots,
                // Whatever else the book says, it would not take the holding.
                ApplyError::ScopeMismatch
                | ApplyError::Arithmetic(_)
                | ApplyError::DuplicateCurrency
                | ApplyError::InvalidFee
                | ApplyError::InvalidAdoption
                | ApplyError::PositionHeld
                | ApplyError::InvalidCashMovement
                | ApplyError::InvalidConversion
                | ApplyError::CurrencyNotHeld
                | ApplyError::NotEffective
                | ApplyError::AccountingConflict
                | ApplyError::AssociationMismatch
                | ApplyError::WaitingFeesExceedIdentities
                | ApplyError::BrokenState
                | ApplyError::ZeroCapacity
                | ApplyError::CapacityTooLarge => AdoptionsFaultKind::NotAdoptable,
            })
        })?;
        found.push(adoption);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_written_while_it_was_read_is_refused() {
        assert_eq!(fetched(Ok(None)), Err((AdoptionsFaultKind::Changing, None)));
        assert_eq!(fetched(Ok(Some(b"x".to_vec()))), Ok(b"x".to_vec()));
        assert_eq!(
            fetched(Err(Common::TooLarge)),
            Err((AdoptionsFaultKind::TooLarge, None))
        );
    }
}
