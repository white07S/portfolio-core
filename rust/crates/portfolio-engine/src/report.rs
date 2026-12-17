//! The report lifecycle: a venue's report of one account is staged row by row, compared with
//! the book as it stood at the report's cutoff, and an agreement lasts until a late fact makes
//! it out of date or it reaches the configured age. Nothing here changes a balance, and nothing
//! allocates: all storage is reserved with the partition.

use std::time::Duration;

use clock::Timestamp;
use ids::{CommandId, EvidenceId, ExecutionId, InstrumentId};
use money::Currency;
use orders::{Execution, ExecutionLedger, Scope};
use portfolio::{
    ApplyError, Balance, Book, Comparison, Finding, ForeignPolicy, Progress, ReportedPosition, Snapshot,
    SnapshotError, Unattributed,
};
use rust_decimal::Decimal;
use serde::Deserialize;

use crate::accounting::Alert;
use crate::fill::Output;
use crate::state::{Held, PortfolioState};

/// One row of a report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportRow {
    /// Observations precede the other rows in the configured order for this book.
    LeftOut(portfolio::LeftOut),
    /// An execution in a contract outside the book. Never eligible for classification.
    LeftOutTraded,
    Position(ReportedPosition),
    Cash(Balance),
    Execution(Execution),
    /// An execution that cannot be told as the node's, such as one made by hand. It books
    /// nothing. It is judged by its id: foreign unless the ledger does not know it and a
    /// [`Classification`] names it.
    Unattributed(Unattributed),
    /// A row the books do not compare. It still counts towards [`ReportEnd::rows`].
    Other,
}

/// The end marker of a report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportEnd {
    /// How many rows the report has, [`ReportRow::Other`] ones included.
    pub rows: u64,
    /// When the venue observed what the report says.
    pub cutoff: Timestamp,
    /// The venue asserts that every position is listed, so that an omitted one is zero.
    pub positions_complete: bool,
    /// The same for cash.
    pub cash_complete: bool,
    /// Every execution of the window asked for is listed.
    pub executions_complete: bool,
}

/// A problem detected while staging. Left-out findings use the existing session marker
/// until the end of the report, when they join the comparison like position differences.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Defect {
    LeftOutMismatch,
    LeftOutTraded,
    LeftOutMismatchAndTraded,
    /// An instrument, currency or execution id is listed twice.
    DuplicateRow,
    /// An execution of another venue or account.
    ForeignScope,
    /// A currency code with two definitions.
    Currency,
    /// A duplicate row and an already reported left-out trade, in either order.
    DuplicateRowAndTraded,
    /// A foreign scope and an already reported left-out trade, in either order.
    ForeignScopeAndTraded,
    /// A currency conflict and an already reported left-out trade, in either order.
    CurrencyAndTraded,
}

impl Defect {
    /// Keep the first row defect even when a trade is reported in the same session.
    fn with_trade(self) -> Self {
        match self {
            Self::LeftOutMismatch => Self::LeftOutMismatchAndTraded,
            Self::DuplicateRow => Self::DuplicateRowAndTraded,
            Self::ForeignScope => Self::ForeignScopeAndTraded,
            Self::Currency => Self::CurrencyAndTraded,
            Self::LeftOutTraded
            | Self::LeftOutMismatchAndTraded
            | Self::DuplicateRowAndTraded
            | Self::ForeignScopeAndTraded
            | Self::CurrencyAndTraded => self,
        }
    }

    /// Separate the pending defect from the trade already reported during staging.
    fn split_trade(self) -> (Option<Self>, bool) {
        match self {
            Self::LeftOutTraded => (None, true),
            Self::LeftOutMismatchAndTraded => (Some(Self::LeftOutMismatch), true),
            Self::DuplicateRowAndTraded => (Some(Self::DuplicateRow), true),
            Self::ForeignScopeAndTraded => (Some(Self::ForeignScope), true),
            Self::CurrencyAndTraded => (Some(Self::Currency), true),
            Self::LeftOutMismatch | Self::DuplicateRow | Self::ForeignScope | Self::Currency => {
                (Some(self), false)
            }
        }
    }
}

