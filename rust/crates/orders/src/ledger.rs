//! The one place a duplicate execution is detected, with bounded memory.

use std::collections::{BTreeSet, HashMap};
use std::num::NonZeroUsize;
use std::time::Duration;

use clock::Timestamp;
use contracts::{ClientOrderId, ExecutionId, InvalidName, OrderSide, Source};
use ids::InstrumentId;
use money::{Currency, Size};

use crate::order::{Applied, Fill, InvalidReason, Order};

/// The venue and account in which execution ids are unique. Neither may be empty;
/// both use the visible ASCII name rules from `contracts`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Scope {
    venue: Source,
    account: Source,
}

impl Scope {
    pub fn new(venue: impl Into<String>, account: impl Into<String>) -> Result<Self, InvalidName> {
        Ok(Self {
            venue: Source::new(venue)?,
            account: Source::new(account)?,
        })
    }

    #[must_use]
    pub fn venue(&self) -> &str {
        self.venue.as_str()
    }
    #[must_use]
    pub fn account(&self) -> &str {
        self.account.as_str()
    }
}

/// A fill with the context its caller supplies. The deduplication key is
/// `(scope.venue, scope.account, fill.execution_id)`, independent of order and instrument.
/// If a venue reuses trade ids per day or instrument, the adapter must encode that
/// additional scope into `ExecutionId` before constructing this record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Execution {
    pub scope: Scope,
    pub instrument: InstrumentId,
    pub client_order_id: ClientOrderId,
    pub side: OrderSide,
    pub fill: Fill,
    pub currency: Currency,
}

type Key = (Scope, ExecutionId);

/// A capacity or horizon the ledger cannot work with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidLedger {
    #[error("the ledger's capacity must be above zero")]
    ZeroCapacity,
    #[error("the ledger's retention horizon must be above zero")]
    ZeroHorizon,
}

/// Why the ledger will not let an execution be applied. Nothing may be applied or dropped to
/// get around any of these.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LedgerError {
    /// The key is held with other contents. Reconcile.
    #[error("execution id was already applied with different contents")]
    Conflict { held: Box<Execution> },
    /// Executed longer ago than the horizon, so it may repeat an entry already dropped.
    /// Reconcile.
    #[error("execution is older than the retention horizon")]
    TooOld,
    /// Every entry is still within the horizon. Halt: new fills cannot be told from repeats.
    #[error("the execution ledger is full")]
    Full,
}

/// What [`ExecutionLedger::admit`] found.
#[derive(Debug)]
#[must_use = "a new execution is applied only by `NewExecution::apply`"]
#[expect(
    clippy::large_enum_variant,
    reason = "boxing would allocate on every new fill"
)]
pub enum Admission<'a> {
    New(NewExecution<'a>),
    /// Already recorded with the same contents. There is nothing to apply.
    Duplicate,
}

/// The portfolio side of a fill. [`NewExecution::apply`] asks it whether it accepts an
/// execution before anything changes, then has it make the change.
pub trait FillBook {
    type Error: std::error::Error;

    /// Works out what booking `execution` would change, or refuses it. Changes nothing: only
    /// the returned [`BookFill`] does. It borrows the book, so the book cannot move on between
    /// the check and the change.
    fn check_fill(&mut self, execution: &Execution) -> Result<impl BookFill, Self::Error>;
}

/// A change a [`FillBook`] has accepted and not yet made.
pub trait BookFill {
    /// Makes the change. It cannot fail: every refusal belongs in [`FillBook::check_fill`].
    fn book(self, accepted: &Accepted);
}

/// Proof that the order and the book both accepted one execution. Only
/// [`NewExecution::apply`] builds it; changing an order or a book, and recording the id, need it.
#[derive(Debug)]
pub struct Accepted {
    execution: Execution,
    /// The order's filled total with this execution.
    filled: Size,
}

impl Accepted {
    #[must_use]
    pub fn execution(&self) -> &Execution {
        &self.execution
    }

    pub(crate) fn filled(&self) -> Size {
        self.filled
    }
}

/// Why a new execution was not applied. Nothing changed and the id was not recorded. Keep the
/// execution and reconcile.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FillRefused<E: std::error::Error> {
    #[error("the order refused the execution: {0}")]
    Order(InvalidReason),
    #[error("the book refused the execution: {0}")]
    Book(E),
}

/// An execution the ledger has not recorded, and the only way a fill reaches an [`Order`] or a
/// [`FillBook`].
///
/// It borrows the ledger, so nothing else can be admitted until it is applied or dropped.
#[derive(Debug)]
#[must_use = "dropping a new execution applies nothing"]
pub struct NewExecution<'a> {
    ledger: &'a mut ExecutionLedger,
    execution: Execution,
}

