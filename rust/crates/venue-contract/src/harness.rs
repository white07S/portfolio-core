//! What a venue implementation must offer for the suite to drive it.

use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide, RejectCode};
use ids::{InstrumentId, PhaseId};
use money::{Currency, Price, Quantity, Size};
use orders::{Command, CommandOutcome, Execution, OrderEvent, Scope};
use std::num::NonZeroUsize;
use std::time::Duration;

/// The venue's market for the one instrument, as the suite needs to place orders against it.
/// `bid` is below `ask`; each side shows at least one `lot`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Setup {
    pub scope: Scope,
    pub instrument: InstrumentId,
    pub currency: Currency,
    /// The phase every order of the suite is placed for; the venue must take orders in it.
    pub phase: PhaseId,
    /// Simulated time at which the venue starts.
    pub start: Timestamp,
    pub bid: Price,
    pub ask: Price,
    pub bid_size: Quantity,
    pub ask_size: Quantity,
    /// The smallest order quantity the venue accepts, and a valid step of it.
    pub lot: Quantity,
}

impl Setup {
    /// Checks that the market is usable: `bid` below `ask`, each size at least one `lot`.
    #[expect(
        clippy::too_many_arguments,
        reason = "one plain record, each field named at the call"
    )]
    pub fn new(
        scope: Scope,
        instrument: InstrumentId,
        currency: Currency,
        phase: PhaseId,
        start: Timestamp,
        (bid, bid_size): (Price, Quantity),
        (ask, ask_size): (Price, Quantity),
        lot: Quantity,
    ) -> Result<Self, InvalidSetup> {
        if bid >= ask {
            return Err(InvalidSetup::CrossedMarket);
        }
        if bid_size < lot || ask_size < lot {
            return Err(InvalidSetup::SizeBelowLot);
        }
        Ok(Self {
            scope,
            instrument,
            currency,
            phase,
            start,
            bid,
            ask,
            bid_size,
            ask_size,
            lot,
        })
    }
}

/// A market the suite cannot test against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidSetup {
    #[error("the bid must be below the ask")]
    CrossedMarket,
    #[error("each side must show at least one lot")]
    SizeBelowLot,
}

/// What a venue reports, in the order it reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Fact {
    Order {
        client_order_id: contracts::ClientOrderId,
        event: OrderEvent,
    },
    Execution(Execution),
    /// A charge for an execution, which may be reported before the execution itself.
    Fee {
        execution: ExecutionId,
    },
    /// The link to the venue dropped (`connected` false) or came back.
    Session {
        connected: bool,
    },
}

/// A fault a test asks the venue to make on the next command it is sent; see
/// [`VenueHarness::inject`]. Each is something a venue may legitimately do and the node has to
/// survive.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Fault {
    /// The command is refused outright with this code and nothing is taken.
    Reject(RejectCode),
    /// The command is answered `Unknown`; `applied` says whether it took effect.
    Unknown { applied: bool },
    /// The facts the command causes become visible this much later.
    Delay(Duration),
    /// The order's fills are cut into these sizes.
    PartialFills(Vec<Quantity>),
    /// The order's next execution is reported again, identically, this much later.
    Duplicate(Duration),
    /// The order's next execution is reported again later under the same id with other contents.
    Conflict(Duration),
    /// The order's next execution becomes visible this much after its fee.
    FeeBeforeFill(Duration),
    /// The link drops after the command and returns this much later; facts in between are lost.
    Disconnect(Duration),
    /// A cancel of a working order loses a race with a fill of the whole order.
    CancelRace,
    /// The command is answered `Unknown` and reaches the venue this much later.
    Late(Duration),
}

/// A read-only question to the venue, about the account of the [`Setup`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Query {
    /// What became of one command, under its original ids.
    Command {
        command_id: CommandId,
        client_order_id: ClientOrderId,
    },
    /// The open orders and the executions since `since`.
    Report { request_id: CommandId, since: Timestamp },
}