/// How a report ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportResult {
    /// Complete, aligned, and no difference.
    Agreed,
    Differs,
    /// A later report was asked for before this one had ended.
    Missing,
    /// Rows are missing or not asserted complete, do not fit, or the venue looked before the
    /// report was asked for.
    Incomplete,
    /// The book cannot be compared as of the cutoff: it holds a later fact, a fee effective by
    /// the cutoff is still waiting, or an input effective by the cutoff arrived during the
    /// comparison. Ask for a fresh report.
    Unaligned,
    /// The cutoff is older than `portfolio.report_max_age`.
    Stale,
    Defective(Defect),
}

/// The end of one report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportSummary {
    pub request_id: CommandId,
    pub scope: Scope,
    pub result: ReportResult,
    /// `None` when the report had no end marker.
    pub cutoff: Option<Timestamp>,
    /// The book's revision that was compared, or the current one when none was.
    pub revision: u64,
    pub differences: u32,
    /// Executions the recorded evidence keeps out of the comparison.
    pub excluded: u32,
    pub pre_adopted: u32,
}

/// One finding of a comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Difference {
    LeftOutMismatch,
    LeftOutTraded,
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
        execution: ExecutionId,
    },
    /// Reported, unknown to the execution ledger and not excused by evidence.
    Foreign {
        execution: ExecutionId,
    },
    /// Not a difference: listed for audit.
    Excluded {
        execution: ExecutionId,
    },
    /// Not a difference: listed for audit.
    PreAdopted {
        execution: ExecutionId,
    },
}

/// A [`Difference`] of the report `request_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportFinding {
    pub request_id: CommandId,
    pub scope: Scope,
    pub difference: Difference,
}

/// Why a report asks for a halt of its account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportFault {
    LeftOutMismatch,
    LeftOutTraded,
    PositionMismatch,
    CashMismatch,
    ConflictingExecution,
    ForeignExecution,
    Defective(Defect),
    /// An agreement reached its maximum age and no later one replaced it.
    Stale,
}

/// How the evidence classifies an execution the ledger does not know.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForeignClass {
    /// Outside the accounting scope of this node.
    Excluded,
    /// Accounted for outside the retained history.
    PreAdopted,
}

/// Recorded evidence about one execution a report lists and the ledger does not know. It
/// arrives as an [`crate::AccountingInput`] from a source bound for `foreign_evidence`. It
/// books nothing and hides no position or cash difference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Classification {
    pub scope: Scope,
    pub execution: ExecutionId,
    pub class: ForeignClass,
    /// The record that supports the decision.
    pub evidence: EvidenceId,
}

/// A report being staged or compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Session {
    pub request_id: CommandId,
    pub requested_at: Timestamp,
    /// Rows seen so far.
    pub received: u64,
    /// A row did not fit `portfolio.capacity.report_rows`.
    pub overflowed: bool,
    /// The first row defect or pending mismatch, and whether a left-out trade was reported.
    pub defect: Option<Defect>,
    /// `None` until the end marker arrives.
    pub comparing: Option<Comparing>,
}

/// How far the comparison of an ended report has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Comparing {
    pub cutoff: Timestamp,
    /// The book's revision in the frozen view.
    pub revision: u64,
    /// What is being compared is no longer what the view was taken from: an input effective by
    /// the cutoff has arrived, or the ledger may have dropped a reported execution since.
    pub late: bool,
    /// The latest execution time of a reported execution that was already past the ledger's
    /// retention horizon when the view was taken. An unknown one executed after this was not,
    /// so the ledger may have held it then.
    pub expired_through: Timestamp,
    pub differs: bool,
    pub differences: u32,
    pub excluded: u32,
    pub pre_adopted: u32,
    pub cursor: Comparison,
}

/// The last agreement of an account, until its age runs out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Agreement {
    /// The report that agreed.
    pub request_id: CommandId,
    /// When the report that agreed was asked for.
    pub requested_at: Timestamp,
    pub cutoff: Timestamp,
    /// The cutoff, or the time it was concluded if the venue's clock is ahead.
    pub as_of: Timestamp,
    pub expires: Timestamp,
    /// A later input or a differing report has made it out of date.
    pub voided: bool,
}

/// The report storage of one book.
#[derive(Debug)]
pub(crate) struct Reports {
    /// The latest effective time of anything posted to the book.
    pub(crate) latest_effective: Timestamp,
    pub(crate) session: Option<Session>,
    pub(crate) agreement: Option<Agreement>,
    pub(crate) rows: Snapshot,
    /// The book as it stood when the comparison began; stale while none is under way.
    pub(crate) view: Book,
    /// Sorted by execution id.
    pub(crate) classifications: Vec<Classification>,
}

