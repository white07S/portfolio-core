use money::Currency;
use rust_decimal::Decimal;

use clock::Timestamp;
use ids::{ExecutionId, InstrumentId};

use orders::{Execution, ExecutionLedger, Scope};

use crate::{Balance, Book};

/// A contract checked only in reports. Only the currency code matters, never its scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeftOut {
    pub conid: i32,
    pub currency: Currency,
    pub quantity: Decimal,
}

impl LeftOut {
    /// Compare a venue observation with the configured holding.
    #[must_use]
    pub fn agrees(self, observed: Self) -> bool {
        self.conid == observed.conid
            && self.currency.code() == observed.currency.code()
            && self.quantity == observed.quantity
    }
}

/// One row of an explicit venue position report. Quantity is signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportedPosition {
    pub instrument: InstrumentId,
    pub quantity: Decimal,
    pub currency: Currency,
}

/// An execution of the report's window that cannot be told as the node's, such as a trade made
/// by hand: the venue's id and the time of the execution, and nothing else. It changes no book.
/// If the ledger does not know its id it is foreign unless the policy says otherwise; an id the
/// ledger holds is foreign whatever the policy says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unattributed {
    pub execution_id: ExecutionId,
    pub executed_at: Timestamp,
}

/// Complete positions and cash for one scope, plus a caller-selected execution window.
/// Missing rows mean zero only in this explicitly complete report.
///
/// A report that arrives a row at a time is staged with [`Self::with_capacity`] and the
/// `push_` methods, which allocate nothing; each row is checked as it is added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    scope: Scope,
    /// The most rows of all three kinds together.
    capacity: usize,
    /// Sorted by instrument.
    positions: Vec<ReportedPosition>,
    /// In the order added.
    cash: Vec<Balance>,
    /// Indexes into `cash`, sorted by currency code, so that finding a row does not scan.
    cash_by_code: Vec<usize>,
    /// In the order added.
    executions: Vec<Execution>,
    /// Indexes into `executions`, sorted by execution id.
    by_id: Vec<usize>,
    /// Sorted by execution id; an id is in `executions` or here, never both.
    unattributed: Vec<Unattributed>,
    /// The one definition of each currency code seen, sorted by code.
    currencies: Vec<Currency>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SnapshotError {
    #[error("duplicate instrument in position report")]
    DuplicatePosition,
    #[error("duplicate currency code in cash report")]
    DuplicateCurrency,
    #[error("duplicate execution identity in report")]
    DuplicateExecution,
    #[error("report belongs to a different venue/account")]
    ScopeMismatch,
    #[error("currency code has inconsistent definitions in report")]
    CurrencyMismatch,
    /// The row does not fit the capacity the report was built with.
    #[error("the report has no room for another row")]
    Full,
}

impl Snapshot {
    /// Call only after the venue explicitly marks BOTH positions and cash complete.
    /// The caller must align the report's cutoff with the book; no clock is read here.
    pub fn new(
        scope: Scope,
        positions: Vec<ReportedPosition>,
        cash: Vec<Balance>,
        executions: Vec<Execution>,
    ) -> Result<Self, SnapshotError> {
        Self::with_unattributed(scope, positions, cash, executions, Vec::new())
    }

    /// As [`Self::new`], with executions that cannot be told as the node's.
    pub fn with_unattributed(
        scope: Scope,
        positions: Vec<ReportedPosition>,
        cash: Vec<Balance>,
        executions: Vec<Execution>,
        unattributed: Vec<Unattributed>,
    ) -> Result<Self, SnapshotError> {
        let rows = positions
            .len()
            .saturating_add(cash.len())
            .saturating_add(executions.len())
            .saturating_add(unattributed.len());
        let mut snapshot = Self::with_capacity(scope, rows).ok_or(SnapshotError::Full)?;
        for row in positions {
            snapshot.push_position(row)?;
        }
        for row in cash {
            snapshot.push_cash(row)?;
        }
        for row in executions {
            snapshot.push_execution(row)?;
        }
        for row in unattributed {
            snapshot.push_unattributed(row)?;
        }
        Ok(snapshot)
    }

