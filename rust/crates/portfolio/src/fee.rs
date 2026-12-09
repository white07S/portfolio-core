use clock::Timestamp;
use ids::{ClientOrderId, EvidenceId, ExecutionId, FeeId};
use money::Currency;
use orders::{ExecutionLedger, Scope};
use rust_decimal::Decimal;

use crate::{ApplyError, Balance};

/// A fee a venue charged for an execution, with its own identity. The fee never changes the
/// execution's quantity, lots or gross profit: it only debits cash and adds to the applied-fee
/// total of its currency. Several distinct fees may name one execution.
///
/// Built only by [`ExecutionFee::new`], which refuses a negative amount, so a fee cannot be
/// written out of its fields:
///
/// ```compile_fail,E0451
/// fn forge(fee: portfolio::ExecutionFee) -> portfolio::ExecutionFee {
///     portfolio::ExecutionFee { amount: fee.amount(), ..fee }
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionFee {
    scope: Scope,
    id: FeeId,
    execution: ExecutionId,
    amount: Balance,
    effective_at: Timestamp,
    evidence: EvidenceId,
}

impl ExecutionFee {
    /// `amount` is the exact, nonnegative charge. A negative one is refused with
    /// [`ApplyError::InvalidFee`]; a rebate is not a fee.
    pub fn new(
        scope: Scope,
        id: FeeId,
        execution: ExecutionId,
        amount: Balance,
        effective_at: Timestamp,
        evidence: EvidenceId,
    ) -> Result<Self, ApplyError> {
        if amount.amount().is_sign_negative() && !amount.amount().is_zero() {
            return Err(ApplyError::InvalidFee);
        }
        Ok(Self {
            scope,
            id,
            execution,
            amount,
            effective_at,
            evidence,
        })
    }

    pub fn scope(&self) -> &Scope {
        &self.scope
    }
    pub fn id(&self) -> FeeId {
        self.id
    }
    pub fn execution(&self) -> ExecutionId {
        self.execution
    }
    pub fn amount(&self) -> Balance {
        self.amount
    }
    pub fn effective_at(&self) -> Timestamp {
        self.effective_at
    }
    pub fn evidence(&self) -> EvidenceId {
        self.evidence
    }
}

/// Proof that an execution was booked in a scope, from the execution ledger's read view or from
/// retained execution evidence. It binds the execution, its order and the scope. The book keeps
/// no execution ids, so the caller supplies this; a confirmation never books a fill.
///
/// There is no conversion from an [`Execution`]: one the ledger has only admitted, or one
/// that was never applied, is not booked. [`Self::from_ledger`] asks the ledger, which records
/// an execution only once it was applied. [`Self::from_evidence`] is the caller's assertion,
/// backed by the record it names.
///
/// Built only by those two functions, so it cannot be written out of its fields:
///
/// ```compile_fail,E0451
/// fn forge(scope: orders::Scope, execution: ids::ExecutionId, order: ids::ClientOrderId)
///     -> portfolio::ExecutionConfirmation
/// {
///     portfolio::ExecutionConfirmation { scope, execution, order, evidence: None }
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionConfirmation {
    scope: Scope,
    execution: ExecutionId,
    order: ClientOrderId,
    evidence: Option<EvidenceId>,
}

impl ExecutionConfirmation {
    /// The confirmation for the execution `ledger` has recorded under `id` in `scope`, or
    /// `None` when it holds none: never applied, or dropped past its horizon.
    #[must_use]
    pub fn from_ledger(ledger: &ExecutionLedger, scope: &Scope, id: &ExecutionId) -> Option<Self> {
        let execution = ledger.get(scope, id)?;
        Some(Self {
            scope: execution.scope,
            execution: execution.fill.execution_id,
            order: execution.client_order_id,
            evidence: None,
        })
    }

    /// A confirmation the caller vouches for with retained evidence, for an execution the
    /// ledger no longer holds. `evidence` names the record that shows it was booked.
    #[must_use]
    pub fn from_evidence(
        scope: Scope,
        execution: ExecutionId,
        order: ClientOrderId,
        evidence: EvidenceId,
    ) -> Self {
        Self {
            scope,
            execution,
            order,
            evidence: Some(evidence),
        }
    }

    pub fn scope(&self) -> &Scope {
        &self.scope
    }
    pub fn execution(&self) -> ExecutionId {
        self.execution
    }
    pub fn order(&self) -> ClientOrderId {
        self.order
    }
    /// The record that backs a confirmation built by [`Self::from_evidence`].
    pub fn evidence(&self) -> Option<EvidenceId> {
        self.evidence
    }
}

/// What happened to a fee that reached [`crate::Book::admit_fee`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeeDisposition {
    /// The execution was confirmed: cash and the applied-fee total changed.
    Applied,
    /// The execution is not established. Cash and applied totals did not change; the amount is
    /// counted in [`crate::Book::waiting_amount`] until the execution is booked, or the fee
    /// becomes overdue at `deadline`.
    Waiting { deadline: Timestamp },
    /// The same fee was already admitted. Nothing changed, and no deadline restarted.
    Duplicate,
}

/// Where an admitted fee stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeeStatus {
    Applied,
    Waiting,
    /// Its grace passed with no booked execution. It stays deducted until the execution is
    /// booked.
    Overdue,
}

/// A fee waiting for its execution, as [`crate::Book::waiting_fees`] lists it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitingFee<'a> {
    pub fee: &'a ExecutionFee,
    /// When the fee was first admitted.
    pub admitted_at: Timestamp,
    /// `admitted_at` plus the grace given at admission.
    pub deadline: Timestamp,
    pub status: FeeStatus,
}

/// A waiting entry. The fee's contents are in the identity table, under `fee`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Waiting {
    pub(crate) fee: FeeId,
    pub(crate) execution: ExecutionId,
    pub(crate) admitted_at: Timestamp,
    pub(crate) deadline: Timestamp,
    pub(crate) overdue: bool,
}

/// Adds `delta` to the balance of `currency`, opening it if it is new and there is room.
/// The one place a cash or fee-total balance changes; fills and fees share it. `balances` must
/// have `limit` reserved, so that pushing a balance does not allocate.
pub(crate) fn post(
    balances: &mut Vec<Balance>,
    limit: usize,
    currency: Currency,
    delta: Decimal,
) -> Result<(), ApplyError> {
    let found = balances
        .iter()
        .position(|b| b.currency().code() == currency.code());
    match found.and_then(|i| balances.get_mut(i)) {
        Some(balance) => {
            balance.check_currency(currency)?;
            let amount = money::arithmetic::exact_add(balance.amount(), delta)?;
            *balance = Balance::new(amount, currency);
        }
        None => {
            if balances.len() >= limit {
                return Err(ApplyError::CapacityReached(crate::Capacity::Currencies));
            }
            balances.push(Balance::new(delta, currency));
        }
    }
    Ok(())
}
