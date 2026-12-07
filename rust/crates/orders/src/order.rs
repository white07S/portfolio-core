//! One order's state and the single function that changes it.

use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use money::{Price, Quantity, Size};

use crate::command::PlaceOrder;

/// Where an order is in its life. `Cancelled` and `Filled` are not final in the sense that
/// matters: a fill that was already on its way still applies after a cancel (see
/// [`Order::apply`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Placed, not yet acknowledged.
    PendingNew,
    Working,
    PartiallyFilled,
    Filled,
    Cancelled,
    Rejected,
}

/// One execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fill {
    pub execution_id: ExecutionId,
    pub quantity: Quantity,
    pub price: Price,
}

/// A fact reported about an order. The order it concerns is the one it is applied to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrderEvent {
    Acknowledged,
    Rejected {
        reason: String,
    },
    Filled(Fill),
    Cancelled,
    /// The order now has this total quantity and price.
    Modified {
        quantity: Quantity,
        limit_price: Option<Price>,
    },
    /// A modify or cancel was sent and its outcome is unknown (`CommandOutcome::Unknown`).
    CommandUnknown {
        command_id: CommandId,
    },
    /// A modify or cancel was confirmed by the venue. It settles only that command; the
    /// caller correlates it with the `Modified` or `Cancelled` event it came with.
    CommandConfirmed {
        command_id: CommandId,
    },
    /// A modify or cancel was definitively refused; the order is as it was.
    CommandRefused {
        command_id: CommandId,
        reason: String,
    },
}

impl OrderEvent {
    fn name(&self) -> &'static str {
        match self {
            Self::Acknowledged => "acknowledged",
            Self::Rejected { .. } => "rejected",
            Self::Filled(_) => "filled",
            Self::Cancelled => "cancelled",
            Self::Modified { .. } => "modified",
            Self::CommandUnknown { .. } => "command_unknown",
            Self::CommandConfirmed { .. } => "command_confirmed",
            Self::CommandRefused { .. } => "command_refused",
        }
    }
}

/// What [`Order::apply`] did with an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    /// The order changed.
    Changed,
    /// The order changed and now holds more than it was for: `excess` is the surplus. The
    /// fill is recorded in full; nothing is clamped.
    Overfilled { excess: Size },
    /// Already known (the same execution or command again, a repeated acknowledgement or
    /// cancel, an acknowledgement that arrives after the fills). The order did not change.
    Duplicate,
    /// Contradicts the order's state. The order did not change; the event is kept in
    /// [`Order::invalid`] for reconciliation.
    Invalid(InvalidReason),
}

/// Why an event cannot apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidReason {
    #[error("`{event}` cannot apply to an order that is {status:?}")]
    NotAllowedInStatus { status: Status, event: &'static str },
    #[error("the filled quantity overflows")]
    Overflow,
}

/// An event that could not apply, with why. Kept so that reconciliation can decide what it
/// means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    pub event: OrderEvent,
    pub reason: InvalidReason,
}

/// One order. Built from its place command; changed only by [`Order::apply`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Order {
    client_order_id: ClientOrderId,
    side: OrderSide,
    quantity: Quantity,
    limit_price: Option<Price>,
    status: Status,
    filled: Size,
    fills: Vec<Fill>,
    unresolved: Vec<CommandId>,
    invalid: Vec<Rejection>,
}

impl Order {
    #[must_use]
    pub fn new(place: &PlaceOrder) -> Self {
        Self {
            client_order_id: place.client_order_id.clone(),
            side: place.side,
            quantity: place.quantity,
            limit_price: place.limit_price,
            status: Status::PendingNew,
            filled: Size::ZERO,
            fills: Vec::new(),
            unresolved: Vec::new(),
            invalid: Vec::new(),
        }
    }

    #[must_use]
    pub fn client_order_id(&self) -> &ClientOrderId {
        &self.client_order_id
    }
    #[must_use]
    pub fn side(&self) -> OrderSide {
        self.side
    }
    /// The quantity the order is for now (after any modify).
    #[must_use]
    pub fn quantity(&self) -> Quantity {
        self.quantity
    }
    #[must_use]
    pub fn limit_price(&self) -> Option<Price> {
        self.limit_price
    }
    #[must_use]
    pub fn status(&self) -> Status {
        self.status
    }
    /// The sum of every applied fill, whatever the status and even above the quantity.
    #[must_use]
    pub fn filled(&self) -> Size {
        self.filled
    }
    /// Applied fills, in the order they were applied.
    #[must_use]
    pub fn fills(&self) -> &[Fill] {
        &self.fills
    }
    /// The surplus when more has filled than the order was for.
    #[must_use]
    pub fn overfill(&self) -> Option<Size> {
        self.filled
            .checked_sub(Size::from(self.quantity))
            .ok()
            .filter(|excess| *excess > Size::ZERO)
    }
    /// Modify and cancel commands whose outcome is unknown and not yet resolved by a
    /// `CommandConfirmed` or `CommandRefused` event for that command.
    #[must_use]
    pub fn unresolved(&self) -> &[CommandId] {
        &self.unresolved
    }
    /// Events that contradicted the state, oldest first.
    #[must_use]
    pub fn invalid(&self) -> &[Rejection] {
        &self.invalid
    }