impl PartialEq for Reports {
    fn eq(&self, other: &Self) -> bool {
        self.latest_effective == other.latest_effective
            && self.session == other.session
            && self.agreement == other.agreement
            && self.rows == other.rows
            && self.classifications == other.classifications
            && (self.comparing().is_none() || self.view == other.view)
    }
}

impl Eq for Reports {}

impl Reports {
    /// `book` is the empty book the view is a copy of.
    pub(crate) fn try_new(book: Book, rows: usize, classifications: usize) -> Option<Self> {
        let mut held = Vec::new();
        held.try_reserve_exact(classifications).ok()?;
        Some(Self {
            latest_effective: Timestamp::from_unix_nanos(i64::MIN),
            session: None,
            agreement: None,
            rows: Snapshot::with_capacity(*book.scope(), rows)?,
            view: book,
            classifications: held,
        })
    }

    pub(crate) fn copy_from(&mut self, source: &Self) {
        self.latest_effective = source.latest_effective;
        self.session = source.session;
        self.agreement = source.agreement;
        self.rows.copy_from(&source.rows);
        if source.comparing().is_some() {
            self.view.copy_from(&source.view);
        }
        self.classifications.clear();
        self.classifications.extend_from_slice(&source.classifications);
    }

    fn comparing(&self) -> Option<&Comparing> {
        self.session.as_ref()?.comparing.as_ref()
    }

    /// An input effective at `effective_at` has been admitted: what was concluded or is being
    /// compared as of a cutoff at or after it no longer holds.
    pub(crate) fn admitted(&mut self, effective_at: Timestamp) {
        if let Some(agreement) = &mut self.agreement
            && agreement.cutoff >= effective_at
        {
            agreement.voided = true;
        }
        if let Some(comparing) = self
            .session
            .as_mut()
            .and_then(|session| session.comparing.as_mut())
            && comparing.cutoff >= effective_at
        {
            comparing.late = true;
        }
    }

    /// The same for an input that also changed the book.
    pub(crate) fn posted(&mut self, effective_at: Timestamp) {
        self.latest_effective = self.latest_effective.max(effective_at);
        self.admitted(effective_at);
    }

    pub(crate) fn classification(&self, execution: &ExecutionId) -> Result<usize, usize> {
        self.classifications
            .binary_search_by(|held| held.execution.cmp(execution))
    }
}

/// A report of one book as plain data, for saving the partition.
#[derive(Debug, Clone, Copy)]
pub struct ReportState<'a> {
    pub latest_effective: Timestamp,
    pub session: Option<Session>,
    pub agreement: Option<Agreement>,
    /// The staged rows.
    pub rows: &'a Snapshot,
    /// The frozen book, while a comparison is under way.
    pub view: Option<&'a Book>,
    /// In execution id order.
    pub classifications: &'a [Classification],
}

/// A saved [`ReportState`], for [`PortfolioState::restore_report`].
#[derive(Debug)]
pub struct SavedReport<R, C> {
    pub latest_effective: Timestamp,
    pub session: Option<Session>,
    pub agreement: Option<Agreement>,
    pub rows: R,
    pub classifications: C,
}

