use std::collections::{BTreeMap, HashSet};
use std::ops::Bound;

use money::Currency;
use rust_decimal::Decimal;

use ids::InstrumentId;

use orders::{Execution, ExecutionLedger, Scope};

use crate::{Balance, Book};

/// One row of an explicit venue position report. Quantity is signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportedPosition {
    pub instrument: InstrumentId,
    pub quantity: Decimal,
    pub currency: Currency,
}

/// Complete positions and cash for one scope, plus a caller-selected execution window.
/// Missing rows mean zero only in this explicitly complete report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    scope: Scope,
    positions: BTreeMap<InstrumentId, ReportedPosition>,
    cash: Vec<Balance>,
    /// Index into `cash` by currency code, so that finding a row costs a lookup, not a scan.
    cash_by_code: BTreeMap<String, usize>,
    executions: Vec<Execution>,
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
        let mut rows = BTreeMap::new();
        let mut currencies = BTreeMap::new();
        let mut record_currency = |currency: Currency| {
            if currencies
                .insert(currency.code().to_owned(), currency)
                .is_some_and(|old| old != currency)
            {
                Err(SnapshotError::CurrencyMismatch)
            } else {
                Ok(())
            }
        };
        for row in positions {
            record_currency(row.currency)?;
            if rows.insert(row.instrument, row).is_some() {
                return Err(SnapshotError::DuplicatePosition);
            }
        }
        let mut cash_by_code = BTreeMap::new();
        for (index, balance) in cash.iter().enumerate() {
            if cash_by_code
                .insert(balance.currency().code().to_owned(), index)
                .is_some()
            {
                return Err(SnapshotError::DuplicateCurrency);
            }
            record_currency(balance.currency())?;
        }
        let mut ids = HashSet::new();
        for execution in &executions {
            if execution.scope != scope {
                return Err(SnapshotError::ScopeMismatch);
            }
            record_currency(execution.currency)?;
            if !ids.insert(&execution.fill.execution_id) {
                return Err(SnapshotError::DuplicateExecution);
            }
        }
        Ok(Self {
            scope,
            positions: rows,
            cash,
            cash_by_code,
            executions,
        })
    }

    /// The reported cash row for a currency code: one lookup, however many rows are reported.
    fn cash_row(&self, code: &str) -> Option<&Balance> {
        self.cash_by_code
            .get(code)
            .and_then(|&index| self.cash.get(index))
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
                ..
            } => differences.is_empty() && foreign_executions.is_empty(),
        }
    }
}

/// One result of comparing a book with a report, borrowed from the book, the report and the
/// ledger, so that producing it allocates nothing. [`Difference`] and the three execution lists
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
}

/// Whether a [`Comparison`] has visited everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// Call [`Comparison::advance`] again.
    More,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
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
    stage: Stage,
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
            stage: Stage::BookPositions,
            index: 0,
            after: None,
            scanned: 0,
            held: false,
        }
    }

    pub fn is_done(&self) -> bool {
        self.stage == Stage::Done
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
        policy: impl Fn(&Execution) -> ForeignPolicy,
        mut visit: impl FnMut(Finding<'_>),
    ) -> Result<Progress, SnapshotError> {
        if snapshot.scope != book.scope {
            return Err(SnapshotError::ScopeMismatch);
        }
        let mut budget = max_steps;
        while budget > 0 && self.stage != Stage::Done {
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
        Ok(if self.stage == Stage::Done {
            Progress::Done
        } else {
            Progress::More
        })
    }

    fn next_stage(&self) -> Stage {
        match self.stage {
            Stage::BookPositions => Stage::VenuePositions,
            Stage::VenuePositions => Stage::BookCash,
            Stage::BookCash => Stage::VenueCash,
            Stage::VenueCash => Stage::Executions,
            Stage::Executions | Stage::Done => Stage::Done,
        }
    }

    /// Visit the next row of the current stage; false when the stage has none left.
    fn visit_row<'a>(
        &mut self,
        book: &'a Book,
        ledger: &'a ExecutionLedger,
        snapshot: &'a Snapshot,
        policy: &impl Fn(&Execution) -> ForeignPolicy,
        visit: &mut impl FnMut(Finding<'a>),
    ) -> bool {
        match self.stage {
            Stage::BookPositions => {
                let Some((instrument, position)) = book.positions().nth(self.index) else {
                    return false;
                };
                self.index = self.index.saturating_add(1);
                let row = snapshot.positions.get(&instrument);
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
            Stage::VenuePositions => {
                let lower = self.after.map_or(Bound::Unbounded, Bound::Excluded);
                let Some((instrument, row)) = snapshot.positions.range((lower, Bound::Unbounded)).next()
                else {
                    return false;
                };
                self.after = Some(*instrument);
                if book.position(instrument).is_none() && !row.quantity.is_zero() {
                    visit(Finding::Position {
                        instrument: *instrument,
                        book: Decimal::ZERO,
                        venue: row.quantity,
                    });
                }
            }
            Stage::BookCash => {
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
            Stage::VenueCash => {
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
            Stage::Executions => {
                let Some(execution) = snapshot.executions.get(self.index) else {
                    return false;
                };
                self.index = self.index.saturating_add(1);
                match ledger.get(&execution.scope, &execution.fill.execution_id) {
                    Some(previous) if previous != execution => visit(Finding::ConflictingExecution {
                        book: previous,
                        venue: execution,
                    }),
                    Some(_) => {}
                    None => visit(match policy(execution) {
                        ForeignPolicy::Foreign => Finding::Foreign(execution),
                        ForeignPolicy::Excluded => Finding::Excluded(execution),
                        ForeignPolicy::PreAdopted => Finding::PreAdopted(execution),
                    }),
                }
            }
            Stage::Done => return false,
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
        policy: impl Fn(&Execution) -> ForeignPolicy,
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
            },
        )?;
        Ok(Reconciliation::Compared {
            differences,
            foreign_executions,
            excluded,
            pre_adopted,
        })
    }
}