impl NewExecution<'_> {
    #[must_use]
    pub fn execution(&self) -> &Execution {
        &self.execution
    }

    /// Applies the execution to `order` and `book` and records its id, all or nothing. Both are
    /// asked first; if either refuses, neither changes and the id stays new.
    ///
    /// Returns what happened to the order: [`Applied::Changed`] or [`Applied::Overfilled`].
    pub fn apply<B: FillBook>(
        self,
        order: &mut Order,
        book: &mut B,
    ) -> Result<Applied, FillRefused<B::Error>> {
        let filled = order.filled_after(&self.execution).map_err(FillRefused::Order)?;
        // Built here so that the change may borrow the execution. Nothing sees it as proof
        // until the book has accepted too.
        let accepted = Accepted {
            execution: self.execution,
            filled,
        };
        let change = book.check_fill(&accepted.execution).map_err(FillRefused::Book)?;
        change.book(&accepted);
        let applied = order.fill(&accepted);
        self.ledger.record(accepted);
        Ok(applied)
    }
}

/// The record of applied executions for the last `horizon`, at most `capacity` of them.
///
/// An entry is dropped only once it was executed longer ago than the horizon, and a fill that
/// old is refused, so a dropped entry cannot be counted again. Choose a horizon at least as
/// long as the venue can resend an execution. This type reads no clock: `now` is an argument,
/// and the latest one seen is kept, so time never moves backwards here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionLedger {
    capacity: NonZeroUsize,
    horizon: Duration,
    now: Timestamp,
    entries: HashMap<Key, Execution>,
    /// The same keys as `entries`, oldest execution first.
    by_time: BTreeSet<(Timestamp, Key)>,
}

impl ExecutionLedger {
    pub fn new(capacity: usize, horizon: Duration) -> Result<Self, InvalidLedger> {
        let capacity = NonZeroUsize::new(capacity).ok_or(InvalidLedger::ZeroCapacity)?;
        if horizon.is_zero() {
            return Err(InvalidLedger::ZeroHorizon);
        }
        Ok(Self {
            capacity,
            horizon,
            now: Timestamp::from_unix_nanos(i64::MIN),
            entries: HashMap::new(),
            by_time: BTreeSet::new(),
        })
    }

    /// Refills a new ledger after a restart from executions that were applied before, in
    /// any order. It takes the caller's journal at its word, so give it nothing else. Those older than the horizon at `now` are left out and repeats are ignored.
    /// It applies nothing to an order or a book.
    ///
    /// Fails with [`LedgerError::Conflict`] if two of them share a key but differ, and with
    /// [`LedgerError::Full`] if those within the horizon exceed the capacity.
    pub fn restore(
        &mut self,
        now: Timestamp,
        past: impl IntoIterator<Item = Execution>,
    ) -> Result<(), LedgerError> {
        let mut rebuilt = self.clone();
        rebuilt.advance(now);
        for execution in past {
            match rebuilt.admit(execution, now) {
                Ok(Admission::New(new)) => new.ledger.insert(new.execution),
                Ok(Admission::Duplicate) | Err(LedgerError::TooOld) => {}
                Err(error) => return Err(error),
            }
        }
        *self = rebuilt;
        Ok(())
    }

    /// Decides whether `execution` may be applied at `now`.
    pub fn admit(&mut self, execution: Execution, now: Timestamp) -> Result<Admission<'_>, LedgerError> {
        self.advance(now);
        if let Some(held) = self.get(&execution.scope, &execution.fill.execution_id) {
            return if *held == execution {
                Ok(Admission::Duplicate)
            } else {
                Err(LedgerError::Conflict {
                    held: Box::new(held.clone()),
                })
            };
        }
        if self.is_too_old(execution.fill.executed_at) {
            return Err(LedgerError::TooOld);
        }
        if self.entries.len() >= self.capacity.get() {
            return Err(LedgerError::Full);
        }
        Ok(Admission::New(NewExecution {
            ledger: self,
            execution,
        }))
    }

    /// The recorded execution under this key, if it has not been dropped.
    #[must_use]
    pub fn get(&self, scope: &Scope, id: &ExecutionId) -> Option<&Execution> {
        self.entries.get(&(scope.clone(), *id))
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn is_too_old(&self, executed_at: Timestamp) -> bool {
        self.now.since(executed_at) > self.horizon
    }

    fn advance(&mut self, now: Timestamp) {
        self.now = self.now.max(now);
        while let Some((executed_at, _)) = self.by_time.first() {
            if !self.is_too_old(*executed_at) {
                break;
            }
            if let Some((_, key)) = self.by_time.pop_first() {
                self.entries.remove(&key);
            }
        }
    }

    fn record(&mut self, accepted: Accepted) {
        self.insert(accepted.execution);
    }

    /// The caller has had `execution` admitted, which checked the room.
    fn insert(&mut self, execution: Execution) {
        let key = (execution.scope.clone(), execution.fill.execution_id);
        self.by_time.insert((execution.fill.executed_at, key.clone()));
        self.entries.insert(key, execution);
    }
}
