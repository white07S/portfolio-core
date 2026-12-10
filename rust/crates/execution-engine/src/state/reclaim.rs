//! Reclaiming closed orders: which may leave the partition, and making room for a new one. The
//! rule is in `docs/architecture.md`, "Reclaiming closed orders".

use clock::Timestamp;
use ids::ClientOrderId;

use super::{ExecutionState, Tracked};
use crate::output::Error;
use crate::sweep::KillMark;

impl Tracked {
    pub(super) fn touch(&mut self, at: Timestamp) {
        self.touched_at = self.touched_at.max(at);
    }
}

impl ExecutionState {
    /// Where a new order `id`, which is not held, goes. A full partition first lets go of every
    /// order that may leave, and of the executions its ledger's horizon has passed, so that no
    /// execution of an order that left is still confirmed. One pass; nothing is allocated.
    pub(super) fn room_for<E: std::error::Error>(
        &mut self,
        id: &ClientOrderId,
        now: Timestamp,
    ) -> Result<usize, Error<E>> {
        if self.orders.len() >= self.capacity {
            self.ledger.advance(now);
            let now = self.ledger.observed_at();
            let retention = self.order_retention;
            // A due order stays, so the sweep's count holds; its cursor is an id.
            self.orders.retain(|tracked| {
                !(tracked.is_resolved()
                    && tracked.kill != KillMark::Due
                    && now.since(tracked.touched_at) > retention)
            });
        }
        if self.orders.len() >= self.capacity {
            return Err(Error::OrdersFull);
        }
        Ok(self.find(id).unwrap_or_else(|at| at))
    }
}
