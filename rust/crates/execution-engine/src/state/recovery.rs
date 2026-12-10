//! Recovery in the partition: what sending a command came to, and the venue's answer that it has
//! not seen one.

use clock::Timestamp;
use ids::{ClientOrderId, CommandId};
use orders::{Applied, CommandOutcome, OrderEvent, Scope, Status};

use super::{ExecutionState, Tracked, report, sweep};
use crate::output::{Error, Output, Reason, Refusal};
use crate::recovery::{Query, Retry, SendState, VenueGuarantees};

impl ExecutionState {
    /// Takes what sending a staged command came to, correlated by both ids.
    ///
    /// `Success` records the delivery; the order waits for the venue's facts. `Refused` is
    /// definitive: a refused place rejects its order and a refused cancel allows a later one.
    /// `Unknown` keeps the order and its reservation, asks for a halt of the account and records
    /// a [`Query::Command`]. A result that the venue's facts have already overtaken changes
    /// nothing. An order the partition does not hold, or a command that is not of the order, is
    /// refused.
    ///
    /// # Errors
    /// [`Error`]; discard the turn.
    pub fn delivery<O: Output>(
        &mut self,
        command_id: CommandId,
        client_order_id: ClientOrderId,
        outcome: &CommandOutcome,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), Error<O::Error>> {
        let Ok(at) = self.find(&client_order_id) else {
            return report(out, unknown_order(command_id, client_order_id)).map_err(Error::Output);
        };
        let Some(tracked) = self.orders.get_mut(at) else {
            return Ok(());
        };
        if tracked.issued(command_id).is_none() && !tracked.is_unresolved(command_id) {
            let refusal = about(tracked, command_id, Reason::OrderContradiction);
            return report(out, refusal).map_err(Error::Output);
        }
        if tracked.place.is_some_and(|place| place.command_id == command_id) {
            place_delivery(tracked, command_id, outcome, now, out)
        } else {
            cancel_delivery(tracked, command_id, outcome, now, out)
        }
        .map_err(Error::Output)
    }

    /// Takes the venue's answer that, at `observed_at`, it had not seen a command, and says
    /// whether the command may be sent again. Nothing about the order changes and nothing is
    /// sent: the order stays unknown until an authoritative fact settles it. Every answer but
    /// [`Retry::Resend`] is also recorded as a refusal.
    ///
    /// # Errors
    /// [`Error`]; discard the turn.
    #[expect(
        clippy::too_many_arguments,
        reason = "the venue's answer, the time, its guarantees and the output"
    )]
    pub fn not_found<O: Output>(
        &mut self,
        scope: Scope,
        command_id: CommandId,
        client_order_id: ClientOrderId,
        observed_at: Timestamp,
        now: Timestamp,
        venue: VenueGuarantees,
        out: &mut O,
    ) -> Result<Retry, Error<O::Error>> {
        let Some(tracked) = self.order(&client_order_id) else {
            report(out, unknown_order(command_id, client_order_id)).map_err(Error::Output)?;
            return Ok(Retry::NotUnknown);
        };
        let issued = tracked.issued(command_id);
        let Some(issued) = issued.filter(|_| tracked.order.scope() == scope) else {
            let refusal = about(tracked, command_id, Reason::OrderContradiction);
            report(out, refusal).map_err(Error::Output)?;
            return Ok(Retry::NotUnknown);
        };
        let retry = Retry::decide(issued.send, issued.deadline_ms, observed_at, now, venue);
        let reason = match retry {
            Retry::Resend | Retry::NotUnknown => None,
            Retry::Expired => Some(Reason::CommandExpired),
            Retry::Unproven | Retry::EarlyObservation => Some(Reason::DeliveryUnknown),
        };
        if let Some(reason) = reason {
            out.refused(about(tracked, command_id, reason))
                .map_err(Error::Output)?;
        }
        Ok(retry)
    }
}

fn unknown_order(command_id: CommandId, client_order_id: ClientOrderId) -> Refusal {
    Refusal {
        reason: Reason::UnknownOrder,
        scope: None,
        command_id: Some(command_id),
        client_order_id: Some(client_order_id),
        execution_id: None,
    }
}

