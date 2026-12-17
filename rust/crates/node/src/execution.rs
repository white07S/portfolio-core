//! The node's mapping of the execution engine: its output over the execution emitter, the books
//! its fills go to, the record of its commands and the saved form of its partition.

use bus::QueueFull;
use clock::Timestamp;
use contracts::{OrderSide, RejectCode};
use execution_engine::{
    Book, Clearance, Command, Comparison, Error, ExecutionState, FillError, Issued, KillMark,
    MAX_REPORT_AGREEMENTS, Output, PendingReport, Query, Reason as Found, Refusal, ReportAgreement,
    ReportOrder, ReportResult, ReportRow, SavedOrder, SendState, Values,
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

use crate::wire::{ExecutionDef, StatusDef, account, notional, optional_price, phase, quantity, size};
use crate::{
    Books, Chain, Code, Correlation, ExecutionEmitter, OrderChange, Persist, Reason, ReconciliationResult,
    ReconciliationRow, Restriction, Scope, StateRefused, TurnError, booking_code,
};

/// The row execution compares of a report row; `None` for a position or cash row, which it only
/// counts. Give either to [`ExecutionState::report_row`].
#[must_use]
pub fn report_row(row: &ReconciliationRow) -> Option<ReportRow> {
    match row {
        // Execution refuses a listed order or execution it does not know. An unattributed one
        // it only counts and does not look up: the books judge it, by the ledger and their
        // classifications.
        ReconciliationRow::LeftOut(_)
        | ReconciliationRow::LeftOutTraded
        | ReconciliationRow::Position(_)
        | ReconciliationRow::Cash(_)
        | ReconciliationRow::UnattributedExecution { .. } => None,
        ReconciliationRow::Order {
            client_order_id,
            venue_order_id: _,
            quantity,
            filled,
            phase,
        } => Some(ReportRow::Order(ReportOrder {
            client_order_id: *client_order_id,
            quantity: *quantity,
            filled: *filled,
            phase: *phase,
        })),
        ReconciliationRow::Execution(execution) => Some(ReportRow::Execution(execution.clone())),
    }
}

/// The code of what execution refused or found.
const fn code(reason: Found) -> Code {
    match reason {
        Found::OrderContradiction => Code::OrderContradiction,
        Found::UnknownOrder => Code::UnknownOrder,
        Found::DuplicateConflict => Code::DuplicateConflict,
        Found::ExecutionTooOld => Code::ExecutionTooOld,
        Found::CommandExpired => Code::CommandExpired,
        Found::Overfill => Code::Overfill,
        Found::UnresolvedCommands | Found::DeliveryUnknown => Code::DeliveryUnknown,
        Found::CancelIncomplete => Code::CancelIncomplete,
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

    fn query(&mut self, query: Query) -> Result<(), QueueFull> {
        ExecutionEmitter::query(self, query)
    }

    fn report_pending(&mut self, request_id: CommandId, scope: orders::Scope) -> Result<(), QueueFull> {
        ExecutionEmitter::report_pending(self, request_id, scope)
    }

    fn reconciled(&mut self, request_id: CommandId, result: ReportResult) -> Result<(), QueueFull> {
        let result = match result {
            ReportResult::Agreed => ReconciliationResult::Agreed,
            ReportResult::Differs => ReconciliationResult::Differs,
            ReportResult::Incomplete => ReconciliationResult::Incomplete,
        };
        ExecutionEmitter::reconciled(self, request_id, result)
    }

    fn hold(&mut self, scope: orders::Scope, reason: Found) -> Result<(), QueueFull> {
        self.request_hold(
            Scope::Account(scope),
            Reason::Fault(code(reason)),
            Restriction::Halt,
        )
    }

    fn sweep(&mut self, due: u32) -> Result<(), QueueFull> {
        ExecutionEmitter::sweep(self, due)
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
            // `Books::apply` has marked the turn to fail.
            portfolio_engine::FillError::Fee(error) => FillRefused::Book(BookingError::Book(error)),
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

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum SavedSend {
    #[default]
    Staged,
    Delivered,
    Unknown {
        #[serde(with = "timestamp")]
        since: Timestamp,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedIssued {
    command_id: CommandId,
    deadline_ms: i64,
    /// Absent in a snapshot made before delivery was recorded.
    #[serde(default)]
    send: SavedSend,
}

impl From<Issued> for SavedIssued {
    fn from(issued: Issued) -> Self {
        Self {
            command_id: issued.command_id,
            deadline_ms: issued.deadline_ms,
            send: match issued.send {
                SendState::Staged => SavedSend::Staged,
                SendState::Delivered => SavedSend::Delivered,
                SendState::Unknown { since } => SavedSend::Unknown { since },
            },
        }
    }
}

impl SavedIssued {
    fn issued(&self) -> Issued {
        Issued {
            command_id: self.command_id,
            deadline_ms: self.deadline_ms,
            send: match self.send {
                SavedSend::Staged => SendState::Staged,
                SavedSend::Delivered => SendState::Delivered,
                SavedSend::Unknown { since } => SendState::Unknown { since },
            },
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SavedKill {
    #[default]
    None,
    Due,
    Requested,
}

impl SavedKill {
    const fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

#[expect(clippy::trivially_copy_pass_by_ref, reason = "the signature serde asks for")]
const fn is_zero(value: &u64) -> bool {
    *value == 0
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
    #[serde(with = "notional")]
    filled_notional: Notional,
    fill_count: u64,
    unresolved: [Option<CommandId>; MAX_UNRESOLVED],
    contradictions: u64,
    reject_code: Option<RejectCode>,
    strategy: u16,
    generation: u64,
    rule_version: u32,
    reference_revision: u32,
    epoch: u64,
    /// Left out while zero, and absent in a snapshot made before it was kept.
    #[serde(default, skip_serializing_if = "is_zero")]
    book_revision: u64,
    /// `null` for an order that waits for approval or closed while it did.
    place: Option<SavedIssued>,
    cancel: Option<SavedIssued>,
    /// Absent in a snapshot made before it was kept.
    #[serde(default)]
    former_cancel: Option<SavedIssued>,
    /// Left out unless a kill covered the order.
    #[serde(default, skip_serializing_if = "SavedKill::is_none")]
    kill: SavedKill,
    /// Absent in a snapshot made before it was kept; such an order is never reclaimed.
    #[serde(default = "never", with = "timestamp")]
    touched_at: Timestamp,
}

const fn never() -> Timestamp {
    Timestamp::from_unix_nanos(i64::MAX)
}

impl From<SavedOrder> for Held {
    fn from(saved: SavedOrder) -> Self {
        let SavedOrder {
            order,
            clearance,
            place,
            cancel,
            former_cancel,
            kill,
            touched_at,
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
            filled_notional: order.filled_notional,
            fill_count: order.fill_count,
            unresolved: order.unresolved,
            contradictions: order.contradictions,
            reject_code: order.reject_code,
            strategy: clearance.strategy.0,
            generation: clearance.generation,
            rule_version: clearance.rule_version,
            reference_revision: clearance.reference_revision,
            epoch: clearance.epoch,
            book_revision: clearance.book_revision,
            place: place.map(Into::into),
            cancel: cancel.map(Into::into),
            former_cancel: former_cancel.map(Into::into),
            kill: match kill {
                KillMark::None => SavedKill::None,
                KillMark::Due => SavedKill::Due,
                KillMark::Requested => SavedKill::Requested,
            },
            touched_at,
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
                filled_notional: self.filled_notional,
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
                book_revision: self.book_revision,
            },
            place: self.place.as_ref().map(SavedIssued::issued),
            cancel: self.cancel.as_ref().map(SavedIssued::issued),
            former_cancel: self.former_cancel.as_ref().map(SavedIssued::issued),
            kill: match self.kill {
                SavedKill::None => KillMark::None,
                SavedKill::Due => KillMark::Due,
                SavedKill::Requested => KillMark::Requested,
            },
            touched_at: self.touched_at,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(transparent)]
struct Remembered(#[serde(with = "ExecutionDef")] Execution);

#[derive(Debug, Serialize, Deserialize)]
#[serde(transparent)]
struct ObservedAt(#[serde(with = "timestamp")] Timestamp);

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedReport {
    request_id: CommandId,
    #[serde(with = "account")]
    scope: orders::Scope,
    received: u64,
    overflowed: bool,
    #[serde(with = "timestamp")]
    requested_at: Timestamp,
    comparison: Option<SavedComparison>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedComparison {
    complete: bool,
    #[serde(with = "timestamp")]
    cutoff: Timestamp,
    issued: u64,
    rows: usize,
    after: Option<ClientOrderId>,
    differs: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedAgreement {
    #[serde(with = "account")]
    scope: orders::Scope,
    request_id: CommandId,
    #[serde(with = "timestamp")]
    requested_at: Timestamp,
    #[serde(with = "timestamp")]
    cutoff: Timestamp,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedRow {
    client_order_id: ClientOrderId,
    #[serde(with = "quantity")]
    quantity: Quantity,
    #[serde(with = "size")]
    filled: Size,
    #[serde(with = "phase")]
    phase: PhaseId,
}

/// The execution partition as plain data: the orders in client order id order and the
/// ledger's executions, oldest first.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionSnapshot {
    issued: u64,
    orders: Vec<Held>,
    observed_at: ObservedAt,
    executions: Vec<Remembered>,
    /// Left out unless a kill's sweep has orders left after this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sweep_after: Option<ClientOrderId>,
    /// The order report being staged, with its rows.
    #[serde(default)]
    report: Option<SavedReport>,
    #[serde(default)]
    report_orders: Vec<SavedRow>,
    #[serde(default)]
    report_executions: Vec<Remembered>,
    /// The accounts whose latest report agreed.
    report_agreements: Vec<SavedAgreement>,
}

impl Persist for ExecutionState {
    type Data = ExecutionSnapshot;

    fn empty_data(&self) -> ExecutionSnapshot {
        ExecutionSnapshot {
            issued: 0,
            orders: Vec::with_capacity(self.order_capacity()),
            observed_at: ObservedAt(Timestamp::from_unix_nanos(i64::MIN)),
            executions: Vec::with_capacity(self.ledger().capacity()),
            sweep_after: None,
            report: None,
            report_orders: Vec::with_capacity(self.report_capacity()),
            report_executions: Vec::with_capacity(self.report_capacity()),
            report_agreements: Vec::with_capacity(MAX_REPORT_AGREEMENTS),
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
        data.sweep_after = self.sweep_cursor();
        data.report = self.report().map(|report| SavedReport {
            request_id: report.request_id,
            scope: report.scope,
            received: report.received,
            overflowed: report.overflowed,
            requested_at: report.requested_at,
            comparison: report.comparison.map(|cursor| SavedComparison {
                complete: cursor.complete,
                cutoff: cursor.cutoff,
                issued: cursor.issued,
                rows: cursor.rows,
                after: cursor.after,
                differs: cursor.differs,
            }),
        });
        data.report_orders.clear();
        data.report_orders
            .extend(self.report_orders().map(|row| SavedRow {
                client_order_id: row.client_order_id,
                quantity: row.quantity,
                filled: row.filled,
                phase: row.phase,
            }));
        data.report_executions.clear();
        data.report_executions.extend(
            self.report_executions()
                .map(|execution| Remembered(execution.clone())),
        );
        data.report_agreements.clear();
        data.report_agreements
            .extend(self.report_agreements().map(|held| SavedAgreement {
                scope: held.scope,
                request_id: held.request_id,
                requested_at: held.requested_at,
                cutoff: held.cutoff,
            }));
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
        .map_err(|_| StateRefused)?;
        self.restore_sweep(data.sweep_after).map_err(|_| StateRefused)?;
        let report = data.report.as_ref().map(|report| PendingReport {
            request_id: report.request_id,
            scope: report.scope,
            received: report.received,
            overflowed: report.overflowed,
            requested_at: report.requested_at,
            comparison: report.comparison.as_ref().map(|cursor| Comparison {
                complete: cursor.complete,
                cutoff: cursor.cutoff,
                issued: cursor.issued,
                rows: cursor.rows,
                after: cursor.after,
                differs: cursor.differs,
            }),
        });
        let orders = data.report_orders.iter().map(|row| ReportOrder {
            client_order_id: row.client_order_id,
            quantity: row.quantity,
            filled: row.filled,
            phase: row.phase,
        });
        let executions = data
            .report_executions
            .iter()
            .map(|Remembered(execution)| execution.clone());
        self.restore_report(report, orders, executions)
            .map_err(|_| StateRefused)?;
        let agreements = data.report_agreements.iter().map(|held| ReportAgreement {
            scope: held.scope,
            request_id: held.request_id,
            requested_at: held.requested_at,
            cutoff: held.cutoff,
        });
        self.restore_agreements(agreements).map_err(|_| StateRefused)
    }
}
