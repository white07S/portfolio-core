//! The read-only confirmation that an execution belongs to an order the partition holds, for
//! accounting that arrives after the ledger has dropped the execution.

use ids::{ClientOrderId, ExecutionId};
use orders::{Execution, Scope};

use crate::ExecutionState;

/// An execution, its order and its scope, as [`ExecutionState::association`] confirmed them.
/// Only that method makes one:
///
/// ```compile_fail,E0451
/// fn forge(scope: orders::Scope, execution: ids::ExecutionId, order: ids::ClientOrderId)
///     -> execution_engine::Association
/// {
///     execution_engine::Association { scope, execution, order }
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Association {
    scope: Scope,
    execution: ExecutionId,
    order: ClientOrderId,
}

impl Association {
    #[must_use]
    pub fn scope(&self) -> Scope {
        self.scope
    }

    #[must_use]
    pub fn execution(&self) -> ExecutionId {
        self.execution
    }

    #[must_use]
    pub fn order(&self) -> ClientOrderId {
        self.order
    }
}

impl ExecutionState {
    /// Confirm the association of `booked`, a retained record of an execution that was booked,
    /// such as the one in your journal. Give it only such a record: past its retention horizon
    /// the ledger cannot tell a booked execution from one that never was.
    ///
    /// `None` if the partition holds no order of that id with the same scope, instrument and
    /// side that has filled at least that quantity; if the ledger holds the execution with
    /// other contents; or if the ledger does not hold it although its horizon has not passed
    /// it, which means it was never recorded. Nothing changes: no fill is applied and no
    /// duplicate protection is reset.
    #[must_use]
    pub fn association(&self, booked: &Execution) -> Option<Association> {
        let order = self.order(&booked.client_order_id)?.order();
        let matches = order.scope() == booked.scope
            && order.instrument() == booked.instrument
            && order.side() == booked.side
            && order.filled().to_decimal() >= booked.fill.quantity.to_decimal();
        let recorded = match self.ledger().get(&booked.scope, &booked.fill.execution_id) {
            Some(held) => held == booked,
            None => self.ledger().is_too_old(booked.fill.executed_at),
        };
        (matches && recorded).then_some(Association {
            scope: booked.scope,
            execution: booked.fill.execution_id,
            order: booked.client_order_id,
        })
    }
}
