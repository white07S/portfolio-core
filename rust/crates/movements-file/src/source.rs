//! The node's source of cash movements from the file.
//!
//! One task reads the file at every poll interval and hands the node each movement it has not
//! handed over yet. The source decides nothing about the book: the portfolio engine takes a
//! movement only from a source bound to the book for its kind, answers the same movement again
//! as a duplicate and a different one under the same id as a conflict.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use clock::Clock;
use ids::MovementId;
use money::Currency;
use node::{AccountingInput, Input, SourceTag};
use node_runtime::{Arrivals, External};
use orders::Scope;
use portfolio::CashMovement;
use portfolio_engine::AccountingKind;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{self, OwnedPermit};
use tokio::task::JoinSet;

use crate::file::{Book, Fetched, Refused, Table, fetch};
use crate::settings::MovementsSettings;

/// Movements and faults waiting for the node and the program; the reader waits when full.
const QUEUE: usize = 16;

/// Something of the file that will not reach the node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MovementsFault {
    pub source: SourceTag,
    /// The line of the file, if one line is at fault.
    pub row: Option<u64>,
    pub kind: MovementsFaultKind,
}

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
pub struct MovementsSource {
    inputs: mpsc::Receiver<External>,
    _reader: JoinSet<()>,
}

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
        let book = book(settings, portfolio)?;
        let (input_sender, inputs) = mpsc::channel(QUEUE);
        // One more for the task's end, kept apart from the faults that wait to be taken.
        let (fault_sender, faults) = mpsc::channel(QUEUE.saturating_add(1));
        let source = SourceTag::new(settings.source_tag);
        let ending = Ending {
            source,
            room: fault_sender.clone().try_reserve_owned().ok(),
            client: input_sender.clone(),
        };
        let reader = Reader {
            source,
            path: PathBuf::from(&settings.path),
            poll_interval: Duration::from_millis(settings.poll_interval),
            book: Arc::new(book),
            clock,
            inputs: input_sender,
            faults: fault_sender,
        };
        let task = async move {
            let _ending = ending;
            reader.run().await;
        };
        let mut tasks = JoinSet::new();
        tasks.spawn_on(task, &runtime);
        Ok((
            Self {
                inputs,
                _reader: tasks,
            },
            faults,
        ))
    }
}

const CASH_KINDS: [AccountingKind; 5] = [
    AccountingKind::Deposit,
    AccountingKind::Withdrawal,
    AccountingKind::Interest,
    AccountingKind::Dividend,
    AccountingKind::Charge,
];

fn book(settings: &MovementsSettings, portfolio: &portfolio_engine::Settings) -> Result<Book, StartError> {
    if settings.poll_interval == 0 {
        return Err(StartError::ZeroPollInterval);
    }
    if settings.max_rows == 0 {
        return Err(StartError::ZeroRows);
    }
    let held = portfolio
        .books
        .iter()
        .find(|book| book.venue == settings.venue && book.account == settings.account)
        .ok_or(StartError::NoBook)?;
    // A source bound for none of the cash kinds would have every movement refused by the engine.
    let bound = held.accounting_sources.iter().any(|bound| {
        bound.source == settings.source_tag && bound.kinds.iter().any(|kind| CASH_KINDS.contains(kind))
    });
    if !bound {
        return Err(StartError::NotBound);
    }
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
    Ok(Book {
        scope,
        currencies,
        max_rows: settings.max_rows,
    })
}

/// Held by the reading task, so that it reports the task's end however it comes: a panic, or the
/// task being dropped with its runtime.
struct Ending {
    source: SourceTag,
    room: Option<OwnedPermit<MovementsFault>>,
    /// Closed once the source is dropped, whose end is not a fault.
    client: mpsc::Sender<External>,
}

impl Drop for Ending {
    fn drop(&mut self) {
        if !self.client.is_closed()
            && let Some(room) = self.room.take()
        {
            room.send(MovementsFault {
                source: self.source,
                row: None,
                kind: MovementsFaultKind::TaskEnded,
            });
        }
    }
}

impl Arrivals for MovementsSource {
    fn poll_input(&mut self, context: &mut Context<'_>) -> Poll<External> {
        match self.inputs.poll_recv(context) {
            Poll::Ready(Some(external)) => Poll::Ready(external),
            Poll::Ready(None) | Poll::Pending => Poll::Pending,
        }
    }

