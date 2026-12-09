//! The three commands that act on an order, and what can come back from sending one.

use contracts::{ClientOrderId, CommandId, OrderSide, RejectCode};
use ids::{InstrumentId, PhaseId};
use money::{Price, Quantity};

use crate::ledger::Scope;

/// Place a new order. `limit_price` is `None` for a market order.
///
/// A venue adapter takes the account and the instrument from the place, never from its
/// configuration alone. A modify or cancel names neither: its client order id ties it to the
/// order.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlaceOrder {
    pub command_id: CommandId,
    pub client_order_id: ClientOrderId,
    /// The venue and account the order is for.
    pub scope: Scope,
    /// The instrument the order is for.
    pub instrument: InstrumentId,
    pub side: OrderSide,
    pub quantity: Quantity,
    pub limit_price: Option<Price>,
    /// The only phase and session occurrence the order is for.
    pub phase: PhaseId,
    /// Unix epoch milliseconds (UTC) after which the command must not be sent.
    pub deadline_ms: i64,
}

/// Change a working order. A `None` field stays as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ModifyOrder {
    pub command_id: CommandId,
    pub client_order_id: ClientOrderId,
    pub quantity: Option<Quantity>,
    pub limit_price: Option<Price>,
    /// The order's own phase: a modify does not move it (see [`crate::Order::check_modify_phase`]).
    pub phase: PhaseId,
    pub deadline_ms: i64,
}

/// Cancel an order.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CancelOrder {
    pub command_id: CommandId,
    pub client_order_id: ClientOrderId,
    pub deadline_ms: i64,
}

/// A modify that changes nothing is not a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a modify must change the quantity or the price")]
pub struct EmptyModify;

impl PlaceOrder {
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "one plain record; every argument has its own type but the deadline"
    )]
    pub fn new(
        command_id: CommandId,
        client_order_id: ClientOrderId,
        scope: Scope,
        instrument: InstrumentId,
        side: OrderSide,
        quantity: Quantity,
        limit_price: Option<Price>,
        phase: PhaseId,
        deadline_ms: i64,
    ) -> Self {
        Self {
            command_id,
            client_order_id,
            scope,
            instrument,
            side,
            quantity,
            limit_price,
            phase,
            deadline_ms,
        }
    }
}

impl ModifyOrder {
    pub fn new(
        command_id: CommandId,
        client_order_id: ClientOrderId,
        quantity: Option<Quantity>,
        limit_price: Option<Price>,
        phase: PhaseId,
        deadline_ms: i64,
    ) -> Result<Self, EmptyModify> {
        if quantity.is_none() && limit_price.is_none() {
            return Err(EmptyModify);
        }
        Ok(Self {
            command_id,
            client_order_id,
            quantity,
            limit_price,
            phase,
            deadline_ms,
        })
    }
}

impl CancelOrder {
    #[must_use]
    pub fn new(command_id: CommandId, client_order_id: ClientOrderId, deadline_ms: i64) -> Self {
        Self {
            command_id,
            client_order_id,
            deadline_ms,
        }
    }
}

/// Any command. Place, modify and cancel for one order have different command ids and the same
/// client order id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Place(PlaceOrder),
    Modify(ModifyOrder),
    Cancel(CancelOrder),
}

impl Command {
    #[must_use]
    pub fn command_id(&self) -> &CommandId {
        match self {
            Self::Place(c) => &c.command_id,
            Self::Modify(c) => &c.command_id,
            Self::Cancel(c) => &c.command_id,
        }
    }

    #[must_use]
    pub fn client_order_id(&self) -> &ClientOrderId {
        match self {
            Self::Place(c) => &c.client_order_id,
            Self::Modify(c) => &c.client_order_id,
            Self::Cancel(c) => &c.client_order_id,
        }
    }

    #[must_use]
    pub fn deadline_ms(&self) -> i64 {
        match self {
            Self::Place(c) => c.deadline_ms,
            Self::Modify(c) => c.deadline_ms,
            Self::Cancel(c) => c.deadline_ms,
        }
    }

    /// Whether the deadline has passed at `now_ms` (the same epoch). The caller supplies the
    /// time; this crate reads no clock. A command is sent only while this is `false`.
    #[must_use]
    pub fn is_expired(&self, now_ms: i64) -> bool {
        now_ms >= self.deadline_ms()
    }
}

/// What sending a command came to. The three cases need three different reactions, so they are
/// three variants and not a `bool`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandOutcome {
    /// The venue took the command. A place or modify may still be refused later by an
    /// `Rejected` event; the outcome says only that the command arrived and was understood.
    Success,
    /// The venue definitively said no; sending the same command again changes nothing.
    /// For a place, the order is `Rejected`; for a modify or cancel, the order is as it was.
    Refused { code: RejectCode },
    /// Nothing is known: a timeout, a lost connection. The command may or may not have taken
    /// effect. Do not treat it as failure and do not send a new command: ask the venue about
    /// the order, or send the same command again under the same command id.
    Unknown,
}