    /// An empty report of `scope` with room for `rows` rows of all kinds together; `None` if
    /// that memory cannot be reserved.
    #[must_use]
    pub fn with_capacity(scope: Scope, rows: usize) -> Option<Self> {
        let mut snapshot = Self {
            scope,
            capacity: rows,
            positions: Vec::new(),
            cash: Vec::new(),
            cash_by_code: Vec::new(),
            executions: Vec::new(),
            by_id: Vec::new(),
            unattributed: Vec::new(),
            currencies: Vec::new(),
        };
        snapshot.positions.try_reserve_exact(rows).ok()?;
        snapshot.cash.try_reserve_exact(rows).ok()?;
        snapshot.cash_by_code.try_reserve_exact(rows).ok()?;
        snapshot.executions.try_reserve_exact(rows).ok()?;
        snapshot.by_id.try_reserve_exact(rows).ok()?;
        snapshot.unattributed.try_reserve_exact(rows).ok()?;
        snapshot.currencies.try_reserve_exact(rows).ok()?;
        Some(snapshot)
    }

    /// Drop every row, keeping the storage.
    pub fn clear(&mut self) {
        self.positions.clear();
        self.cash.clear();
        self.cash_by_code.clear();
        self.executions.clear();
        self.by_id.clear();
        self.unattributed.clear();
        self.currencies.clear();
    }

    /// Replace the rows with those of `source`, which has the same scope and capacity. Does
    /// not allocate.
    pub fn copy_from(&mut self, source: &Self) {
        debug_assert_eq!(self.capacity, source.capacity);
        self.scope = source.scope;
        self.positions.clone_from(&source.positions);
        self.cash.clone_from(&source.cash);
        self.cash_by_code.clone_from(&source.cash_by_code);
        self.executions.clone_from(&source.executions);
        self.by_id.clone_from(&source.by_id);
        self.unattributed.clone_from(&source.unattributed);
        self.currencies.clone_from(&source.currencies);
    }

    /// Add one position row. A refused row changes nothing.
    pub fn push_position(&mut self, row: ReportedPosition) -> Result<(), SnapshotError> {
        self.room()?;
        let currency = self.currency_slot(row.currency)?;
        let Err(at) = self
            .positions
            .binary_search_by(|held| held.instrument.cmp(&row.instrument))
        else {
            return Err(SnapshotError::DuplicatePosition);
        };
        self.positions.insert(at, row);
        self.record(currency);
        Ok(())
    }

    /// Add one cash row. A refused row changes nothing.
    pub fn push_cash(&mut self, row: Balance) -> Result<(), SnapshotError> {
        self.room()?;
        let Err(at) = self.find_cash(row.currency().code()) else {
            return Err(SnapshotError::DuplicateCurrency);
        };
        let currency = self.currency_slot(row.currency())?;
        self.cash_by_code.insert(at, self.cash.len());
        self.cash.push(row);
        self.record(currency);
        Ok(())
    }

    /// Add one execution of the report's window. A refused row changes nothing.
    pub fn push_execution(&mut self, execution: Execution) -> Result<(), SnapshotError> {
        self.room()?;
        if execution.scope != self.scope {
            return Err(SnapshotError::ScopeMismatch);
        }
        let currency = self.currency_slot(execution.currency)?;
        if self.find_unattributed(&execution.fill.execution_id).is_ok() {
            return Err(SnapshotError::DuplicateExecution);
        }
        let Err(at) = self.by_id.binary_search_by(|&index| {
            self.executions
                .get(index)
                .map(|held| held.fill.execution_id)
                .cmp(&Some(execution.fill.execution_id))
        }) else {
            return Err(SnapshotError::DuplicateExecution);
        };
        self.by_id.insert(at, self.executions.len());
        self.executions.push(execution);
        self.record(currency);
        Ok(())
    }

    /// Add one execution that cannot be told as the node's. A refused row changes nothing.
    pub fn push_unattributed(&mut self, row: Unattributed) -> Result<(), SnapshotError> {
        self.room()?;
        let known = self
            .by_id
            .binary_search_by(|&index| {
                self.executions
                    .get(index)
                    .map(|held| held.fill.execution_id)
                    .cmp(&Some(row.execution_id))
            })
            .is_ok();
        let Err(at) = self.find_unattributed(&row.execution_id) else {
            return Err(SnapshotError::DuplicateExecution);
        };
        if known {
            return Err(SnapshotError::DuplicateExecution);
        }
        self.unattributed.insert(at, row);
        Ok(())
    }