impl PortfolioState {
    /// The reports of the book of `scope`.
    #[must_use]
    pub fn report(&self, scope: &Scope) -> Option<ReportState<'_>> {
        let reports = &self.held(scope)?.reports;
        Some(ReportState {
            latest_effective: reports.latest_effective,
            session: reports.session,
            agreement: reports.agreement,
            rows: &reports.rows,
            view: reports.comparing().map(|_| &reports.view),
            classifications: &reports.classifications,
        })
    }

    /// Replace the reports of the book of `scope` with saved ones. `view` fills the frozen
    /// book, and is called only when a comparison was under way. Does not allocate.
    ///
    /// # Errors
    /// [`ApplyError::BrokenState`] when the saved reports do not fit this partition or each
    /// other. The partition is then partly restored: discard it.
    pub fn restore_report<R, C>(
        &mut self,
        scope: &Scope,
        saved: SavedReport<R, C>,
        view: impl FnOnce(&mut Book) -> Result<(), ApplyError>,
    ) -> Result<(), ApplyError>
    where
        R: IntoIterator<Item = ReportRow>,
        C: IntoIterator<Item = Classification>,
    {
        let (_, held) = self.find_held(scope).ok_or(ApplyError::BrokenState)?;
        let reports = &mut held.reports;
        reports.latest_effective = saved.latest_effective;
        reports.session = saved.session;
        reports.agreement = saved.agreement;
        reports.rows.clear();
        let mut last_unattributed = None;
        for row in saved.rows {
            // Saved in id order, as the classifications are.
            if let ReportRow::Unattributed(row) = &row
                && last_unattributed.replace(row.execution_id) >= Some(row.execution_id)
            {
                return Err(ApplyError::BrokenState);
            }
            push(&mut reports.rows, row).map_err(|_| ApplyError::BrokenState)?;
        }
        reports.classifications.clear();
        for classification in saved.classifications {
            let ordered = reports
                .classifications
                .last()
                .is_none_or(|last| last.execution < classification.execution);
            if !ordered
                || classification.scope != *scope
                || reports.classifications.len() >= reports.classifications.capacity()
            {
                return Err(ApplyError::BrokenState);
            }
            reports.classifications.push(classification);
        }
        if reports.comparing().is_some() {
            view(&mut reports.view)?;
        }
        Ok(())
    }

    /// Whether a complete, aligned report of `account` with a cutoff after `since` agreed with
    /// the book, and nothing since has made it out of date. Without one, no.
    #[must_use]
    pub fn reconciled_since(&self, account: &Scope, since: Timestamp) -> bool {
        self.held(account)
            .and_then(|held| held.reports.agreement)
            .is_some_and(|agreement| !agreement.voided && agreement.as_of > since)
    }

    /// [`Self::reconciled_since`] for a report that was also asked for after `since`.
    #[must_use]
    pub fn reconciliation_started_since(&self, account: &Scope, since: Timestamp) -> bool {
        self.held(account)
            .and_then(|held| held.reports.agreement)
            .is_some_and(|agreement| agreement.requested_at > since)
            && self.reconciled_since(account, since)
    }
}

fn push(snapshot: &mut Snapshot, row: ReportRow) -> Result<(), SnapshotError> {
    match row {
        ReportRow::Position(row) => snapshot.push_position(row),
        ReportRow::Cash(row) => snapshot.push_cash(row),
        ReportRow::Execution(row) => snapshot.push_execution(row),
        ReportRow::Unattributed(row) => snapshot.push_unattributed(row),
        ReportRow::LeftOut(_) | ReportRow::LeftOutTraded | ReportRow::Other => Ok(()),
    }
}

fn summary(held: &Held, session: &Session, result: ReportResult) -> ReportSummary {
    let comparing = session.comparing;
    ReportSummary {
        request_id: session.request_id,
        scope: *held.book.scope(),
        result,
        cutoff: comparing.map(|comparing| comparing.cutoff),
        revision: comparing.map_or(held.revision, |comparing| comparing.revision),
        differences: comparing.map_or(0, |comparing| comparing.differences),
        excluded: comparing.map_or(0, |comparing| comparing.excluded),
        pre_adopted: comparing.map_or(0, |comparing| comparing.pre_adopted),
    }
}

/// Drop the session and its rows and say how it ended.
fn conclude<O: Output>(
    held: &mut Held,
    session: Session,
    result: ReportResult,
    out: &mut O,
) -> Result<(), O::Error> {
    let summary = summary(held, &session, result);
    held.reports.session = None;
    held.reports.rows.clear();
    // A mismatch that already asked for a halt counts, however the report ends.
    if (matches!(result, ReportResult::Differs | ReportResult::Defective(_))
        || session.comparing.is_some_and(|comparing| comparing.differs))
        && let Some(agreement) = &mut held.reports.agreement
    {
        agreement.voided = true;
    }
    out.reported(summary)
}

/// The report `request_id` of the account `scope` has been asked for at `now`. An earlier one
/// still open ends as `Missing`, or `Incomplete` if it had ended and was being compared. An
/// account without a book is ignored.
///
/// # Errors
/// The output's; discard the turn.
pub fn report_begin<O: Output>(
    state: &mut PortfolioState,
    request_id: CommandId,
    scope: Scope,
    now: Timestamp,
    out: &mut O,
) -> Result<(), O::Error> {
    let Some((_, held)) = state.find_held(&scope) else {
        return Ok(());
    };
    if let Some(earlier) = held.reports.session {
        let result = match earlier.comparing {
            Some(_) => ReportResult::Incomplete,
            None => ReportResult::Missing,
        };
        conclude(held, earlier, result, out)?;
    }
    held.reports.session = Some(Session {
        request_id,
        requested_at: now,
        received: 0,
        overflowed: false,
        defect: None,
        comparing: None,
    });
    Ok(())
}

