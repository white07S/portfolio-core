//! What the engine emits, how it books and how it fails.

use ids::{ClientOrderId, CommandId, ExecutionId};
use money::Size;
use orders::{Applied, FillRefused, NewExecution, Order, Scope, Status};

use crate::command::Command;
use crate::recovery::{Query, ReportResult};
use crate::sweep::SweepProgress;

/// Why execution refused something, or what it found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reason {
    /// A request or a venue fact that the order's state does not allow.
    OrderContradiction,
    /// No order of the partition, or none of the requester's, has this client order id.
    UnknownOrder,
    /// A client order id or an execution id used again for something else.
    DuplicateConflict,
    ExecutionTooOld,
    /// The command's deadline had passed when it was to be staged.
    CommandExpired,
    /// A command's outcome is unknown: it may or may not have taken effect.
    DeliveryUnknown,
    /// More has filled than the order was for. The fill is booked in full.
    Overfill,
    /// The order holds as many commands of unknown outcome as it can.
    UnresolvedCommands,
    /// A killed order may still be open: its cancel was refused, never left or has no known
    /// outcome.
    CancelIncomplete,
}

/// An ordinary refusal or finding, with the ids that tie it to its cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refusal {
    pub reason: Reason,
    /// The venue account concerned; `None` when no order says which, as for a cancel of an
    /// unknown order.
    pub scope: Option<Scope>,
    pub command_id: Option<CommandId>,
    pub client_order_id: Option<ClientOrderId>,
    pub execution_id: Option<ExecutionId>,
}

/// What the engine emits. The composition implements it over its own bus.
pub trait Output {
    type Error: std::error::Error;

    /// Stage a command. Nothing has been sent.
    fn command(&mut self, command: Command) -> Result<(), Self::Error>;
    fn order_changed(
        &mut self,
        client_order_id: ClientOrderId,
        status: Status,
        filled: Size,
    ) -> Result<(), Self::Error>;
    fn refused(&mut self, refusal: Refusal) -> Result<(), Self::Error>;
    /// Record a read-only question for the venue. Nothing has been asked yet.
    fn query(&mut self, query: Query) -> Result<(), Self::Error>;
    /// The comparison of an ended report has more to do: call
    /// [`ExecutionState::report_continue`](crate::ExecutionState::report_continue) in a later
    /// turn.
    fn report_pending(&mut self, request_id: CommandId, scope: Scope) -> Result<(), Self::Error>;
    /// A report ended, or was given up.
    fn reconciled(&mut self, request_id: CommandId, result: ReportResult) -> Result<(), Self::Error>;
    /// Ask for a halt of `scope`: what the venue and this partition say no longer agree.
    fn hold(&mut self, scope: Scope, reason: Reason) -> Result<(), Self::Error>;
    /// Where a kill's sweep stands. While `progress.due` is not zero, call
    /// [`ExecutionState::sweep`](crate::ExecutionState::sweep) in a later turn.
    fn sweep(&mut self, progress: SweepProgress) -> Result<(), Self::Error>;
}

/// The books, for one fill. An implementation applies `new` with
/// [`NewExecution::apply`] and nothing else.
pub trait Book {
    type Error: std::error::Error;

    /// # Errors
    /// As [`NewExecution::apply`]; nothing changed.
    fn book(self, new: NewExecution<'_>, order: &mut Order) -> Result<Applied, FillRefused<Self::Error>>;
}

/// A failure that abandons the turn. Ordinary refusals are not errors; see [`Output::refused`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error<E: std::error::Error> {
    #[error("the order table is full")]
    OrdersFull,
    #[error("no further command id can be made")]
    CommandIdsExhausted,
    #[error("the output refused a value: {0}")]
    Output(E),
}

/// A fill that abandons the turn.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FillError<B: std::error::Error, E: std::error::Error> {
    #[error("the execution ledger is full")]
    LedgerFull,
    #[error("the books refused the fill: {0}")]
    Book(B),
    #[error("the output refused a value: {0}")]
    Output(E),
}