/// One part of the answer to a [`Query`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Answer {
    /// A [`Fact::Order`] or [`Fact::Execution`] of the command asked about, with that command's
    /// id and when the venue looked.
    Fact {
        command_id: CommandId,
        observed_at: Timestamp,
        fact: Fact,
    },
    /// At `observed_at` the venue had not seen the command.
    NotFound {
        command_id: CommandId,
        client_order_id: ClientOrderId,
        observed_at: Timestamp,
    },
    /// A report's row for an open order.
    OpenOrder {
        request_id: CommandId,
        client_order_id: ClientOrderId,
        quantity: Quantity,
        filled: Size,
        phase: PhaseId,
    },
    /// A report's row for an execution.
    Execution {
        request_id: CommandId,
        execution: Execution,
    },
    /// A report's row for a position or a cash balance, which the suite counts and does not
    /// read.
    Holding { request_id: CommandId },
    /// A report's row for an execution that is not the node's, which the suite counts and does
    /// not read.
    Unattributed { request_id: CommandId },
    /// The end of a report: how many rows it has, whether the venue asserts that it lists every
    /// open order and execution, and when the venue looked.
    End {
        request_id: CommandId,
        rows: u64,
        complete: bool,
        cutoff: Timestamp,
    },
}

/// What came of questions asked together; see [`VenueHarness::ask_together`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Burst {
    /// How many waited for room once all were asked, before any answer was taken.
    pub waiting: usize,
    /// The parts of all the answers, in the venue's order.
    pub answers: Vec<Answer>,
}

/// The venue cannot do this: a real adapter's harness answers so for every fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("this venue cannot do that")]
pub struct Unsupported;

/// How a venue answers a command it has already received under the same command id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuplicateSend {
    /// The second send is taken (`Success`) and is not a second order.
    Idempotent,
    /// The second send is definitively refused and is not a second order.
    Refused,
}

/// The guarantees one venue implementation declares. The suite tests exactly the ones claimed;
/// the node's recovery rules may rely on nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Behaviour {
    pub duplicate_send: DuplicateSend,
    /// A command the venue answers "not found" for can never take effect later.
    pub absence_is_final: bool,
}

impl Behaviour {
    #[must_use]
    pub fn new(duplicate_send: DuplicateSend) -> Self {
        Self {
            duplicate_send,
            absence_is_final: false,
        }
    }

    /// Also guarantees that "not found" proves absence.
    #[must_use]
    pub fn with_final_absence(mut self) -> Self {
        self.absence_is_final = true;
        self
    }
}

/// A venue under test. The suite starts a fresh one for every check, sends commands, moves
/// simulated time and reads back what the venue reported. An implementation for a simulator
/// runs in process; one for a real adapter talks to a test account.
pub trait VenueHarness: Sized {
    /// Starts a venue trading `setup.instrument` with the market of `setup`, at `setup.start`.
    fn start(setup: &Setup) -> Self;

    fn behaviour(&self) -> Behaviour;

    /// Sends one command. Its facts are read with [`Self::drain`].
    fn send(&mut self, command: Command) -> CommandOutcome;

    /// Moves simulated time forward to `to`; the venue does whatever becomes due.
    fn advance(&mut self, to: Timestamp);

    /// Everything the venue has reported since the last call, oldest first.
    fn drain(&mut self) -> Vec<Fact>;

    /// Arms `fault` for the next command sent. A venue that cannot do it (a real adapter, whose
    /// account cannot be made to fail) keeps this default; the fault checks are then skipped,
    /// and say so.
    fn inject(&mut self, fault: Fault) -> Result<(), Unsupported> {
        let _ = fault;
        Err(Unsupported)
    }

    /// Asks one question and returns the whole answer, in the venue's order. A venue that has no
    /// way to be asked keeps this default; the query checks are then skipped, and say so.
    fn ask(&mut self, query: Query) -> Result<Vec<Answer>, Unsupported> {
        let _ = query;
        Err(Unsupported)
    }

    /// How many questions the query port has outstanding at the venue at once. A venue that
    /// keeps this default is not checked beyond its bound.
    fn query_limit(&self) -> Option<NonZeroUsize> {
        None
    }

    /// Asks all of `queries` before the venue answers any, then takes every answer, moving time
    /// if the venue held them back.
    fn ask_together(&mut self, queries: &[Query]) -> Result<Burst, Unsupported> {
        let _ = queries;
        Err(Unsupported)
    }
}

/// A side of the book for the suite's own use.
pub(crate) fn touch(setup: &Setup, side: OrderSide) -> Price {
    match side {
        OrderSide::Buy => setup.ask,
        OrderSide::Sell => setup.bid,
    }
}

pub(crate) fn sized(setup: &Setup, side: OrderSide) -> Quantity {
    match side {
        OrderSide::Buy => setup.ask_size,
        OrderSide::Sell => setup.bid_size,
    }
}
