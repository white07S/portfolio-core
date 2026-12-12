//! The node's source of cash movements from a file.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use clock::{Clock, Timestamp};
use csv::StringRecord;
use ids::{EvidenceId, MovementId};
use money::Currency;
use node::{AccountingInput, SourceTag};
use node_runtime::{Arrivals, External};
use orders::Scope;
use portfolio::{Balance, CashMovement, MovementKind};
use portfolio_engine::AccountingKind;
use rust_decimal::Decimal;
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::file::{Common, Feed, column, parse, read};
use crate::poll::{Fault, NoBook, Polled, find_book};
use crate::settings::MovementsSettings;

/// Something of the file that will not reach the node.
pub type MovementsFault = Fault<MovementsFaultKind>;

/// Why the file, or one row of it, is refused. Nothing carries a path, an amount or an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MovementsFaultKind {
    #[error("the file is not there")]
    Missing,
    #[error("the file cannot be read or is not a regular file")]
    Unreadable,
    #[error("the file is longer than max_rows allows")]
    TooLarge,
    #[error("the file does not end with a line break, so it may be unfinished")]
    Incomplete,
    #[error("the file is not CSV with the columns id, kind, currency, amount, effective_at and evidence")]
    Malformed,
    #[error("the file has more than max_rows rows")]
    TooManyRows,
    #[error("the row's kind is not deposit, withdrawal, interest, dividend or charge")]
    UnknownKind,
    #[error("the row's amount is not exact decimal text, is zero or has a sign its kind does not allow")]
    BadAmount,
    #[error("the row's currency is not one of the book's")]
    BadCurrency,
    #[error("the row's effective_at is not a time in UTC, like 2026-01-05T10:30:00Z")]
    BadTime,
    #[error("the row's id is missing or not a movement id")]
    BadId,
    #[error("the row's evidence is missing or not an evidence id")]
    BadEvidence,
    #[error("the row differs from another row, or an earlier delivery, of its id")]
    Conflict,
    #[error("the task that reads the file ended; no further movement will be delivered")]
    TaskEnded,
}

/// Why the source could not start.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StartError {
    #[error("movements.poll_interval must be above zero")]
    ZeroPollInterval,
    #[error("movements.max_rows must be above zero")]
    ZeroRows,
    #[error("movements.venue and movements.account are not those of a book in portfolio.books")]
    NoBook,
    #[error("the book's opening_cash holds no valid currency")]
    NoCurrency,
    #[error("portfolio.books must bind movements.source_tag for a cash movement of the book")]
    NotBound,
    #[error("the source must be started inside a Tokio runtime")]
    NoRuntime,
}

/// An [`Arrivals`] source of cash movements read from a file.
///
/// Each row is delivered once per run, in the file's order, once it is effective; rows added
/// later are delivered when the file is next read, and a new start delivers every row again. If the task that reads ends,
/// by a panic or with its runtime, that is reported as [`MovementsFaultKind::TaskEnded`] and it is
/// not started again. Dropping the source stops the reads and is not reported.
#[derive(Debug)]
pub struct MovementsSource(Polled);

impl MovementsSource {
    /// Checks the settings against the portfolio's, which say which book the file is for, its
    /// currencies and the sources that may report its movements, and starts reading.
    ///
    /// `clock` must agree with the runner's: a row dated after its time is held back until it
    /// is effective, which the book would otherwise refuse. The receiver yields the faults. Take them: the source waits while the channel is full.
    /// Dropping the receiver discards them.
    pub fn start(
        settings: &MovementsSettings,
        portfolio: &portfolio_engine::Settings,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Result<(Self, mpsc::Receiver<MovementsFault>), StartError> {
        let runtime = Handle::try_current().map_err(|_| StartError::NoRuntime)?;
        if settings.poll_interval == 0 {
            return Err(StartError::ZeroPollInterval);
        }
        let feed = feed(settings, portfolio)?;
        let (polled, faults) = Polled::start(
            &runtime,
            feed,
            SourceTag::new(settings.source_tag),
            PathBuf::from(&settings.path),
            Duration::from_millis(settings.poll_interval),
            clock,
        );
        Ok((Self(polled), faults))
    }
}

impl Arrivals for MovementsSource {
    fn poll_input(&mut self, context: &mut Context<'_>) -> Poll<External> {
        self.0.poll_input(context)
    }