/// Stage one row of the report `request_id`. A row of any other report, or after its end
/// marker, is ignored. The first defective row asks for a halt of the account at once.
///
/// # Errors
/// The output's; discard the turn.
pub fn report_row<O: Output>(
    state: &mut PortfolioState,
    request_id: CommandId,
    scope: Scope,
    row: ReportRow,
    out: &mut O,
) -> Result<(), O::Error> {
    let Some((_, held)) = state.find_held(&scope) else {
        return Ok(());
    };
    let reports = &mut held.reports;
    let Some(session) = reports
        .session
        .as_mut()
        .filter(|session| session.request_id == request_id && session.comparing.is_none())
    else {
        return Ok(());
    };
    // The row count doubles as the cursor through the configured prefix. An omitted,
    // extra or repeated row cannot stand in for another contract.
    let expected = usize::try_from(session.received)
        .ok()
        .and_then(|i| held.left_out.get(i));
    let mismatch = match (&row, expected) {
        (ReportRow::LeftOut(observed), Some(expected)) => !expected.agrees(*observed),
        (ReportRow::LeftOut(_), None) | (_, Some(_)) => true,
        (_, None) => false,
    };
    if mismatch && session.defect.is_none() {
        session.defect = Some(Defect::LeftOutMismatch);
    }
    // A trade is evidence even if another kind fails or the end marker never arrives.
    let (pending, traded) = session.defect.map_or((None, false), Defect::split_trade);
    if matches!(row, ReportRow::LeftOutTraded) && !traded {
        out.report_finding(ReportFinding {
            request_id,
            scope,
            difference: Difference::LeftOutTraded,
        })?;
        out.alert(scope, Alert::Report(ReportFault::LeftOutTraded))?;
        if let Some(agreement) = &mut reports.agreement {
            agreement.voided = true;
        }
        session.defect = Some(pending.map_or(Defect::LeftOutTraded, Defect::with_trade));
    }
    session.received = session.received.saturating_add(1);
    let defect = match push(&mut reports.rows, row) {
        Ok(()) => return Ok(()),
        Err(SnapshotError::Full) => {
            session.overflowed = true;
            return Ok(());
        }
        Err(
            SnapshotError::DuplicatePosition
            | SnapshotError::DuplicateCurrency
            | SnapshotError::DuplicateExecution,
        ) => Defect::DuplicateRow,
        Err(SnapshotError::ScopeMismatch) => Defect::ForeignScope,
        Err(SnapshotError::CurrencyMismatch) => Defect::Currency,
    };
    if matches!(pending, None | Some(Defect::LeftOutMismatch)) {
        session.defect = Some(if traded { defect.with_trade() } else { defect });
        out.alert(scope, Alert::Report(ReportFault::Defective(defect)))?;
    }
    Ok(())
}

/// The end marker of the report `request_id`. A complete report that can be aligned with the
/// book is compared with it: the book is copied, and the first
/// `portfolio.capacity.comparison_step` steps are taken. If more remain,
/// [`Output::report_pending`] says so: call [`report_continue`] in a later turn.
///
/// The end of any other report, or a second end, is ignored.
///
/// A reader of the partition cannot conclude a report:
///
/// ```compile_fail,E0596
/// fn end<O: portfolio_engine::Output>(
///     read: &portfolio_engine::PortfolioState,
///     request: ids::CommandId,
///     scope: orders::Scope,
///     marker: portfolio_engine::ReportEnd,
///     now: clock::Timestamp,
///     ledger: &orders::ExecutionLedger,
///     out: &mut O,
/// ) {
///     let _ = portfolio_engine::report_end(read, request, scope, marker, now, ledger, out);
/// }
/// ```
///
/// # Errors
/// The output's; discard the turn.
pub fn report_end<O: Output>(
    state: &mut PortfolioState,
    request_id: CommandId,
    scope: Scope,
    end: ReportEnd,
    now: Timestamp,
    ledger: &ExecutionLedger,
    out: &mut O,
) -> Result<(), O::Error> {
    report_end_with_trade_hold(state, (request_id, scope), end, false, now, ledger, out)
}

