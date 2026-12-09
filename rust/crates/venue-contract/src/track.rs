//! Replays a venue's facts for one order through the `orders` state machine, so the suite
//! judges them by the same rules the node applies.

use std::convert::Infallible;
use std::time::Duration;

use contracts::{ClientOrderId, CommandId, OrderSide};
use orders::{Admission, Applied, Booking, ExecutionLedger, FillBook, Order, OrderEvent, PlaceOrder, Status};

use crate::{Fact, Setup, Violation};

/// Counts nothing: the suite checks fills against the order, not against a book.
struct NoBook;

impl FillBook for NoBook {
    type Error = Infallible;

    fn book(&mut self, _: Booking<'_>) -> Result<(), Infallible> {
        Ok(())
    }
}

/// One order and the commands sent for it, fed with what the venue reports.
pub(crate) struct Tracker<'a> {
    check: &'static str,
    setup: &'a Setup,
    order: Order,
    commands: Vec<CommandId>,
    ledger: ExecutionLedger,
}

impl<'a> Tracker<'a> {
    pub(crate) fn new(check: &'static str, setup: &'a Setup, place: &PlaceOrder) -> Result<Self, Violation> {
        let ledger = ExecutionLedger::new(256, Duration::from_secs(86_400))
            .map_err(|e| Violation::new(check, format!("suite bug: {e}")))?;
        Ok(Self {
            check,
            setup,
            order: Order::new(place),
            commands: vec![place.command_id],
            ledger,
        })
    }

    pub(crate) fn order(&self) -> &Order {
        &self.order
    }

    /// Records that `command` was sent, so facts naming it are expected.
    pub(crate) fn sent(&mut self, command: CommandId) {
        self.commands.push(command);
    }

    /// Applies each fact in order. Any fact that is not for this order, repeats an earlier one,
    /// or the order's lifecycle does not allow is a violation.
    pub(crate) fn absorb(&mut self, facts: Vec<Fact>) -> Result<(), Violation> {
        for fact in facts {
            match fact {
                Fact::Order {
                    client_order_id,
                    event,
                } => self.event(client_order_id, event)?,
                Fact::Execution(execution) => self.execution(execution)?,
                // Not facts of an order's life.
                Fact::Fee { .. } | Fact::Session { .. } => {}
            }
        }
        Ok(())
    }

    fn event(&mut self, client_order_id: ClientOrderId, event: OrderEvent) -> Result<(), Violation> {
        self.same_order(client_order_id)?;
        if let OrderEvent::CommandUnknown { command_id }
        | OrderEvent::CommandConfirmed { command_id }
        | OrderEvent::CommandRefused { command_id, .. } = &event
            && !self.commands.contains(command_id)
        {
            return Err(self.fail(format!("a fact names command {command_id}, which was never sent")));
        }
        // A confirmation or refusal of a command that was never unknown settles nothing, which
        // the order reports as a duplicate; that is the normal case, not a repeat.
        let settles_nothing = matches!(
            event,
            OrderEvent::CommandConfirmed { .. } | OrderEvent::CommandRefused { .. }
        );
        let applied = self.order.apply(event.clone());
        if applied == Applied::Changed || (applied == Applied::Duplicate && settles_nothing) {
            Ok(())
        } else {
            Err(self.fail(format!(
                "{event:?} is {applied:?} for an order that is {:?}",
                self.order.status()
            )))
        }
    }

    fn execution(&mut self, execution: orders::Execution) -> Result<(), Violation> {
        self.same_order(execution.client_order_id)?;
        if execution.scope != self.setup.scope || execution.instrument != self.setup.instrument {
            return Err(self.fail(format!(
                "execution {} is for another venue, account or instrument",
                execution.fill.execution_id
            )));
        }
        let id = execution.fill.execution_id;
        if let Some(limit) = self.order.limit_price() {
            let price = execution.fill.price;
            let beyond = match self.order.side() {
                OrderSide::Buy => price > limit,
                OrderSide::Sell => price < limit,
            };
            if beyond {
                return Err(self.fail(format!(
                    "execution {id} at {} breaks the order's limit {}",
                    price.to_decimal(),
                    limit.to_decimal()
                )));
            }
        }
        let at = execution.fill.executed_at;
        let new = match self.ledger.admit(execution, at) {
            Ok(Admission::New(new)) => new,
            Ok(Admission::Duplicate) => {
                return Err(self.fail(format!("execution id {id} was reported twice")));
            }
            Err(e) => return Err(self.fail(format!("execution {id}: {e}"))),
        };
        match new.apply(&mut self.order, &mut NoBook) {
            Ok(Applied::Changed) => Ok(()),
            Ok(Applied::Overfilled { excess }) => {
                Err(self.fail(format!("fills exceed the quantity by {}", excess.to_decimal())))
            }
            Ok(other) => Err(self.fail(format!("execution {id} is {other:?}"))),
            Err(e) => Err(self.fail(format!("execution {id}: {e}"))),
        }
    }

    fn same_order(&self, client_order_id: ClientOrderId) -> Result<(), Violation> {
        if client_order_id == *self.order.client_order_id() {
            Ok(())
        } else {
            Err(self.fail(format!(
                "a fact names order {client_order_id}, but only {} was placed",
                self.order.client_order_id()
            )))
        }
    }

    pub(crate) fn expect_status(&self, wanted: Status) -> Result<(), Violation> {
        if self.order.status() == wanted {
            Ok(())
        } else {
            Err(self.fail(format!(
                "the order is {:?}, expected {wanted:?}",
                self.order.status()
            )))
        }
    }

    pub(crate) fn fail(&self, detail: String) -> Violation {
        Violation::new(self.check, detail)
    }
}
