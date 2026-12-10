//! The node's mapping of the execution engine: its output over the execution emitter, the books
//! its fills go to, the record of its commands and the saved form of its partition.

use bus::QueueFull;
use clock::Timestamp;
use contracts::{OrderSide, RejectCode};
use execution_engine::{
    Book, Clearance, Command, Error, ExecutionState, FillError, Issued, Output, Reason as Found, Refusal,
    SavedOrder, Values,
};
use ids::{ClientOrderId, CommandId, InstrumentId, PhaseId, StrategyTag};
use journal::wire::timestamp;
use money::{Notional, Price, Quantity, Size};
use orders::{
    Applied, CancelOrder, Execution, FillRefused, MAX_UNRESOLVED, NewExecution, Order, OrderRecord,
    PlaceOrder, Status,
};
use portfolio_engine::{BookingError, PortfolioState};
use serde::{Deserialize, Serialize};

use crate::wire::{ExecutionDef, StatusDef, account, optional_price, phase, quantity, size};
use crate::{
    Books, Chain, Code, Correlation, ExecutionEmitter, OrderChange, Persist, Reason, Restriction, Scope,
    StateRefused, TurnError, booking_code,
};

/// The code of what execution refused or found.
const fn code(reason: Found) -> Code {
    match reason {
        Found::OrderContradiction => Code::OrderContradiction,
        Found::UnknownOrder => Code::UnknownOrder,
        Found::DuplicateConflict => Code::DuplicateConflict,
        Found::ExecutionTooOld => Code::ExecutionTooOld,
        Found::CommandExpired => Code::CommandExpired,
        Found::Overfill => Code::Overfill,
        Found::UnresolvedCommands => Code::DeliveryUnknown,
    }
}

/// The code a turn fails with when execution cannot take an order or a cancel.
#[must_use]
pub fn execution_code(error: &Error<QueueFull>) -> Code {
    match error {
        Error::OrdersFull | Error::CommandIdsExhausted | Error::Output(QueueFull { .. }) => {
            Code::CapacityReached
        }
    }
}

/// The code a turn fails with when a fill cannot be booked.
#[must_use]
pub fn fill_code(error: &FillError<BookingError, QueueFull>) -> Code {
    match error {
        FillError::LedgerFull | FillError::Output(QueueFull { .. }) => Code::CapacityReached,
        FillError::Book(refused) => booking_code(refused),
    }
}

/// A command goes on the bus as the chain's own command type, which you convert from the
/// engine's. A refusal is a fact, and a halt it asks for is of the venue account.
impl<C: Chain> Output for ExecutionEmitter<'_, C>
where
    C::Command: From<Command>,
{
    type Error = QueueFull;

    fn command(&mut self, command: Command) -> Result<(), QueueFull> {
        ExecutionEmitter::command(self, command.into())
    }

    fn order_changed(
        &mut self,
        client_order_id: ClientOrderId,
        status: Status,
        filled: Size,
    ) -> Result<(), QueueFull> {
        ExecutionEmitter::order_changed(
            self,
            OrderChange {
                client_order_id,
                status,
                filled,
            },
        )
    }

    fn refused(&mut self, refusal: Refusal) -> Result<(), QueueFull> {
        self.rejected(TurnError {
            code: code(refusal.reason),
            scope: refusal.scope.map_or(Scope::Node, Scope::Account),
            correlation: Correlation {
                command_id: refusal.command_id,
                client_order_id: refusal.client_order_id,
                execution_id: refusal.execution_id,
            },
        })
    }

    fn hold(&mut self, scope: orders::Scope, reason: Found) -> Result<(), QueueFull> {
        self.request_hold(
            Scope::Account(scope),
            Reason::Fault(code(reason)),
            Restriction::Halt,
        )
    }
}

