//! The task that reads a file at every poll interval and hands the node each item it has not
//! handed over yet, and the check of the book a source is for.
//!
//! The reader decides nothing about the book: the portfolio engine takes an input only from a
//! source bound to the book for its kind, answers the same input again as a duplicate and a
//! different one under the same id as a conflict.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use clock::Clock;
use node::{Input, SourceTag};
use node_runtime::{Arrivals, External};
use portfolio_engine::{AccountingKind, BookSettings};
use tokio::runtime::Handle;
use tokio::sync::mpsc::{self, OwnedPermit};
use tokio::task::JoinSet;

use crate::file::{Common, Feed, Fetched, Refused, Table, fetch};

/// Items and faults waiting for the node and the program; the reader waits when full.
const QUEUE: usize = 16;

/// Something of the file that will not reach the node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fault<K> {
    pub source: SourceTag,
    /// The line of the file, if one line is at fault.
    pub row: Option<u64>,
    pub kind: K,
}

/// Why a settings section names no book that can use its source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoBook {
    /// No book of `portfolio.books` has the venue and account.
    Missing,
    /// The book does not bind the source tag for any of the kinds.
    NotBound,
}

/// The book of `venue` and `account` if it binds `source_tag` for one of `kinds`. A source bound
/// for none of them would have every input refused by the engine.
pub(crate) fn find_book<'a>(
    portfolio: &'a portfolio_engine::Settings,
    venue: &ids::VenueId,
    account: &ids::AccountId,
    source_tag: u16,
    kinds: &[AccountingKind],
) -> Result<&'a BookSettings, NoBook> {
    let held = portfolio
        .books
        .iter()
        .find(|book| book.venue == *venue && book.account == *account)
        .ok_or(NoBook::Missing)?;
    let bound = held
        .accounting_sources
        .iter()
        .any(|bound| bound.source == source_tag && bound.kinds.iter().any(|kind| kinds.contains(kind)));
    if bound { Ok(held) } else { Err(NoBook::NotBound) }
}

/// What a source of a file read at every poll is made of: the receiver of what the reading task
/// sends, and the task, which stops when this is dropped.
#[derive(Debug)]
pub(crate) struct Polled {
    inputs: mpsc::Receiver<External>,
    _reader: JoinSet<()>,
}

impl Polled {
    /// Start reading `path` on `runtime`. The receiver yields the faults.
    pub(crate) fn start<F: Feed>(
        runtime: &Handle,
        feed: F,
        source: SourceTag,
        path: PathBuf,
        poll_interval: Duration,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> (Self, mpsc::Receiver<Fault<F::Kind>>) {
        let (input_sender, inputs) = mpsc::channel(QUEUE);
        // One more for the task's end, kept apart from the faults that wait to be taken.
        let (fault_sender, faults) = mpsc::channel(QUEUE.saturating_add(1));
        let ending = Ending::<F::Kind> {
            source,
            room: fault_sender.clone().try_reserve_owned().ok(),
            client: input_sender.clone(),
            kind: F::kind(Common::TaskEnded),
        };
        let reader = Reader {
            source,
            path,
            poll_interval,
            feed: Arc::new(feed),
            clock,
            inputs: input_sender,
            faults: fault_sender,
        };
        let task = async move {
            let _ending = ending;
            reader.run().await;
        };
        let mut tasks = JoinSet::new();
        tasks.spawn_on(task, runtime);
        (
            Self {
                inputs,
                _reader: tasks,
            },
            faults,
        )
    }
}

impl Arrivals for Polled {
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

/// Held by the reading task, so that it reports the task's end however it comes: a panic, or the
/// task being dropped with its runtime.
struct Ending<K: Copy> {
    source: SourceTag,
    room: Option<OwnedPermit<Fault<K>>>,
    /// Closed once the source is dropped, whose end is not a fault.
    client: mpsc::Sender<External>,
    kind: K,
}

impl<K: Copy> Drop for Ending<K> {
    fn drop(&mut self) {
        if !self.client.is_closed()
            && let Some(room) = self.room.take()
        {
            room.send(Fault {
                source: self.source,
                row: None,
                kind: self.kind,
            });
        }
    }
}

struct Reader<F: Feed> {
    source: SourceTag,
    path: PathBuf,
    poll_interval: Duration,
    feed: Arc<F>,
    clock: Arc<dyn Clock + Send + Sync>,
    inputs: mpsc::Sender<External>,
    faults: mpsc::Sender<Fault<F::Kind>>,
}

/// What the last read found, so that a fault is reported when it appears and not at every poll.
struct Seen<F: Feed> {
    bytes: Option<Arc<[u8]>>,
    failed: Option<Refused<F::Kind>>,
    table: Table<F>,
    /// What was delivered in this run, by id, for the ids the file still holds: a row that
    /// leaves the file and comes back is sent again, and the book answers it.
    delivered: BTreeMap<F::Id, F::Item>,
}

impl<F: Feed> Reader<F> {
    async fn run(self) {
        let mut seen = Seen::<F> {
            bytes: None,
            failed: None,
            table: Table::default(),
            delivered: BTreeMap::new(),
        };
        loop {
            let (file, feed, previous) = (self.path.clone(), Arc::clone(&self.feed), seen.bytes.clone());
            let outcome = tokio::task::spawn_blocking(move || fetch(&file, &*feed, previous.as_ref())).await;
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
    async fn take(&self, outcome: Fetched<F>, seen: &mut Seen<F>) {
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
                    .items
                    .iter()
                    .map(|row| (F::id_of(&row.item), ()))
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

    /// An item the node has cannot be changed by a later file.
    async fn report_changes(&self, seen: &Seen<F>) {
        for row in &seen.table.items {
            if seen
                .delivered
                .get(&F::id_of(&row.item))
                .is_some_and(|sent| *sent != row.item)
            {
                self.report(Refused {
                    kind: F::kind(Common::Conflict),
                    row: Some(row.line),
                })
                .await;
            }
        }
    }

    async fn report(&self, refused: Refused<F::Kind>) {
        let fault = Fault {
            source: self.source,
            row: refused.row,
            kind: refused.kind,
        };
        // Nobody listening is the caller's choice.
        let _ = self.faults.send(fault).await;
    }

    /// Send the items not sent yet that are due, in the file's order. `false` once the source
    /// is dropped.
    async fn deliver(&self, seen: &mut Seen<F>) -> bool {
        for row in &seen.table.items {
            let id = F::id_of(&row.item);
            if seen.delivered.contains_key(&id) || !F::due(&row.item, self.clock.now()) {
                continue;
            }
            let Some(external) = External::new(self.source, None, Input::Accounting(F::input(&row.item)))
            else {
                continue;
            };
            if self.inputs.send(external).await.is_err() {
                return false;
            }
            seen.delivered.insert(id, row.item);
        }
        true
    }
}