/// Like [`report_end`], with the account's outstanding left-out trade hold. A later
/// execution window cannot disprove the trade. Keep comparing the rows, but never
/// grant agreement or report the old execution as a new finding.
///
/// # Errors
/// The output's. Discard the turn on error.
pub fn report_end_with_trade_hold<O: Output>(
    state: &mut PortfolioState,
    (request_id, scope): (CommandId, Scope),
    end: ReportEnd,
    trade_hold: bool,
    now: Timestamp,
    ledger: &ExecutionLedger,
    out: &mut O,
) -> Result<(), O::Error> {
    let max_age = state.report_max_age;
    let Some((_, held)) = state.find_held(&scope) else {
        return Ok(());
    };
    let Some(mut session) = held
        .reports
        .session
        .filter(|session| session.request_id == request_id && session.comparing.is_none())
    else {
        return Ok(());
    };
    let complete = end.positions_complete && end.cash_complete && end.executions_complete;
    let missing = usize::try_from(session.received).is_ok_and(|n| n < held.left_out.len());
    let (pending, traded) = session.defect.take().map_or((None, false), Defect::split_trade);
    let mismatch = match pending {
        Some(Defect::LeftOutMismatch) => true,
        None => missing,
        Some(defect) => return conclude(held, session, ReportResult::Defective(defect), out),
    };
    let refused = if !complete
        || session.overflowed
        || session.received != end.rows
        || end.cutoff < session.requested_at
    {
        Some(ReportResult::Incomplete)
    } else if expiry(end.cutoff, max_age) <= now {
        Some(ReportResult::Stale)
    } else if held.reports.latest_effective > end.cutoff {
        Some(ReportResult::Unaligned)
    } else {
        None
    };
    if let Some(result) = refused {
        return conclude(held, session, result, out);
    }
    held.reports.view.copy_from(&held.book);
    let rows = &held.reports.rows;
    let expired_through = rows
        .executions()
        .iter()
        .map(|execution| execution.fill.executed_at)
        .chain(rows.unattributed().iter().map(|row| row.executed_at))
        .filter(|&executed_at| ledger.is_too_old(executed_at))
        .max()
        .unwrap_or(Timestamp::from_unix_nanos(i64::MIN));
    let mut comparing = Comparing {
        cutoff: end.cutoff,
        revision: held.revision,
        late: false,
        expired_through,
        // The trade was reported when it arrived.
        differs: traded || trade_hold,
        differences: u32::from(traded),
        excluded: 0,
        pre_adopted: 0,
        cursor: Comparison::new(),
    };
    if mismatch {
        comparing.record(
            request_id,
            scope,
            Difference::LeftOutMismatch,
            Some(ReportFault::LeftOutMismatch),
            out,
        )?;
    }
    session.comparing = Some(comparing);
    held.reports.session = Some(session);
    report_continue(state, request_id, scope, now, ledger, out)
}

/// Compare the next part of an ended report. Anything else is ignored.
///
/// # Errors
/// The output's; discard the turn.
pub fn report_continue<O: Output>(
    state: &mut PortfolioState,
    request_id: CommandId,
    scope: Scope,
    now: Timestamp,
    ledger: &ExecutionLedger,
    out: &mut O,
) -> Result<(), O::Error> {
    let (max_age, step) = (state.report_max_age, state.comparison_step);
    let Some((index, held)) = state.find_held(&scope) else {
        return Ok(());
    };
    let Some(mut session) = held
        .reports
        .session
        .filter(|session| session.request_id == request_id)
    else {
        return Ok(());
    };
    let Some(mut comparing) = session.comparing else {
        return Ok(());
    };
    if comparing.late {
        return conclude(held, session, ReportResult::Unaligned, out);
    }
    let progress = compare(&held.reports, ledger, &mut comparing, request_id, step, out)?;
    session.comparing = Some(comparing);
    let Some(progress) = progress else {
        // The view and the rows are of one book, so this does not happen; never agree on it.
        return conclude(held, session, ReportResult::Defective(Defect::ForeignScope), out);
    };
    if progress == Progress::More {
        held.reports.session = Some(session);
        return out.report_pending(request_id, scope);
    }
    let as_of = comparing.cutoff.min(now);
    let expires = expiry(as_of, max_age);
    // A fee that is waiting leaves the accounting history short of the cutoff.
    let result = if comparing.late || waiting_by(&held.reports.view, comparing.cutoff) {
        ReportResult::Unaligned
    } else if comparing.differs {
        ReportResult::Differs
    } else if expires <= now {
        ReportResult::Stale
    } else {
        ReportResult::Agreed
    };
    if result == ReportResult::Agreed {
        held.reports.agreement = Some(Agreement {
            request_id,
            requested_at: session.requested_at,
            cutoff: comparing.cutoff,
            as_of,
            expires,
            voided: false,
        });
        out.report_timer(index, expires)?;
    }
    conclude(held, session, result, out)
}