/// Pass [`crate::Engines::fill`]'s books to [`ExecutionState::fill`].
impl Book for Books<'_, PortfolioState> {
    type Error = BookingError;

    fn book(self, new: NewExecution<'_>, order: &mut Order) -> Result<Applied, FillRefused<BookingError>> {
        self.apply(new, order).map_err(|error| match error {
            portfolio_engine::FillError::Refused(refused) => refused,
            // The node's own output never refuses.
            portfolio_engine::FillError::Output(never) => match never {},
        })
    }
}

/// The record of an execution command: what [`crate::Durable::command_data`] gives, and what an
/// orders port takes after the commit. Reading one back makes no [`Command`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum CommandData {
    Place {
        command_id: CommandId,
        client_order_id: ClientOrderId,
        #[serde(with = "account")]
        scope: orders::Scope,
        instrument: InstrumentId,
        side: OrderSide,
        #[serde(with = "quantity")]
        quantity: Quantity,
        #[serde(with = "optional_price")]
        limit_price: Option<Price>,
        #[serde(with = "phase")]
        phase: PhaseId,
        deadline_ms: i64,
    },
    Cancel {
        command_id: CommandId,
        client_order_id: ClientOrderId,
        deadline_ms: i64,
    },
}

impl From<&Command> for CommandData {
    fn from(command: &Command) -> Self {
        match command.values() {
            Values::Place(place) => Self::Place {
                command_id: place.command_id,
                client_order_id: place.client_order_id,
                scope: place.scope,
                instrument: place.instrument,
                side: place.side,
                quantity: place.quantity,
                limit_price: place.limit_price,
                phase: place.phase,
                deadline_ms: place.deadline_ms,
            },
            Values::Cancel(cancel) => Self::Cancel {
                command_id: cancel.command_id,
                client_order_id: cancel.client_order_id,
                deadline_ms: cancel.deadline_ms,
            },
        }
    }
}