pub(super) fn about(tracked: &Tracked, command_id: CommandId, reason: Reason) -> Refusal {
    Refusal {
        reason,
        scope: Some(tracked.order.scope()),
        command_id: Some(command_id),
        client_order_id: Some(*tracked.id()),
        execution_id: None,
    }
}

/// The question about one command of an order.
pub(super) fn ask<O: Output>(out: &mut O, tracked: &Tracked, command_id: CommandId) -> Result<(), O::Error> {
    out.query(Query::Command {
        scope: tracked.order.scope(),
        command_id,
        client_order_id: *tracked.id(),
    })
}

fn place_delivery<O: Output>(
    tracked: &mut Tracked,
    command_id: CommandId,
    outcome: &CommandOutcome,
    now: Timestamp,
    out: &mut O,
) -> Result<(), O::Error> {
    let status = tracked.order.status();
    let Some(place) = tracked.place.as_mut() else {
        return Ok(());
    };
    // Nothing was sent for such an order, so no result of sending can be true.
    if matches!(status, Status::WaitingForApproval | Status::NeverSent) {
        return report(out, about(tracked, command_id, Reason::OrderContradiction));
    }
    match outcome {
        CommandOutcome::Success => {
            place.send = SendState::Delivered;
            Ok(())
        }
        CommandOutcome::Refused { code } => {
            place.send = SendState::Delivered;
            match tracked.order.apply(OrderEvent::Rejected { code: *code }) {
                Applied::Changed => {
                    out.order_changed(*tracked.id(), tracked.order.status(), tracked.order.filled())
                }
                Applied::Duplicate => Ok(()),
                Applied::Invalid(_) | Applied::Overfilled { .. } | Applied::HoldRequired => {
                    report(out, about(tracked, command_id, Reason::OrderContradiction))
                }
            }
        }
        CommandOutcome::Unknown => {
            if place.send != SendState::Staged {
                return Ok(());
            }
            place.send = SendState::Unknown { since: now };
            report(out, about(tracked, command_id, Reason::DeliveryUnknown))?;
            ask(out, tracked, command_id)
        }
    }
}

fn cancel_delivery<O: Output>(
    tracked: &mut Tracked,
    command_id: CommandId,
    outcome: &CommandOutcome,
    now: Timestamp,
    out: &mut O,
) -> Result<(), O::Error> {
    let issued = tracked.issued(command_id);
    let applied = match outcome {
        CommandOutcome::Success => {
            tracked.settle_cancel(command_id, SendState::Delivered);
            return Ok(());
        }
        CommandOutcome::Refused { code } => {
            if tracked
                .cancel
                .is_some_and(|cancel| cancel.command_id == command_id)
            {
                tracked.settle_cancel(command_id, SendState::Delivered);
                tracked.retire_cancel();
            }
            tracked.order.apply(OrderEvent::CommandRefused {
                command_id,
                code: *code,
            })
        }
        CommandOutcome::Unknown => {
            // The result, or one that overtook it, is already recorded.
            if issued.is_some_and(|cancel| cancel.send != SendState::Staged) {
                return Ok(());
            }
            tracked.order.apply(OrderEvent::CommandUnknown { command_id })
        }
    };
    let reason = match applied {
        Applied::Invalid(_) | Applied::Overfilled { .. } => {
            return report(out, about(tracked, command_id, Reason::OrderContradiction));
        }
        _ if *outcome != CommandOutcome::Unknown => return sweep::incomplete(tracked, command_id, out),
        Applied::Duplicate => return Ok(()),
        Applied::Changed => Reason::DeliveryUnknown,
        Applied::HoldRequired => Reason::UnresolvedCommands,
    };
    tracked.settle_cancel(command_id, SendState::Unknown { since: now });
    report(out, about(tracked, command_id, reason))?;
    sweep::incomplete(tracked, command_id, out)?;
    ask(out, tracked, command_id)
}
