//! The one command value execution puts on an output.

use controls_engine::ClearedOrder;
use ids::{ClientOrderId, CommandId};
use orders::{CancelOrder, PlaceOrder};
use strategy_engine::Proposal;

/// What a [`Command`] says, as the plain values of `orders`. A modify is not staged yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Values {
    Place(PlaceOrder),
    Cancel(CancelOrder),
}

/// A staged order command. Only [`crate::ExecutionState`] makes one: a place from a
/// [`ClearedOrder`], which it keeps, and a cancel for an order the partition holds. It is moved,
/// never copied.
///
/// A place takes its venue, account, instrument, side, quantity, limit and phase from the proof
/// and from nowhere else. [`Self::values`] reads them as plain values, for the record and
/// for the port; those values are not a `Command` and nothing turns them back into one.
///
/// ```compile_fail,E0423
/// fn forge(cancel: orders::CancelOrder) -> execution_engine::Command {
///     execution_engine::Command(cancel)
/// }
/// ```
///
/// ```compile_fail,E0599
/// fn twice(command: &execution_engine::Command) -> execution_engine::Command {
///     command.clone()
/// }
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct Command(pub(crate) Kind);

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Place {
        command_id: CommandId,
        /// Unix epoch milliseconds.
        deadline_ms: i64,
        clearance: ClearedOrder,
    },
    Cancel(CancelOrder),
}

impl Command {
    #[must_use]
    pub fn command_id(&self) -> CommandId {
        match &self.0 {
            Kind::Place { command_id, .. } => *command_id,
            Kind::Cancel(cancel) => cancel.command_id,
        }
    }

    #[must_use]
    pub fn client_order_id(&self) -> ClientOrderId {
        match &self.0 {
            Kind::Place { clearance, .. } => clearance.proposal().client_order_id,
            Kind::Cancel(cancel) => cancel.client_order_id,
        }
    }

    /// Whether it cancels, which adds no exposure.
    #[must_use]
    pub fn is_cancel(&self) -> bool {
        matches!(self.0, Kind::Cancel(_))
    }

    /// The proof behind a place, for controls' check before the command leaves the turn.
    #[must_use]
    pub fn clearance(&self) -> Option<&ClearedOrder> {
        match &self.0 {
            Kind::Place { clearance, .. } => Some(clearance),
            Kind::Cancel(_) => None,
        }
    }

    /// The command's values.
    #[must_use]
    pub fn values(&self) -> Values {
        match &self.0 {
            Kind::Place {
                command_id,
                deadline_ms,
                clearance,
            } => Values::Place(place(*command_id, *deadline_ms, clearance)),
            Kind::Cancel(cancel) => Values::Cancel(cancel.clone()),
        }
    }
}

pub(crate) fn place(command_id: CommandId, deadline_ms: i64, clearance: &ClearedOrder) -> PlaceOrder {
    place_of(command_id, deadline_ms, clearance.proposal())
}

/// The place command of a proposal. An order records neither its command id nor its deadline.
pub(crate) fn place_of(command_id: CommandId, deadline_ms: i64, proposal: &Proposal) -> PlaceOrder {
    PlaceOrder::new(
        command_id,
        proposal.client_order_id,
        proposal.account,
        proposal.instrument,
        proposal.side,
        proposal.quantity,
        Some(proposal.limit),
        proposal.phase,
        deadline_ms,
    )
}