/// Whether a fee effective by `cutoff` is still waiting.
fn waiting_by(book: &Book, cutoff: Timestamp) -> bool {
    book.waiting_fees()
        .any(|waiting| waiting.fee.effective_at() <= cutoff)
}

/// Whether the fees effective by `cutoff` that wait in `currency` can account for the whole
/// difference between the book's cash and the venue's: the venue holds less, by no more than their
/// sum. A fee is never negative.
fn explained_by_waiting(
    book: &Book,
    cutoff: Timestamp,
    currency: Currency,
    book_cash: Decimal,
    venue_cash: Decimal,
) -> bool {
    let waiting = book
        .waiting_fees()
        .filter(|waiting| {
            waiting.fee.effective_at() <= cutoff && waiting.fee.amount().currency().code() == currency.code()
        })
        .try_fold(Decimal::ZERO, |sum, waiting| {
            sum.checked_add(waiting.fee.amount().amount())
        });
    let (Some(waiting), Some(difference)) = (waiting, book_cash.checked_sub(venue_cash)) else {
        return false;
    };
    !difference.is_sign_negative() && difference <= waiting
}

fn expiry(from: Timestamp, max_age: Duration) -> Timestamp {
    from.plus(max_age)
}

/// One turn of the comparison. `None` when the view and the rows are of different accounts.
fn compare<O: Output>(
    reports: &Reports,
    ledger: &ExecutionLedger,
    comparing: &mut Comparing,
    request_id: CommandId,
    step: usize,
    out: &mut O,
) -> Result<Option<Progress>, O::Error> {
    let scope = *reports.view.scope();
    let cutoff = comparing.cutoff;
    let mut cursor = comparing.cursor;
    let mut failed = None;
    let policy = |execution: &ExecutionId| {
        let class = reports
            .classification(execution)
            .ok()
            .and_then(|at| reports.classifications.get(at))
            .map(|held| held.class);
        match class {
            None => ForeignPolicy::Foreign,
            Some(ForeignClass::Excluded) => ForeignPolicy::Excluded,
            Some(ForeignClass::PreAdopted) => ForeignPolicy::PreAdopted,
        }
    };
    let progress = cursor.advance(&reports.view, ledger, &reports.rows, step, policy, |finding| {
        if failed.is_some() {
            return;
        }
        match finding {
            // Neither agreed nor a mismatch: the report ends unaligned while the fee waits.
            Finding::Cash {
                currency,
                book,
                venue,
            } if explained_by_waiting(&reports.view, cutoff, currency, book, venue) => return,
            // Unknown now, but perhaps only because the ledger has dropped it since the view
            // was taken, so nothing can be said of it.
            Finding::Foreign(Execution { fill, .. })
            | Finding::Excluded(Execution { fill, .. })
            | Finding::PreAdopted(Execution { fill, .. })
                if ledger.is_too_old(fill.executed_at) && fill.executed_at > comparing.expired_through =>
            {
                comparing.late = true;
                return;
            }
            Finding::Unattributed(row, _)
                if ledger.is_too_old(row.executed_at) && row.executed_at > comparing.expired_through =>
            {
                comparing.late = true;
                return;
            }
            Finding::Position { .. }
            | Finding::Cash { .. }
            | Finding::PositionCurrency { .. }
            | Finding::CashCurrency { .. }
            | Finding::ConflictingExecution { .. }
            | Finding::Foreign(_)
            | Finding::Excluded(_)
            | Finding::PreAdopted(_)
            | Finding::Unattributed(..) => {}
        }
        let (difference, fault) = classify(finding);
        failed = comparing.record(request_id, scope, difference, fault, out).err();
    });
    comparing.cursor = cursor;
    match failed {
        Some(error) => Err(error),
        None => Ok(progress.ok()),
    }
}

