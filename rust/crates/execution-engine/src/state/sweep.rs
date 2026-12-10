//! The kill switch's sweep in the partition: it marks the open orders of a killed scope and
//! requests their cancels, a bounded number a turn. The marks say which orders are left and a
//! client order id says where to go on; both are saved, so a sweep resumes after a restart.

use clock::Timestamp;
use controls_engine::SweptOrders;
use ids::{ClientOrderId, CommandId};
use orders::Status;
use risk_engine::{Owner, RiskScope};

use super::{ExecutionState, InvalidSaved, Tracked, recovery};
use crate::output::{Error, Output, Reason};
use crate::recovery::SendState;
use crate::sweep::{KillMark, SweepProgress};

impl ExecutionState {
    /// Marks every order of `scope` that may be open, for [`Self::sweep`] to cancel, and says
    /// where the sweep stands. It stages no command. Call it for the kill's committed or
    /// committing halt only; an order marked by an earlier kill is visited again, and the
    /// sweep starts again from the first order.
    ///
    /// # Errors
    /// [`Error`]; discard the turn.
    pub fn kill<O: Output>(&mut self, scope: RiskScope, out: &mut O) -> Result<(), Error<O::Error>> {
        for tracked in &mut self.orders {
            if in_scope(tracked, scope) && !tracked.is_resolved() {
                tracked.kill = KillMark::Due;
            }
        }
        self.sweep_after = None;
        out.sweep(self.sweep_progress()).map_err(Error::Output)
    }

    /// Visits up to `execution.capacity.sweep_step` marked orders, in client order id order from
    /// [`Self::sweep_cursor`] on, and says where the sweep stands.
    ///
    /// Each gets what [`Self::cancel`] does for the node: a cancel under a new stable command id,
    /// none while one is outstanding, and a waiting order closes as `NeverSent`. A place of
    /// unknown outcome is asked about again. A cancel of unknown outcome is reported as
    /// [`Reason::CancelIncomplete`] and asked about again, never replaced. One turn emits at most
    /// `sweep_step` times three values, and the progress.
    ///
    /// # Errors
    /// [`Error`]; discard the turn.
    pub fn sweep<O: Output>(&mut self, now: Timestamp, out: &mut O) -> Result<(), Error<O::Error>> {
        let mut visited = 0_usize;
        let mut last = None;
        for at in self.after(self.sweep_after)..self.orders.len() {
            if visited >= self.sweep_step {
                break;
            }
            let Some(tracked) = self.orders.get_mut(at).filter(|held| held.kill == KillMark::Due) else {
                continue;
            };
            tracked.kill = KillMark::Requested;
            last = Some(*tracked.id());
            if tracked.is_resolved() {
                continue;
            }
            visited = visited.saturating_add(1);
            let id = *tracked.id();
            // A closed order that still holds an unknown command has nothing left to cancel.
            let open = matches!(
                tracked.order.status(),
                Status::WaitingForApproval | Status::PendingNew | Status::Working | Status::PartiallyFilled
            );
            if open {
                self.cancel(id, None, now, out)?;
            }
            if let Some(tracked) = self.orders.get(at) {
                follow_up(tracked, out).map_err(Error::Output)?;
            }
        }
        let progress = self.sweep_progress();
        self.sweep_after = last.filter(|_| progress.due > 0);
        out.sweep(progress).map_err(Error::Output)
    }

    /// The client order id after which [`Self::sweep`] goes on; `None` when it starts from the
    /// first order. Save it with the orders.
    #[must_use]
    pub fn sweep_cursor(&self) -> Option<ClientOrderId> {
        self.sweep_after
    }

    /// Restores a saved [`Self::sweep_cursor`]. Call it after [`Self::restore`].
    ///
    /// # Errors
    /// [`InvalidSaved`] if an order whose cancel is due lies at or before the cursor; discard
    /// the partition.
    pub fn restore_sweep(&mut self, cursor: Option<ClientOrderId>) -> Result<(), InvalidSaved> {
        let passed = self
            .orders
            .iter()
            .take(self.after(cursor))
            .any(|tracked| tracked.kill == KillMark::Due);
        if passed {
            return Err(InvalidSaved);
        }
        self.sweep_after = cursor;
        Ok(())
    }

    /// The position of the first order after `cursor`.
    fn after(&self, cursor: Option<ClientOrderId>) -> usize {
        cursor.map_or(0, |id| match self.find(&id) {
            Ok(at) => at.saturating_add(1),
            Err(at) => at,
        })
    }

    /// Where the sweep stands. After a restart, call [`Self::sweep`] while `due` is not zero.
    #[must_use]
    pub fn sweep_progress(&self) -> SweepProgress {
        let mut progress = SweepProgress::default();
        for tracked in &self.orders {
            if tracked.kill != KillMark::None && !tracked.is_resolved() {
                progress.unresolved = progress.unresolved.saturating_add(1);
                if tracked.kill == KillMark::Due {
                    progress.due = progress.due.saturating_add(1);
                }
            }
        }
        progress
    }
}

/// Every order of the scope counts, marked or not.
impl SweptOrders for ExecutionState {
    fn resolved(&self, scope: RiskScope) -> bool {
        self.orders
            .iter()
            .all(|tracked| !in_scope(tracked, scope) || tracked.is_resolved())
    }
}

fn in_scope(tracked: &Tracked, scope: RiskScope) -> bool {
    Owner {
        account: tracked.order.scope(),
        strategy: tracked.clearance.strategy,
        instrument: tracked.order.instrument(),
    }
    .is_in(scope)
}

/// What is still unknown about a swept order is evidence, and is asked about again.
fn follow_up<O: Output>(tracked: &Tracked, out: &mut O) -> Result<(), O::Error> {
    if let Some(place) = tracked.place.filter(|place| {
        tracked.order.status() == Status::PendingNew && matches!(place.send, SendState::Unknown { .. })
    }) {
        recovery::ask(out, tracked, place.command_id)?;
    }
    let unknown = [tracked.cancel, tracked.former_cancel]
        .into_iter()
        .flatten()
        .find(|cancel| tracked.is_unresolved(cancel.command_id));
    if let Some(cancel) = unknown {
        incomplete(tracked, cancel.command_id, out)?;
        recovery::ask(out, tracked, cancel.command_id)?;
    }
    Ok(())
}

/// The evidence that a killed order may still be open although a cancel was requested.
pub(super) fn incomplete<O: Output>(
    tracked: &Tracked,
    command_id: CommandId,
    out: &mut O,
) -> Result<(), O::Error> {
    if tracked.kill == KillMark::None || tracked.is_resolved() {
        return Ok(());
    }
    out.refused(recovery::about(tracked, command_id, Reason::CancelIncomplete))
}