    /// The only place `status` changes. Deterministic: the result depends on the order and the
    /// event, so replaying the same events in the same order gives an equal order.
    ///
    /// | event \ status      | PendingNew | Working | PartiallyFilled | Filled   | Cancelled | Rejected |
    /// |---------------------|------------|---------|-----------------|----------|-----------|----------|
    /// | `Acknowledged`      | Working    | dup     | dup             | dup      | dup       | invalid  |
    /// | `Rejected`          | Rejected   | invalid | invalid         | invalid  | invalid   | dup      |
    /// | `Filled` (new id)   | by amount  | by amount | by amount     | overfill | stays     | invalid  |
    /// | `Cancelled`         | Cancelled  | Cancelled | Cancelled     | invalid  | dup       | invalid  |
    /// | `Modified`          | invalid    | by amount | by amount     | invalid  | invalid   | invalid  |
    ///
    /// "by amount" is `PartiallyFilled` while `filled < quantity`, else `Filled`. A `Filled`
    /// event with a known execution id is a duplicate in every status. A fill after a cancel
    /// applies (the order stays `Cancelled`). `CommandUnknown`, `CommandConfirmed` and
    /// `CommandRefused` keep the list of unresolved commands and never change the status;
    /// `Modified` and `Cancelled` do not settle any command, since they name none.
    pub fn apply(&mut self, event: OrderEvent) -> Applied {
        match self.step(&event) {
            Ok(applied) => applied,
            Err(reason) => {
                self.invalid.push(Rejection { event, reason });
                Applied::Invalid(reason)
            }
        }
    }

    fn step(&mut self, event: &OrderEvent) -> Result<Applied, InvalidReason> {
        let status = self.status;
        let bad = || InvalidReason::NotAllowedInStatus {
            status,
            event: event.name(),
        };
        match event {
            OrderEvent::Acknowledged => match status {
                Status::PendingNew => Ok(self.move_to(Status::Working)),
                Status::Working | Status::PartiallyFilled | Status::Filled | Status::Cancelled => {
                    Ok(Applied::Duplicate)
                }
                Status::Rejected => Err(bad()),
            },
            OrderEvent::Rejected { .. } => match status {
                Status::PendingNew => Ok(self.move_to(Status::Rejected)),
                Status::Rejected => Ok(Applied::Duplicate),
                Status::Working | Status::PartiallyFilled | Status::Filled | Status::Cancelled => Err(bad()),
            },
            OrderEvent::Filled(fill) => {
                if self.fills.iter().any(|f| f.execution_id == fill.execution_id) {
                    return Ok(Applied::Duplicate);
                }
                if status == Status::Rejected {
                    return Err(bad());
                }
                self.filled = self
                    .filled
                    .checked_add(Size::from(fill.quantity))
                    .map_err(|_| InvalidReason::Overflow)?;
                self.fills.push(fill.clone());
                if status != Status::Cancelled {
                    self.status = self.status_by_amount();
                }
                Ok(match self.overfill() {
                    Some(excess) => Applied::Overfilled { excess },
                    None => Applied::Changed,
                })
            }
            OrderEvent::Cancelled => match status {
                Status::PendingNew | Status::Working | Status::PartiallyFilled => {
                    Ok(self.move_to(Status::Cancelled))
                }
                Status::Cancelled => Ok(Applied::Duplicate),
                Status::Filled | Status::Rejected => Err(bad()),
            },
            OrderEvent::Modified {
                quantity,
                limit_price,
            } => match status {
                Status::Working | Status::PartiallyFilled => {
                    if (*quantity, *limit_price) == (self.quantity, self.limit_price) {
                        return Ok(Applied::Duplicate);
                    }
                    self.quantity = *quantity;
                    self.limit_price = *limit_price;
                    self.status = self.status_by_amount();
                    Ok(Applied::Changed)
                }
                Status::PendingNew | Status::Filled | Status::Cancelled | Status::Rejected => Err(bad()),
            },
            OrderEvent::CommandUnknown { command_id } => {
                if self.unresolved.contains(command_id) {
                    return Ok(Applied::Duplicate);
                }
                self.unresolved.push(command_id.clone());
                Ok(Applied::Changed)
            }
            OrderEvent::CommandConfirmed { command_id } | OrderEvent::CommandRefused { command_id, .. } => {
                match self.unresolved.iter().position(|c| c == command_id) {
                    Some(at) => {
                        self.unresolved.remove(at);
                        Ok(Applied::Changed)
                    }
                    None => Ok(Applied::Duplicate),
                }
            }
        }
    }

    fn move_to(&mut self, status: Status) -> Applied {
        self.status = status;
        Applied::Changed
    }

    fn status_by_amount(&self) -> Status {
        if self.filled >= Size::from(self.quantity) {
            Status::Filled
        } else if self.filled == Size::ZERO {
            Status::Working
        } else {
            Status::PartiallyFilled
        }
    }
}

/// The order after `events`, applied in order to a new order for `place`. The same input always
/// gives an equal order, which is how a restart rebuilds state from a log.
#[must_use]
pub fn replay(place: &PlaceOrder, events: impl IntoIterator<Item = OrderEvent>) -> Order {
    let mut order = Order::new(place);
    for event in events {
        order.apply(event);
    }
    order
}