impl Comparing {
    /// Count each finding, requesting just one halt for the first difference.
    fn record<O: Output>(
        &mut self,
        request_id: CommandId,
        scope: Scope,
        difference: Difference,
        fault: Option<ReportFault>,
        out: &mut O,
    ) -> Result<(), O::Error> {
        match difference {
            Difference::Excluded { .. } => self.excluded = self.excluded.saturating_add(1),
            Difference::PreAdopted { .. } => self.pre_adopted = self.pre_adopted.saturating_add(1),
            Difference::LeftOutMismatch
            | Difference::LeftOutTraded
            | Difference::Position { .. }
            | Difference::Cash { .. }
            | Difference::PositionCurrency { .. }
            | Difference::CashCurrency { .. }
            | Difference::ConflictingExecution { .. }
            | Difference::Foreign { .. } => {
                self.differences = self.differences.saturating_add(1);
            }
        }
        out.report_finding(ReportFinding {
            request_id,
            scope,
            difference,
        })?;
        // An older trade can already block agreement. Still alert on the
        // first difference found in this report.
        if let Some(fault) = fault
            && self.differences == 1
        {
            self.differs = true;
            out.alert(scope, Alert::Report(fault))?;
        }
        Ok(())
    }
}

fn classify(finding: Finding<'_>) -> (Difference, Option<ReportFault>) {
    let position = Some(ReportFault::PositionMismatch);
    let cash = Some(ReportFault::CashMismatch);
    match finding {
        Finding::Position {
            instrument,
            book,
            venue,
        } => (
            Difference::Position {
                instrument,
                book,
                venue,
            },
            position,
        ),
        Finding::Cash {
            currency,
            book,
            venue,
        } => (
            Difference::Cash {
                currency,
                book,
                venue,
            },
            cash,
        ),
        Finding::PositionCurrency {
            instrument,
            book,
            venue,
        } => (
            Difference::PositionCurrency {
                instrument,
                book,
                venue,
            },
            position,
        ),
        Finding::CashCurrency { book, venue } => (Difference::CashCurrency { book, venue }, cash),
        Finding::ConflictingExecution { venue, .. } => (
            Difference::ConflictingExecution {
                execution: venue.fill.execution_id,
            },
            Some(ReportFault::ConflictingExecution),
        ),
        Finding::Foreign(execution) => (
            Difference::Foreign {
                execution: execution.fill.execution_id,
            },
            Some(ReportFault::ForeignExecution),
        ),
        Finding::Excluded(execution) => (
            Difference::Excluded {
                execution: execution.fill.execution_id,
            },
            None,
        ),
        Finding::PreAdopted(execution) => (
            Difference::PreAdopted {
                execution: execution.fill.execution_id,
            },
            None,
        ),
        Finding::Unattributed(row, policy) => {
            let execution = row.execution_id;
            match policy {
                ForeignPolicy::Foreign => (
                    Difference::Foreign { execution },
                    Some(ReportFault::ForeignExecution),
                ),
                ForeignPolicy::Excluded => (Difference::Excluded { execution }, None),
                ForeignPolicy::PreAdopted => (Difference::PreAdopted { execution }, None),
            }
        }
    }
}

/// The report timer of the book at `book`, the number [`Output::report_timer`] named, fired at
/// `now`. An agreement that has reached its age is dropped and a halt of the account is asked
/// for, whether or not a later input had already made it out of date.
///
/// # Errors
/// The output's; discard the turn.
pub fn report_timer<O: Output>(
    state: &mut PortfolioState,
    book: u32,
    now: Timestamp,
    out: &mut O,
) -> Result<(), O::Error> {
    let Some((held, _)) = state.held_and_scratch(book) else {
        return Ok(());
    };
    match held.reports.agreement {
        Some(agreement) if agreement.expires <= now => {
            held.reports.agreement = None;
            out.alert(*held.book.scope(), Alert::Report(ReportFault::Stale))?;
        }
        // Fired early, as a rearmed timer does: the agreement has still to expire.
        Some(agreement) => out.report_timer(book, agreement.expires)?,
        None => {}
    }
    Ok(())
}