impl From<CommandData> for orders::Command {
    fn from(data: CommandData) -> Self {
        match data {
            CommandData::Place {
                command_id,
                client_order_id,
                scope,
                instrument,
                side,
                quantity,
                limit_price,
                phase,
                deadline_ms,
            } => Self::Place(PlaceOrder::new(
                command_id,
                client_order_id,
                scope,
                instrument,
                side,
                quantity,
                limit_price,
                phase,
                deadline_ms,
            )),
            CommandData::Cancel {
                command_id,
                client_order_id,
                deadline_ms,
            } => Self::Cancel(CancelOrder::new(command_id, client_order_id, deadline_ms)),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedIssued {
    command_id: CommandId,
    deadline_ms: i64,
}

impl From<Issued> for SavedIssued {
    fn from(issued: Issued) -> Self {
        Self {
            command_id: issued.command_id,
            deadline_ms: issued.deadline_ms,
        }
    }
}

impl SavedIssued {
    fn issued(&self) -> Issued {
        Issued {
            command_id: self.command_id,
            deadline_ms: self.deadline_ms,
        }
    }
}

/// An `i128` as text, which every JSON reader keeps exact.
mod units {
    use serde::{Deserialize, Deserializer, Serializer, de};

    pub(super) fn serialize<S: Serializer>(value: &i128, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i128, D::Error> {
        <&str>::deserialize(deserializer)?
            .parse()
            .map_err(de::Error::custom)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Held {
    client_order_id: ClientOrderId,
    #[serde(with = "account")]
    scope: orders::Scope,
    instrument: InstrumentId,
    side: OrderSide,
    #[serde(with = "quantity")]
    quantity: Quantity,
    #[serde(with = "optional_price")]
    limit_price: Option<Price>,
    #[serde(with = "phase")]
    phase: PhaseId,
    #[serde(with = "StatusDef")]
    status: Status,
    #[serde(with = "size")]
    filled: Size,
    /// [`Notional::to_units`] as text.
    #[serde(with = "units")]
    filled_notional: i128,
    fill_count: u64,
    unresolved: [Option<CommandId>; MAX_UNRESOLVED],
    contradictions: u64,
    reject_code: Option<RejectCode>,
    strategy: u16,
    generation: u64,
    rule_version: u32,
    reference_revision: u32,
    epoch: u64,
    /// `null` for an order that waits for approval or closed while it did.
    place: Option<SavedIssued>,
    cancel: Option<SavedIssued>,
}

impl From<SavedOrder> for Held {
    fn from(saved: SavedOrder) -> Self {
        let SavedOrder {
            order,
            clearance,
            place,
            cancel,
        } = saved;
        Self {
            client_order_id: order.client_order_id,
            scope: order.scope,
            instrument: order.instrument,
            side: order.side,
            quantity: order.quantity,
            limit_price: order.limit_price,
            phase: order.phase,
            status: order.status,
            filled: order.filled,
            filled_notional: order.filled_notional.to_units(),
            fill_count: order.fill_count,
            unresolved: order.unresolved,
            contradictions: order.contradictions,
            reject_code: order.reject_code,
            strategy: clearance.strategy.0,
            generation: clearance.generation,
            rule_version: clearance.rule_version,
            reference_revision: clearance.reference_revision,
            epoch: clearance.epoch,
            place: place.map(Into::into),
            cancel: cancel.map(Into::into),
        }
    }
}

impl Held {
    fn saved(&self) -> SavedOrder {
        SavedOrder {
            order: OrderRecord {
                client_order_id: self.client_order_id,
                scope: self.scope,
                instrument: self.instrument,
                side: self.side,
                quantity: self.quantity,
                limit_price: self.limit_price,
                phase: self.phase,
                status: self.status,
                filled: self.filled,
                filled_notional: Notional::from_units(self.filled_notional),
                fill_count: self.fill_count,
                unresolved: self.unresolved,
                contradictions: self.contradictions,
                reject_code: self.reject_code,
            },
            clearance: Clearance {
                strategy: StrategyTag(self.strategy),
                generation: self.generation,
                rule_version: self.rule_version,
                reference_revision: self.reference_revision,
                epoch: self.epoch,
            },
            place: self.place.as_ref().map(SavedIssued::issued),
            cancel: self.cancel.as_ref().map(SavedIssued::issued),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(transparent)]
struct Remembered(#[serde(with = "ExecutionDef")] Execution);

#[derive(Debug, Serialize, Deserialize)]
#[serde(transparent)]
struct ObservedAt(#[serde(with = "timestamp")] Timestamp);

/// The execution partition as plain data: the orders in client order id order and the
/// ledger's executions, oldest first.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionSnapshot {
    issued: u64,
    orders: Vec<Held>,
    observed_at: ObservedAt,
    executions: Vec<Remembered>,
}

impl Persist for ExecutionState {
    type Data = ExecutionSnapshot;

    fn empty_data(&self) -> ExecutionSnapshot {
        ExecutionSnapshot {
            issued: 0,
            orders: Vec::with_capacity(self.order_capacity()),
            observed_at: ObservedAt(Timestamp::from_unix_nanos(i64::MIN)),
            executions: Vec::with_capacity(self.ledger().capacity()),
        }
    }

    fn save(&self, data: &mut ExecutionSnapshot) {
        data.issued = self.issued();
        data.orders.clear();
        data.orders
            .extend(self.orders().map(|tracked| Held::from(SavedOrder::from(tracked))));
        data.observed_at = ObservedAt(self.ledger().observed_at());
        data.executions.clear();
        data.executions.extend(
            self.ledger()
                .entries()
                .map(|execution| Remembered(execution.clone())),
        );
        data.executions.sort_unstable_by_key(|Remembered(execution)| {
            (
                execution.fill.executed_at,
                execution.scope,
                execution.fill.execution_id,
            )
        });
    }

    fn restore(&mut self, data: &ExecutionSnapshot) -> Result<(), StateRefused> {
        ExecutionState::restore(
            self,
            data.issued,
            data.orders.iter().map(Held::saved),
            data.observed_at.0,
            data.executions
                .iter()
                .map(|Remembered(execution)| execution.clone()),
        )
        .map_err(|_| StateRefused)
    }
}