    fn find_unattributed(&self, id: &ExecutionId) -> Result<usize, usize> {
        self.unattributed
            .binary_search_by(|held| held.execution_id.cmp(id))
    }

    pub fn scope(&self) -> &Scope {
        &self.scope
    }
    /// In instrument order.
    pub fn positions(&self) -> &[ReportedPosition] {
        &self.positions
    }
    /// In the order added.
    pub fn cash(&self) -> &[Balance] {
        &self.cash
    }
    /// In the order added.
    pub fn executions(&self) -> &[Execution] {
        &self.executions
    }

    /// In execution id order.
    pub fn unattributed(&self) -> &[Unattributed] {
        &self.unattributed
    }

    fn room(&self) -> Result<(), SnapshotError> {
        let rows = self
            .positions
            .len()
            .saturating_add(self.cash.len())
            .saturating_add(self.executions.len())
            .saturating_add(self.unattributed.len());
        if rows >= self.capacity {
            return Err(SnapshotError::Full);
        }
        Ok(())
    }

    /// Where `currency` goes among the codes seen, if it is new.
    fn currency_slot(&self, currency: Currency) -> Result<Option<(usize, Currency)>, SnapshotError> {
        match self
            .currencies
            .binary_search_by(|held| held.code().cmp(currency.code()))
        {
            Ok(at) if self.currencies.get(at) == Some(&currency) => Ok(None),
            Ok(_) => Err(SnapshotError::CurrencyMismatch),
            Err(at) => Ok(Some((at, currency))),
        }
    }

    fn record(&mut self, slot: Option<(usize, Currency)>) {
        if let Some((at, currency)) = slot {
            self.currencies.insert(at, currency);
        }
    }

    fn find_cash(&self, code: &str) -> Result<usize, usize> {
        self.cash_by_code.binary_search_by(|&index| {
            self.cash
                .get(index)
                .map(|held| held.currency().code().cmp(code))
                .unwrap_or(std::cmp::Ordering::Less)
        })
    }

    /// The reported cash row for a currency code: one lookup, however many rows are reported.
    fn cash_row(&self, code: &str) -> Option<&Balance> {
        let &index = self.cash_by_code.get(self.find_cash(code).ok()?)?;
        self.cash.get(index)
    }

    fn position(&self, instrument: &InstrumentId) -> Option<&ReportedPosition> {
        let at = self
            .positions
            .binary_search_by(|held| held.instrument.cmp(instrument))
            .ok()?;
        self.positions.get(at)
    }
}

/// Only an explicit complete response can establish agreement.
#[derive(Debug, Clone, Copy)]
pub enum Report<'a> {
    Missing,
    Incomplete,
    Complete(&'a Snapshot),
}

