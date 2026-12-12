//! The node's source of decisions about executions it does not know, from a file.

use std::path::PathBuf;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use clock::Clock;
use csv::StringRecord;
use ids::{EvidenceId, ExecutionId};
use node::{AccountingInput, SourceTag};
use node_runtime::{Arrivals, External};
use orders::Scope;
use portfolio_engine::{AccountingKind, Classification, ForeignClass};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::file::{Common, Feed, column};
use crate::poll::{Fault, NoBook, Polled, find_book};
use crate::settings::ClassificationsSettings;

/// Something of the file that will not reach the node.
pub type ClassificationsFault = Fault<ClassificationsFaultKind>;

/// Why the file, or one row of it, is refused. Nothing carries a path or an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ClassificationsFaultKind {
    #[error("the file is not there")]
    Missing,
    #[error("the file cannot be read or is not a regular file")]
    Unreadable,
    #[error("the file is longer than max_rows allows")]
    TooLarge,
    #[error("the file does not end with a line break, so it may be unfinished")]
    Incomplete,
    #[error("the file is not CSV with the columns execution, class and evidence")]
    Malformed,
    #[error("the file has more than max_rows rows")]
    TooManyRows,
    #[error("the row's class is not excluded or pre_adopted")]
    UnknownClass,
    #[error("the row's execution is missing or not an execution id")]
    BadId,
    #[error("the row's evidence is missing or not an evidence id")]
    BadEvidence,
    #[error("the row differs from another row, or an earlier delivery, of its execution")]
    Conflict,
    #[error("the task that reads the file ended; no further classification will be delivered")]
    TaskEnded,
}

/// Why the source could not start.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClassificationsStartError {
    #[error("classifications.poll_interval must be above zero")]
    ZeroPollInterval,
    #[error("classifications.max_rows must be above zero")]
    ZeroRows,
    #[error("classifications.venue and classifications.account are not those of a book in portfolio.books")]
    NoBook,
    #[error("portfolio.books must bind classifications.source_tag for foreign evidence of the book")]
    NotBound,
    #[error("the source must be started inside a Tokio runtime")]
    NoRuntime,
}

/// An [`Arrivals`] source of decisions about foreign executions read from a file.
///
/// It reads and delivers as [`crate::MovementsSource`] does: each row once per run, in the file's
/// order, rows added later when the file is next read, every row again at a new start. A
/// classification has no time to wait for.
#[derive(Debug)]
pub struct ClassificationsSource(Polled);

impl ClassificationsSource {
    /// Checks the settings against the portfolio's, which say which book the file is for and
    /// the sources that may report its foreign evidence, and starts reading. `clock` is the
    /// runner's, and only the reader shared with the movements source takes it: a classification
    /// has no time to wait for, so it changes nothing here. The receiver yields the faults: take them, the source waits while the channel
    /// is full; dropping the receiver discards them.
    pub fn start(
        settings: &ClassificationsSettings,
        portfolio: &portfolio_engine::Settings,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Result<(Self, mpsc::Receiver<ClassificationsFault>), ClassificationsStartError> {
        use ClassificationsStartError as Error;
        let runtime = Handle::try_current().map_err(|_| Error::NoRuntime)?;
        if settings.poll_interval == 0 {
            return Err(Error::ZeroPollInterval);
        }
        if settings.max_rows == 0 {
            return Err(Error::ZeroRows);
        }
        find_book(
            portfolio,
            &settings.venue,
            &settings.account,
            settings.source_tag,
            &[AccountingKind::ForeignEvidence],
        )
        .map_err(|no| match no {
            NoBook::Missing => Error::NoBook,
            NoBook::NotBound => Error::NotBound,
        })?;
        // Both are valid ids already, so this fails for no book that could be found above.
        let scope =
            Scope::new(settings.venue.as_str(), settings.account.as_str()).map_err(|_| Error::NoBook)?;
        let feed = ClassificationsFeed {
            scope,
            max_rows: settings.max_rows,
        };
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

impl Arrivals for ClassificationsSource {
    fn poll_input(&mut self, context: &mut Context<'_>) -> Poll<External> {
        self.0.poll_input(context)
    }

    fn poll_gap(&mut self, context: &mut Context<'_>) -> Poll<SourceTag> {
        self.0.poll_gap(context)
    }
}

#[derive(Debug)]
pub(crate) struct ClassificationsFeed {
    scope: Scope,
    max_rows: u32,
}

pub(crate) struct Columns {
    execution: usize,
    class: usize,
    evidence: usize,
}

impl Feed for ClassificationsFeed {
    type Id = ExecutionId;
    type Item = Classification;
    type Kind = ClassificationsFaultKind;
    type Columns = Columns;

    fn kind(common: Common) -> ClassificationsFaultKind {
        match common {
            Common::Missing => ClassificationsFaultKind::Missing,
            Common::Unreadable => ClassificationsFaultKind::Unreadable,
            Common::TooLarge => ClassificationsFaultKind::TooLarge,
            Common::Incomplete => ClassificationsFaultKind::Incomplete,
            Common::Malformed => ClassificationsFaultKind::Malformed,
            Common::TooManyRows => ClassificationsFaultKind::TooManyRows,
            Common::BadId => ClassificationsFaultKind::BadId,
            Common::Conflict => ClassificationsFaultKind::Conflict,
            Common::TaskEnded => ClassificationsFaultKind::TaskEnded,
        }
    }

    fn max_rows(&self) -> u32 {
        self.max_rows
    }

    fn columns(header: &StringRecord) -> Option<Columns> {
        Some(Columns {
            execution: column(header, "execution")?,
            class: column(header, "class")?,
            evidence: column(header, "evidence")?,
        })
    }

    fn id(record: &StringRecord, columns: &Columns) -> Option<ExecutionId> {
        ExecutionId::new(record.get(columns.execution).unwrap_or_default()).ok()
    }

    fn item(
        &self,
        record: &StringRecord,
        columns: &Columns,
        id: ExecutionId,
    ) -> Result<Classification, ClassificationsFaultKind> {
        let cell = |index: usize| record.get(index).unwrap_or_default();
        let class = match cell(columns.class) {
            "excluded" => ForeignClass::Excluded,
            "pre_adopted" => ForeignClass::PreAdopted,
            _ => return Err(ClassificationsFaultKind::UnknownClass),
        };
        let evidence =
            EvidenceId::new(cell(columns.evidence)).map_err(|_| ClassificationsFaultKind::BadEvidence)?;
        Ok(Classification {
            scope: self.scope,
            execution: id,
            class,
            evidence,
        })
    }

    fn id_of(item: &Classification) -> ExecutionId {
        item.execution
    }

    fn input(item: &Classification) -> AccountingInput {
        AccountingInput::Classification(*item)
    }
}