    fn poll_gap(&mut self, context: &mut Context<'_>) -> Poll<SourceTag> {
        self.0.poll_gap(context)
    }
}

/// Why the movements of a file could not be read whole.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReadError {
    #[error(transparent)]
    Start(#[from] StartError),
    /// The file, or one row of it, is refused; `row` is its line, if one line is at fault.
    #[error("the movements file is refused: {kind}{}", row.map_or_else(String::new, |line| format!(" (line {line})")))]
    Refused {
        kind: MovementsFaultKind,
        row: Option<u64>,
    },
}

/// The movements of the file, in its order, for a caller that delivers them itself at their
/// times, such as a run on recorded data. The settings are checked as [`MovementsSource::start`]
/// checks them, except `poll_interval`, which is not used; the file is read once, and nothing is
/// returned if it, or any row of it, is refused.
///
/// # Errors
/// What cannot work, and the first fault of the file.
pub fn read_movements(
    settings: &MovementsSettings,
    portfolio: &portfolio_engine::Settings,
) -> Result<Vec<CashMovement>, ReadError> {
    let feed = feed(settings, portfolio)?;
    let refused = |kind, row| ReadError::Refused { kind, row };
    let kind = MovementsFeed::kind;
    let bytes = read(Path::new(&settings.path), settings.max_rows)
        .map_err(|common| refused(kind(common), None))?
        .ok_or_else(|| refused(kind(Common::Unreadable), None))?;
    let table = parse(&bytes, &feed).map_err(|fault| refused(fault.kind, fault.row))?;
    if let Some(fault) = table.refused.first() {
        return Err(refused(fault.kind, fault.row));
    }
    Ok(table.items.into_iter().map(|row| row.item).collect())
}

const CASH_KINDS: [AccountingKind; 5] = [
    AccountingKind::Deposit,
    AccountingKind::Withdrawal,
    AccountingKind::Interest,
    AccountingKind::Dividend,
    AccountingKind::Charge,
];

fn feed(
    settings: &MovementsSettings,
    portfolio: &portfolio_engine::Settings,
) -> Result<MovementsFeed, StartError> {
    if settings.max_rows == 0 {
        return Err(StartError::ZeroRows);
    }
    let held = find_book(
        portfolio,
        &settings.venue,
        &settings.account,
        settings.source_tag,
        &CASH_KINDS,
    )
    .map_err(|no| match no {
        NoBook::Missing => StartError::NoBook,
        NoBook::NotBound => StartError::NotBound,
    })?;
    // Both are valid ids already, so this fails for no book that could be found above.
    let scope =
        Scope::new(settings.venue.as_str(), settings.account.as_str()).map_err(|_| StartError::NoBook)?;
    let currencies: Vec<Currency> = held
        .opening_cash
        .iter()
        .filter_map(|cash| cash.balance().ok().map(|balance| balance.currency()))
        .collect();
    if currencies.is_empty() {
        return Err(StartError::NoCurrency);
    }
    Ok(MovementsFeed {
        scope,
        currencies,
        max_rows: settings.max_rows,
    })
}

/// What the movements' rows are checked against: the book they are for and the cash it holds.
#[derive(Debug)]
pub(crate) struct MovementsFeed {
    scope: Scope,
    currencies: Vec<Currency>,
    max_rows: u32,
}

/// Where each column the reader takes is.
pub(crate) struct Columns {
    id: usize,
    kind: usize,
    currency: usize,
    amount: usize,
    effective_at: usize,
    evidence: usize,
}

impl Feed for MovementsFeed {
    type Id = MovementId;
    type Item = CashMovement;
    type Kind = MovementsFaultKind;
    type Columns = Columns;

    fn kind(common: Common) -> MovementsFaultKind {
        match common {
            Common::Missing => MovementsFaultKind::Missing,
            Common::Unreadable => MovementsFaultKind::Unreadable,
            Common::TooLarge => MovementsFaultKind::TooLarge,
            Common::Incomplete => MovementsFaultKind::Incomplete,
            Common::Malformed => MovementsFaultKind::Malformed,
            Common::TooManyRows => MovementsFaultKind::TooManyRows,
            Common::BadId => MovementsFaultKind::BadId,
            Common::Conflict => MovementsFaultKind::Conflict,
            Common::TaskEnded => MovementsFaultKind::TaskEnded,
        }
    }

    fn max_rows(&self) -> u32 {
        self.max_rows
    }

    fn columns(header: &StringRecord) -> Option<Columns> {
        Some(Columns {
            id: column(header, "id")?,
            kind: column(header, "kind")?,
            currency: column(header, "currency")?,
            amount: column(header, "amount")?,
            effective_at: column(header, "effective_at")?,
            evidence: column(header, "evidence")?,
        })
    }

    fn id(record: &StringRecord, columns: &Columns) -> Option<MovementId> {
        MovementId::new(record.get(columns.id).unwrap_or_default()).ok()
    }

    fn item(
        &self,
        record: &StringRecord,
        columns: &Columns,
        id: MovementId,
    ) -> Result<CashMovement, MovementsFaultKind> {
        use MovementsFaultKind as Kind;
        let cell = |index: usize| record.get(index).unwrap_or_default();
        let evidence = EvidenceId::new(cell(columns.evidence)).map_err(|_| Kind::BadEvidence)?;
        let kind = match cell(columns.kind) {
            "deposit" => MovementKind::Deposit,
            "withdrawal" => MovementKind::Withdrawal,
            "interest" => MovementKind::Interest,
            "dividend" => MovementKind::Dividend,
            "charge" => MovementKind::Charge,
            _ => return Err(Kind::UnknownKind),
        };
        let currency = self
            .currencies
            .iter()
            .find(|currency| currency.code() == cell(columns.currency))
            .ok_or(Kind::BadCurrency)?;
        // The book keeps an amount as it is, even finer than the currency's unit. Normalized, so
        // that the journal, which writes decimals normalized, replays the amount the turn applied.
        let amount = Decimal::from_str_exact(cell(columns.amount))
            .map_err(|_| Kind::BadAmount)?
            .normalize();
        let effective_at = effective_at(cell(columns.effective_at)).ok_or(Kind::BadTime)?;
        CashMovement::new(
            self.scope,
            id,
            kind,
            Balance::new(amount, *currency),
            effective_at,
            evidence,
        )
        .map_err(|_| Kind::BadAmount)
    }

    fn id_of(item: &CashMovement) -> MovementId {
        item.id()
    }

    fn input(item: &CashMovement) -> AccountingInput {
        AccountingInput::Movement(*item)
    }

    /// The book refuses a movement whose time is ahead of the node's and does not ask for it
    /// again: it is held back, and sent at a later poll.
    fn due(item: &CashMovement, now: Timestamp) -> bool {
        item.effective_at() <= now
    }
}

/// A time of day in UTC, written with its `Z`: `2026-01-05T10:30:00Z`.
fn effective_at(text: &str) -> Option<Timestamp> {
    if !text.ends_with('Z') {
        return None;
    }
    let at: jiff::Timestamp = text.parse().ok()?;
    i64::try_from(at.as_nanosecond())
        .ok()
        .map(Timestamp::from_unix_nanos)
}