/// Exception hook for executions absent from the ledger. Cannot change
/// balances, hide differences, or override a conflicting known id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ForeignPolicy {
    #[default]
    Foreign,
    /// Outside the caller's accounting scope; returned separately for audit.
    Excluded,
    /// Already accounted for outside retained history. Requires durable evidence
    /// from the caller; returned separately and never applied here.
    PreAdopted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Difference {
    Position {
        instrument: InstrumentId,
        book: Decimal,
        venue: Decimal,
    },
    Cash {
        currency: Currency,
        book: Decimal,
        venue: Decimal,
    },
    PositionCurrency {
        instrument: InstrumentId,
        book: Currency,
        venue: Currency,
    },
    CashCurrency {
        book: Currency,
        venue: Currency,
    },
    ConflictingExecution {
        book: Box<Execution>,
        venue: Box<Execution>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reconciliation {
    Missing,
    Incomplete,
    Compared {
        differences: Vec<Difference>,
        foreign_executions: Vec<Execution>,
        excluded: Vec<Execution>,
        pre_adopted: Vec<Execution>,
        /// Executions without attribution, each with what the policy made of it.
        unattributed: Vec<(Unattributed, ForeignPolicy)>,
    },
}

impl Reconciliation {
    /// Unknown state, a mismatch or a foreign execution must block new exposure.
    pub fn is_reconciled(&self) -> bool {
        match self {
            Self::Missing | Self::Incomplete => false,
            Self::Compared {
                differences,
                foreign_executions,
                unattributed,
                ..
            } => {
                differences.is_empty()
                    && foreign_executions.is_empty()
                    && unattributed
                        .iter()
                        .all(|(_, policy)| *policy != ForeignPolicy::Foreign)
            }
        }
    }
}

/// One result of comparing a book with a report, borrowed from the book, the report and the
/// ledger, so that producing it allocates nothing. [`Difference`] and the four execution lists
/// of [`Reconciliation::Compared`] are its owned form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finding<'a> {
    Position {
        instrument: InstrumentId,
        book: Decimal,
        venue: Decimal,
    },
    Cash {
        currency: Currency,
        book: Decimal,
        venue: Decimal,
    },
    PositionCurrency {
        instrument: InstrumentId,
        book: Currency,
        venue: Currency,
    },
    CashCurrency {
        book: Currency,
        venue: Currency,
    },
    ConflictingExecution {
        book: &'a Execution,
        venue: &'a Execution,
    },
    /// Reported, unknown to the ledger, and not excused by the policy.
    Foreign(&'a Execution),
    /// Reported, unknown to the ledger, and excluded by the policy.
    Excluded(&'a Execution),
    /// Reported, unknown to the ledger, and pre-adopted by the policy.
    PreAdopted(&'a Execution),
    /// Reported without what tells it as the node's. What the policy made of it, or
    /// [`ForeignPolicy::Foreign`] without asking the policy when the ledger holds its id.
    Unattributed(&'a Unattributed, ForeignPolicy),
}

/// The place of a [`Comparison`] as plain data, for saving it with the book and the report it
/// is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SavedComparison {
    pub stage: ComparisonStage,
    pub index: usize,
    pub after: Option<InstrumentId>,
    pub scanned: usize,
    pub held: bool,
}

/// Whether a [`Comparison`] has visited everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// Call [`Comparison::advance`] again.
    More,
    Done,
}

/// What a [`Comparison`] is walking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComparisonStage {
    BookPositions,
    VenuePositions,
    BookCash,
    VenueCash,
    Executions,
    Done,
}

/// A resumable comparison of a book with a complete report. It owns only its place, so it is
/// `Copy`, and `advance` allocates nothing: a call takes at most a chosen number of steps, each
/// costing a bounded lookup or one comparison and never a scan of the report or the book, and a later turn continues from
/// where it stopped.
///
/// The book, ledger and report must not change between calls; the caller freezes them (for
/// example by capturing a copy of the book) for the whole comparison. Starting a new comparison
/// is the way to react to a change. The findings come in the order [`Book::reconcile_with`]
/// reports them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Comparison {
    stage: ComparisonStage,
    /// Rows of the current stage already visited, for the stages walked by index.
    index: usize,
    /// The last venue-only position visited; the next one is the first key after it.
    after: Option<InstrumentId>,
    /// Book balances already compared with the reported cash row at `index`.
    scanned: usize,
    /// Whether one of those balances is in the reported row's currency.
    held: bool,
}

impl Default for Comparison {
    fn default() -> Self {
        Self::new()
    }
}

impl Comparison {
    pub fn new() -> Self {
        Self {
            stage: ComparisonStage::BookPositions,
            index: 0,
            after: None,
            scanned: 0,
            held: false,
        }
    }

    #[must_use]
    pub fn saved(&self) -> SavedComparison {
        SavedComparison {
            stage: self.stage,
            index: self.index,
            after: self.after,
            scanned: self.scanned,
            held: self.held,
        }
    }

    /// The comparison at a saved place. Continue it only over the book and report it was
    /// saved with.
    #[must_use]
    pub fn restored(saved: SavedComparison) -> Self {
        Self {
            stage: saved.stage,
            index: saved.index,
            after: saved.after,
            scanned: saved.scanned,
            held: saved.held,
        }
    }

    pub fn is_done(&self) -> bool {
        self.stage == ComparisonStage::Done
    }

    /// Take at most `max_steps` steps, calling `visit` for each finding. A step is one book
    /// position, reported position, book cash balance or reported execution, one reported cash
    /// row looked up in the book, or one book balance compared with a reported cash row. A step
    /// yields at most two findings. `policy` is called only for otherwise foreign executions.
    pub fn advance(
        &mut self,
        book: &Book,
        ledger: &ExecutionLedger,
        snapshot: &Snapshot,
        max_steps: usize,
        policy: impl Fn(&ExecutionId) -> ForeignPolicy,
        mut visit: impl FnMut(Finding<'_>),
    ) -> Result<Progress, SnapshotError> {
        if snapshot.scope != book.scope {
            return Err(SnapshotError::ScopeMismatch);
        }
        let mut budget = max_steps;
        while budget > 0 && self.stage != ComparisonStage::Done {
            if self.visit_row(book, ledger, snapshot, &policy, &mut visit) {
                budget = budget.saturating_sub(1);
            } else {
                // The stage is finished; moving to the next visits no row.
                self.stage = self.next_stage();
                self.index = 0;
                self.after = None;
                self.scanned = 0;
                self.held = false;
            }
        }
        Ok(if self.stage == ComparisonStage::Done {
            Progress::Done
        } else {
            Progress::More
        })
    }

    fn next_stage(&self) -> ComparisonStage {
        match self.stage {
            ComparisonStage::BookPositions => ComparisonStage::VenuePositions,
            ComparisonStage::VenuePositions => ComparisonStage::BookCash,
            ComparisonStage::BookCash => ComparisonStage::VenueCash,
            ComparisonStage::VenueCash => ComparisonStage::Executions,
            ComparisonStage::Executions | ComparisonStage::Done => ComparisonStage::Done,
        }
    }

    /// Visit the next row of the current stage; false when the stage has none left.
    fn visit_row<'a>(
        &mut self,
        book: &'a Book,
        ledger: &'a ExecutionLedger,
        snapshot: &'a Snapshot,
        policy: &impl Fn(&ExecutionId) -> ForeignPolicy,
        visit: &mut impl FnMut(Finding<'a>),
    ) -> bool {
        match self.stage {
            ComparisonStage::BookPositions => {
                let Some((instrument, position)) = book.positions().nth(self.index) else {
                    return false;
                };
                self.index = self.index.saturating_add(1);
                let row = snapshot.position(&instrument);
                let venue = row.map_or(Decimal::ZERO, |r| r.quantity);
                if position.quantity() != venue {
                    visit(Finding::Position {
                        instrument,
                        book: position.quantity(),
                        venue,
                    });
                }
                if let Some(row) = row
                    && position.cost_basis().currency() != row.currency
                {
                    visit(Finding::PositionCurrency {
                        instrument,
                        book: position.cost_basis().currency(),
                        venue: row.currency,
                    });
                }
            }
            ComparisonStage::VenuePositions => {
                let next = self.after.map_or(0, |after| {
                    snapshot.positions.partition_point(|row| row.instrument <= after)
                });
                let Some(row) = snapshot.positions.get(next) else {
                    return false;
                };
                let instrument = &row.instrument;
                self.after = Some(*instrument);
                if book.position(instrument).is_none() && !row.quantity.is_zero() {
                    visit(Finding::Position {
                        instrument: *instrument,
                        book: Decimal::ZERO,
                        venue: row.quantity,
                    });
                }
            }
            ComparisonStage::BookCash => {
                let Some(balance) = book.cash.get(self.index) else {
                    return false;
                };
                self.index = self.index.saturating_add(1);
                let row = snapshot.cash_row(balance.currency().code());
                let venue = row.map_or(Decimal::ZERO, |r| r.amount());
                if balance.amount() != venue {
                    visit(Finding::Cash {
                        currency: balance.currency(),
                        book: balance.amount(),
                        venue,
                    });
                }
                if let Some(row) = row
                    && balance.currency() != row.currency()
                {
                    visit(Finding::CashCurrency {
                        book: balance.currency(),
                        venue: row.currency(),
                    });
                }
            }
            ComparisonStage::VenueCash => {
                let Some(row) = snapshot.cash.get(self.index) else {
                    return false;
                };
                // The book keeps no index of its cash, so the row is compared with one book
                // balance a step, and the budget counts each comparison.
                let currency = row.currency();
                self.held |= book
                    .cash
                    .get(self.scanned)
                    .is_some_and(|b| b.currency().code() == currency.code());
                self.scanned = self.scanned.saturating_add(1);
                if !self.held && self.scanned < book.cash.len() {
                    return true;
                }
                if !self.held && !row.amount().is_zero() {
                    visit(Finding::Cash {
                        currency: row.currency(),
                        book: Decimal::ZERO,
                        venue: row.amount(),
                    });
                }
                self.index = self.index.saturating_add(1);
                self.scanned = 0;
                self.held = false;
            }
            ComparisonStage::Executions => {
                // The ones that cannot be told as the node's follow the others.
                let Some(execution) = snapshot.executions.get(self.index) else {
                    let at = self.index.saturating_sub(snapshot.executions.len());
                    let Some(row) = snapshot.unattributed.get(at) else {
                        return false;
                    };
                    self.index = self.index.saturating_add(1);
                    // An id the ledger holds is the node's own execution, already booked:
                    // a report that cannot tell it as such differs, and nothing excuses it.
                    let class = match ledger.get(&snapshot.scope, &row.execution_id) {
                        Some(_) => ForeignPolicy::Foreign,
                        None => policy(&row.execution_id),
                    };
                    visit(Finding::Unattributed(row, class));
                    return true;
                };
                self.index = self.index.saturating_add(1);
                match ledger.get(&execution.scope, &execution.fill.execution_id) {
                    Some(previous) if previous != execution => visit(Finding::ConflictingExecution {
                        book: previous,
                        venue: execution,
                    }),
                    Some(_) => {}
                    None => visit(match policy(&execution.fill.execution_id) {
                        ForeignPolicy::Foreign => Finding::Foreign(execution),
                        ForeignPolicy::Excluded => Finding::Excluded(execution),
                        ForeignPolicy::PreAdopted => Finding::PreAdopted(execution),
                    }),
                }
            }
            ComparisonStage::Done => return false,
        }
        true
    }
}

impl Book {
    /// Compare without mutation. Reported executions are looked up in `ledger`; by default
    /// every one it does not hold is foreign, including one it has dropped as older than its
    /// retention horizon.
    pub fn reconcile(
        &self,
        ledger: &ExecutionLedger,
        report: Report<'_>,
    ) -> Result<Reconciliation, SnapshotError> {
        self.reconcile_with(ledger, report, |_| ForeignPolicy::Foreign)
    }

    /// Policy is called only for otherwise foreign executions. Persist its decisions
    /// with the report if reconciliation must be reproduced during recovery.
    ///
    /// This collects the findings of one complete [`Comparison`], and allocates to do so.
    pub fn reconcile_with(
        &self,
        ledger: &ExecutionLedger,
        report: Report<'_>,
        policy: impl Fn(&ExecutionId) -> ForeignPolicy,
    ) -> Result<Reconciliation, SnapshotError> {
        let snapshot = match report {
            Report::Missing => return Ok(Reconciliation::Missing),
            Report::Incomplete => return Ok(Reconciliation::Incomplete),
            Report::Complete(snapshot) => snapshot,
        };
        let mut differences = Vec::new();
        let mut foreign_executions = Vec::new();
        let mut excluded = Vec::new();
        let mut pre_adopted = Vec::new();
        let mut unattributed = Vec::new();
        Comparison::new().advance(
            self,
            ledger,
            snapshot,
            usize::MAX,
            policy,
            |finding| match finding {
                Finding::Position {
                    instrument,
                    book,
                    venue,
                } => differences.push(Difference::Position {
                    instrument,
                    book,
                    venue,
                }),
                Finding::Cash {
                    currency,
                    book,
                    venue,
                } => differences.push(Difference::Cash {
                    currency,
                    book,
                    venue,
                }),
                Finding::PositionCurrency {
                    instrument,
                    book,
                    venue,
                } => differences.push(Difference::PositionCurrency {
                    instrument,
                    book,
                    venue,
                }),
                Finding::CashCurrency { book, venue } => {
                    differences.push(Difference::CashCurrency { book, venue })
                }
                Finding::ConflictingExecution { book, venue } => {
                    differences.push(Difference::ConflictingExecution {
                        book: Box::new(book.clone()),
                        venue: Box::new(venue.clone()),
                    })
                }
                Finding::Foreign(e) => foreign_executions.push(e.clone()),
                Finding::Excluded(e) => excluded.push(e.clone()),
                Finding::PreAdopted(e) => pre_adopted.push(e.clone()),
                Finding::Unattributed(row, policy) => unattributed.push((*row, policy)),
            },
        )?;
        Ok(Reconciliation::Compared {
            differences,
            foreign_executions,
            excluded,
            pre_adopted,
            unattributed,
        })
    }
}
