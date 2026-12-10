//! The node's mapping of accounting between engines: whom a fee belongs to, execution's
//! confirmation as an input, and what an overdue fee's account hold asks of the partitions.

use execution_engine::{Association, ExecutionState};
use ids::{EvidenceId, StrategyTag};
use portfolio::FeeStatus;
use portfolio_engine::{Confirmation, FeeChange, PortfolioState};

use crate::{Code, Engine, HoldRequest, Reason, Scope};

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
