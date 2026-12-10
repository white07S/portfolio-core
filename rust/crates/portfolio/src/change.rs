//! What a fee or a cash movement changed, as its subscribers are told. Every total is the book's.

use clock::Timestamp;
use ids::{ClientOrderId, EvidenceId, ExecutionId, FeeId, MovementId};
use orders::Scope;
use rust_decimal::Decimal;

use crate::{Balance, FeeStatus, MovementKind, MovementTotals};

/// Where a fee stands after a change. The totals are the book's, in the fee's currency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeeChange {
    pub scope: Scope,
    pub id: FeeId,
    /// The execution the fee is for; booked only when `status` is [`FeeStatus::Applied`].
    pub execution: ExecutionId,
    /// The order that execution filled, once the fee is applied: the booking or the
    /// confirmation that applied it named it. `None` while it waits.
    pub order: Option<ClientOrderId>,
    pub evidence: EvidenceId,
    pub amount: Balance,
    pub status: FeeStatus,
    /// Set while the fee waits for its execution.
    pub deadline: Option<Timestamp>,
    /// What this change posted to cash: minus the amount when applied, else zero.
    pub cash_delta: Decimal,
    pub cash: Decimal,
    /// [`Book::applied_fees`].
    pub applied_fees: Decimal,
    /// [`Book::waiting_amount`].
    pub waiting: Decimal,
    /// [`Book::net_income`].
    pub net_income: Decimal,
    pub revision: u64,
}

/// An applied cash movement. The totals are the book's, in the movement's currency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MovementChange {
    pub scope: Scope,
    pub id: MovementId,
    pub kind: MovementKind,
    pub evidence: EvidenceId,
    /// Signed: the change of cash.
    pub amount: Balance,
    pub cash: Decimal,
    pub totals: MovementTotals,
    pub net_income: Decimal,
    pub revision: u64,
}
