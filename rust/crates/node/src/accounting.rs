//! The node's mapping of accounting between engines: whom a fee belongs to, execution's
//! confirmation as an input, what an overdue fee's account hold asks of the partitions and what
//! the books take from a venue's report.

use controls_engine::AccountAccounting;
use execution_engine::{Association, ExecutionState};
use ids::CommandId;
use ids::{EvidenceId, StrategyTag};
use portfolio::{FeeStatus, Unattributed};
use portfolio_engine::{Confirmation, FeeChange, PortfolioState, ReportEnd, ReportRow};

use clock::Timestamp;

use crate::{Code, Completeness, Engine, HoldRequest, Query, Reason, ReconciliationRow, Scope};

/// The strategy whose order the fee's execution filled, for
/// [`strategy_engine::Event::Fee`]. `None` while the fee waits, or when the partition no longer
/// holds the order. The ledger may already have dropped the execution.
#[must_use]
pub fn fee_owner(execution: &ExecutionState, change: &FeeChange) -> Option<StrategyTag> {
    let tracked = execution.order(&change.order?)?;
    if tracked.order().scope() != change.scope {
        return None;
    }
    Some(tracked.clearance().strategy)
}

/// The input that carries execution's confirmation; `evidence` names the retained record it was
/// made from. Send it as [`crate::Input::Accounting`] from a source bound for `confirmation`.
#[must_use]
pub fn confirmation(association: Association, evidence: EvidenceId) -> Confirmation {
    Confirmation {
        scope: association.scope(),
        execution: association.execution(),
        order: association.order(),
        evidence,
    }
}

/// The account to halt, if `request` is the portfolio engine's for an overdue fee. Place it in
/// controls with [`controls_engine::Reason::FeeOverdue`].
#[must_use]
pub fn overdue_fee_account(request: &HoldRequest) -> Option<orders::Scope> {
    let overdue =
        request.source == Engine::Portfolio && request.reason == Reason::Fault(Code::FeeExecutionOverdue);
    match request.scope {
        Scope::Account(account) if overdue => Some(account),
        Scope::Node | Scope::Account(_) | Scope::Strategy(_) | Scope::Instrument(_) => None,
    }
}

/// Whether the book of `account` has no overdue fee, for
/// [`controls_engine::AccountAccounting::fees_resolved`]. No for an account without a book.
#[must_use]
pub fn overdue_fees_resolved(books: &PortfolioState, account: &orders::Scope) -> bool {
    books.book(account).is_some_and(|book| {
        book.waiting_fees()
            .all(|waiting| waiting.status != FeeStatus::Overdue)
    })
}

/// What controls reads of the books before it releases an overdue fee's account hold.
#[derive(Debug, Clone, Copy)]
pub struct BookAccounting<'a>(pub &'a PortfolioState);

impl AccountAccounting for BookAccounting<'_> {
    fn fees_resolved(&self, account: &orders::Scope) -> bool {
        overdue_fees_resolved(self.0, account)
    }

    fn reconciled_since(&self, account: &orders::Scope, since: Timestamp) -> bool {
        self.0.reconciled_since(account, since)
    }
}

/// The report a question for the venue asks for, to give to [`portfolio_engine::report_begin`];
/// `None` for any other question.
#[must_use]
pub fn requested_report(query: &Query) -> Option<(CommandId, orders::Scope)> {
    match query {
        Query::Report {
            scope, request_id, ..
        } => Some((*request_id, *scope)),
        Query::Command { .. } => None,
    }
}

/// What the books compare of a report row, for [`portfolio_engine::report_row`]. An order row
/// is only counted.
#[must_use]
pub fn account_row(row: &ReconciliationRow) -> ReportRow {
    match row {
        ReconciliationRow::LeftOut(row) => ReportRow::LeftOut(*row),
        ReconciliationRow::LeftOutTraded => ReportRow::LeftOutTraded,
        ReconciliationRow::Position(position) => ReportRow::Position(position.clone()),
        ReconciliationRow::Cash(balance) => ReportRow::Cash(*balance),
        ReconciliationRow::Execution(execution) => ReportRow::Execution(execution.clone()),
        ReconciliationRow::UnattributedExecution {
            execution_id,
            executed_at,
        } => ReportRow::Unattributed(Unattributed {
            execution_id: *execution_id,
            executed_at: *executed_at,
        }),
        ReconciliationRow::Order { .. } => ReportRow::Other,
    }
}

/// The end marker of a report as the books take it, for [`portfolio_engine::report_end`]. The
/// books compare positions, cash and the execution window, each by its own assertion.
#[must_use]
pub fn account_end(rows: u64, cutoff: Timestamp, complete: Completeness) -> ReportEnd {
    ReportEnd {
        rows,
        cutoff,
        positions_complete: complete.positions,
        cash_complete: complete.cash,
        executions_complete: complete.executions,
    }
}