    /// What was not delivered is still in the file, so nothing is lost on the way.
    fn poll_gap(&mut self, _: &mut Context<'_>) -> Poll<SourceTag> {
        Poll::Pending
    }
}

struct Reader {
    source: SourceTag,
    path: PathBuf,
    poll_interval: Duration,
    book: Arc<Book>,
    clock: Arc<dyn Clock + Send + Sync>,
    inputs: mpsc::Sender<External>,
    faults: mpsc::Sender<MovementsFault>,
}

/// What the last read found, so that a fault is reported when it appears and not at every poll.
#[derive(Default)]
struct Seen {
    bytes: Option<Arc<[u8]>>,
    failed: Option<Refused>,
    table: Table,
    /// What was delivered in this run, by id, for the ids the file still holds: a row that
    /// leaves the file and comes back is sent again, and the book answers it.
    delivered: BTreeMap<MovementId, CashMovement>,
}

impl Reader {
    async fn run(self) {
        let mut seen = Seen::default();
        loop {
            let (file, book, previous) = (self.path.clone(), Arc::clone(&self.book), seen.bytes.clone());
            let outcome = tokio::task::spawn_blocking(move || fetch(&file, &book, previous.as_ref())).await;
            // The task is not cancelled and does not panic; if it did, read again later.
            if let Ok(outcome) = outcome {
                self.take(outcome, &mut seen).await;
            }
            if !self.deliver(&mut seen).await {
                return;
            }
            tokio::time::sleep(self.poll_interval).await;
        }
    }

    /// Replace what is known of the file with a new read of it.
    async fn take(&self, outcome: Fetched, seen: &mut Seen) {
        let result = match outcome {
            Fetched::Unchanged | Fetched::Dropped => return,
            Fetched::Changed(bytes, result) => {
                seen.bytes = Some(bytes);
                result
            }
            Fetched::Failed(refused) => {
                seen.bytes = None;
                if seen.failed == Some(refused) {
                    return;
                }
                Err(refused)
            }
        };
        match result {
            Ok(table) => {
                seen.failed = None;
                seen.table = table;
                let held: BTreeMap<_, _> = seen
                    .table
                    .movements
                    .iter()
                    .map(|row| (row.movement.id(), ()))
                    .collect();
                seen.delivered.retain(|id, _| held.contains_key(id));
                for refused in &seen.table.refused {
                    self.report(*refused).await;
                }
                self.report_changes(seen).await;
            }
            Err(refused) => {
                // Nothing is delivered from an earlier file once this one is refused.
                seen.failed = Some(refused);
                seen.table = Table::default();
                self.report(refused).await;
            }
        }
    }

    /// A movement the node has cannot be changed by a later file.
    async fn report_changes(&self, seen: &Seen) {
        for row in &seen.table.movements {
            if seen
                .delivered
                .get(&row.movement.id())
                .is_some_and(|sent| *sent != row.movement)
            {
                self.report(Refused {
                    kind: MovementsFaultKind::Conflict,
                    row: Some(row.line),
                })
                .await;
            }
        }
    }

    async fn report(&self, refused: Refused) {
        let fault = MovementsFault {
            source: self.source,
            row: refused.row,
            kind: refused.kind,
        };
        // Nobody listening is the caller's choice.
        let _ = self.faults.send(fault).await;
    }

    /// Send the movements not sent yet that are effective, in the file's order. `false` once
    /// the source is dropped.
    async fn deliver(&self, seen: &mut Seen) -> bool {
        for row in &seen.table.movements {
            // The book refuses a movement whose time is ahead of the node's and does not ask
            // for it again: it is held back here, and sent at a later poll.
            if seen.delivered.contains_key(&row.movement.id())
                || row.movement.effective_at() > self.clock.now()
            {
                continue;
            }
            let input = Input::Accounting(AccountingInput::Movement(row.movement));
            let Some(external) = External::new(self.source, None, input) else {
                continue;
            };
            if self.inputs.send(external).await.is_err() {
                return false;
            }
            seen.delivered.insert(row.movement.id(), row.movement);
        }
        true
    }
}
