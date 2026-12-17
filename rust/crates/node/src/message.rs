//! The closed input, output and bus message sets. Every value is fixed-size, with no pointers.

use controls_engine::{ApprovalStatus, ApprovalTerms};
use std::fmt::Debug;

use clock::Timestamp;
use controls_engine::{DecisionCode, EvidenceKind, RequiredRole};
use data_engine::{Admitted, Observation, QualityChange, Recovered, Rejection};
use execution_engine::Query;
use ids::PhaseId;
use ids::{ClientOrderId, CommandId, ExecutionId, InstrumentId, VenueId, VenueOrderId};
use journal::{RecordSeq, SourceKey, TurnId};
use market_data::{Bar, Quote, SourceTag, Trade};
use money::{Quantity, Size};
use orders::{CommandOutcome, Execution, OrderEvent, Status};
use portfolio::{Balance, ReportedPosition};
use portfolio_engine::{
    AccountingInput, AdoptionChange, ConversionChange, FeeChange, MovementChange, PortfolioChange, Refused,
    ReportFinding, ReportSummary,
};
use rust_decimal::Decimal;
use timers::{TimerFired, TimerId};

use crate::{Code, Correlation, Scope, TurnError};

/// The most bytes one input, output or bus envelope takes in memory.
pub const MAX_ENVELOPE_BYTES: usize = 512;
/// The largest alignment of an envelope.
pub const MAX_ENVELOPE_ALIGN: usize = 16;

/// The values the engines own and the node only carries.
///
/// Each type belongs to the crate that performs the check behind it. Give a proof private fields
/// and no public constructor, `Default` or deserializer: the node can then route it but cannot
/// build one. The values must be fixed-size, without heap data. Their size is checked at compile
/// time when a [`crate::Mailbox`] or [`OutputEnvelope`] is built; the absence of pointers is not.
pub trait Chain: 'static {
    /// What a strategy asks for.
    type Intent: Debug + 'static;
    /// An intent that passed risk. Move-only, so it is used once.
    type Passed: Debug + 'static;
    /// A passed order that controls cleared. Move-only.
    type Cleared: Debug + 'static;
    /// The execution engine's opaque order command: place, modify or cancel.
    type Command: Debug + 'static;

    /// Whether a command cancels. A cancel adds no exposure, so the final controls check is not
    /// asked about it.
    fn is_cancel(command: &Self::Command) -> bool;

    /// The id under which a refused command's disposition is published.
    fn command_id(command: &Self::Command) -> CommandId;
}

/// The engines, in the order a message is delivered to them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Engine {
    Validators,
    Data,
    Strategy,
    Risk,
    Controls,
    Execution,
    Portfolio,
    /// Not an engine: the node itself, as the source of its fault notice and fault hold. It
    /// cannot subscribe.
    Kernel,
}

pub use ids::PrincipalTag;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarketData {
    /// A record for the data engine: a value with its revision and stream metadata.
    Observation(Observation),
    /// A complete baseline that starts a later generation of its stream.
    Recovery(Observation),
    Bar(Bar),
    Quote(Quote),
    Trade(Trade),
    /// Selects a definition loaded at start-up.
    InstrumentRevision {
        instrument: InstrumentId,
        revision: u32,
    },
}

/// One row of a venue's report. A report is a sequence of rows and an end marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconciliationRow {
    /// Observations precede the other rows in the configured order for this book.
    LeftOut(portfolio::LeftOut),
    /// An execution in a contract outside the book. Never eligible for classification.
    LeftOutTraded,
    Position(ReportedPosition),
    Cash(Balance),
    Order {
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        quantity: Quantity,
        filled: Size,
        phase: PhaseId,
    },
    Execution(Execution),
    /// An execution that cannot be told as the node's, such as a trade made by hand or a
    /// conversion of currency: the venue's id and the time of the execution, nothing else. The
    /// books treat it as an execution the ledger does not know; it books nothing.
    UnattributedExecution {
        execution_id: ExecutionId,
        executed_at: Timestamp,
    },
}

/// Which kinds of a venue's report list everything the venue holds, each asserted on its own.
/// A kind that was not read, or that left a row out, is not complete.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Completeness {
    /// Every open order is listed.
    pub orders: bool,
    /// Every execution of the window asked for is listed.
    pub executions: bool,
    /// Every position is listed, so that an omitted one is zero.
    pub positions: bool,
    /// The same for cash.
    pub cash: bool,
}

impl Completeness {
    /// Every kind is listed whole.
    pub const ALL: Self = Self {
        orders: true,
        executions: true,
        positions: true,
        cash: true,
    };
}

/// What a venue, or the link to it, reports. Ids and coded reasons, never venue text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VenueFact {
    /// An acknowledgement, rejection, cancellation or change of one order.
    Order {
        scope: orders::Scope,
        client_order_id: ClientOrderId,
        event: OrderEvent,
    },
    Execution(Execution),
    ReconciliationRow {
        request_id: CommandId,
        scope: orders::Scope,
        row: ReconciliationRow,
    },
    ReconciliationEnd {
        request_id: CommandId,
        scope: orders::Scope,
        rows: u64,
        /// When the venue observed what the report says.
        cutoff: Timestamp,
        /// What the venue asserts is complete.
        complete: Completeness,
    },
    /// The answer to a question about one command: at `observed_at` the venue had not seen it.
    /// An order it has seen is reported by [`Self::Order`] facts instead.
    CommandNotFound {
        scope: orders::Scope,
        command_id: CommandId,
        client_order_id: ClientOrderId,
        observed_at: Timestamp,
    },
    SessionStatus {
        venue: VenueId,
        connected: bool,
    },
    CommandDelivery {
        command_id: CommandId,
        client_order_id: ClientOrderId,
        outcome: CommandOutcome,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorCommand {
    Halt {
        scope: Scope,
    },
    /// The kill switch: halt `scope` and cancel its open orders.
    Kill {
        scope: Scope,
    },
    Cancel {
        client_order_id: ClientOrderId,
    },
    Reconcile {
        scope: orders::Scope,
    },
    /// Release the one hold of `source` at `scope` for `reason`, as its [`HoldChange`] names
    /// it. Other holds of the same source and scope stay.
    ReleaseHold {
        source: Engine,
        scope: Scope,
        reason: Reason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperatorInput {
    pub command_id: CommandId,
    pub principal: PrincipalTag,
    /// From this time the request the command was signed in is no longer valid: controls refuses a
    /// reconcile or a release at a turn whose time is not before it. A halt, a kill and a cancel
    /// are carried out whenever they arrive.
    pub expires_at: Timestamp,
    pub command: OperatorCommand,
}

/// Why controls did not carry out an operator's command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorRefusal {
    /// The principal lacks the role for the command in its scope.
    MissingRole(RequiredRole),
    /// A reconcile or release whose expiry had passed at the turn's time.
    Expired,
    /// A reconcile or release of this id with this content and expiry was taken before and has
    /// not expired.
    Duplicate,
    /// A reconcile or release of this id with another content or expiry was taken before and has
    /// not expired.
    Conflict,
    /// A reconcile or release whose expiry lies further ahead than the longest lifetime allowed.
    LifetimeTooLong,
    /// The memory of taken commands is full.
    CapacityReached,
}

/// A decision authenticated at the port. Controls judges its validity against current state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Approval {
    pub request_id: CommandId,
    pub approved: bool,
    pub scope: Scope,
    pub principal: PrincipalTag,
    pub expires_at: Timestamp,
}

/// Lifecycle and fault inputs, which only the runner emits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleInput {
    Start,
    Stop,
    IngressGap {
        source: SourceTag,
    },
    /// An input from `source` was parked instead of admitted: it could not be read, or its
    /// delivery identity was reused. The node asks controls for a node-wide halt.
    InputFault {
        source: SourceTag,
        code: Code,
    },
    /// A committed command that was certainly not sent: the dispatch guard held it back before
    /// any send began, or a shadow run's port withheld it. Only the runtime's dispatcher may make
    /// it: the production chain closes the command as never sent.
    DeliveryCheck {
        record: RecordSeq,
        command_id: CommandId,
        client_order_id: ClientOrderId,
        /// Why it was not sent: the guard's code, or [`Code::ShadowWithheld`].
        code: Code,
    },
    /// A committed command whose delivery the dispatcher cannot report: the port did not send
    /// it, or it was left by an earlier process or beyond the capacity and may have been sent.
    /// The production chain records its outcome as unknown.
    DeliveryFailed {
        record: RecordSeq,
        command_id: CommandId,
        client_order_id: ClientOrderId,
        code: Code,
    },
    /// Compare the next part of a report, as [`Fact::ReportPending`] asked.
    ReportContinue {
        request_id: CommandId,
        scope: orders::Scope,
    },
    /// Request the next cancels of a kill's sweep, as [`Fact::Sweep`] asked.
    SweepContinue,
}

/// Everything a turn can consume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    Market(MarketData),
    Venue(VenueFact),
    Timer(TimerFired),
    Operator(OperatorInput),
    Approval(Approval),
    Lifecycle(LifecycleInput),
    /// A fee, cash movement, conversion or adoption. The portfolio engine accepts it only from a source bound
    /// to its book.
    Accounting(AccountingInput),
}

/// An admitted input with its place in the journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivedInput {
    pub turn: TurnId,
    /// The turn's processing time, distinct from the source's event time.
    pub now: Timestamp,
    pub source: SourceTag,
    pub source_key: Option<SourceKey>,
    pub input: Input,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Info,
    Warning,
    Critical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Notice {
    /// Fixed by the emitter that produced the notice.
    pub source: Engine,
    pub severity: Severity,
    pub code: Code,
    /// The reason from the hold fact for a placement or release.
    pub hold_reason: Option<Reason>,
    pub scope: Scope,
    pub correlation: Correlation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restriction {
    ReduceOnly,
    Halt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Fault(Code),
    /// A strategy asked for it.
    Strategy,
    Startup,
    Operator,
    Shutdown,
    /// An operator's kill switch.
    Kill,
    /// A detector's finding. The detector's control id is part of the reason, so the holds of
    /// two detectors stay two holds.
    Finding {
        control: u32,
        /// The detector's own reason number; `None` when its timer fired too late.
        number: Option<u16>,
    },
    /// Risk found a limit already broken, or a value it cannot know, with no order to refuse.
    Breach {
        /// The rule whose limit it is; none for cash, which no rule sets.
        rule: Option<u32>,
    },
    /// The audit log is stopped, broken or too far behind.
    AuditLog,
    /// The session with the node's venue was lost.
    SessionLost,
    /// Inbound deliveries were lost.
    IngressGap,
}

/// A request that controls turns, or does not turn, into a hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoldRequest {
    /// Fixed by the emitter that produced the request.
    pub source: Engine,
    pub scope: Scope,
    pub reason: Reason,
    pub restriction: Restriction,
}

impl HoldRequest {
    /// The node-wide halt of a turn that failed with `code`.
    #[must_use]
    pub fn fault(code: Code) -> Self {
        Self {
            source: Engine::Kernel,
            scope: Scope::Node,
            reason: Reason::Fault(code),
            restriction: Restriction::Halt,
        }
    }
}

/// Ordered from the least to the most strict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TradingState {
    Active,
    ReduceOnly,
    Halted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoldChange {
    pub hold: HoldRequest,
    /// Whether the hold was placed or released.
    pub placed: bool,
    /// The trading state after the change.
    pub state: TradingState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataFact {
    Accepted(MarketData),
    Rejected(TurnError),
    /// A record the data engine accepted, with its quality.
    Admitted(Admitted),
    /// A record or revision selection the data engine refused.
    Refused(Rejection),
    /// A stream's quality changed with time: closure, expiry, a missed bar or the calendar.
    Quality(QualityChange),
    /// A stream started a later generation and cleared its defects.
    Recovered(Recovered),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrderChange {
    pub client_order_id: ClientOrderId,
    pub status: Status,
    pub filled: Size,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandResult {
    Released,
    Refused(Code),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconciliationResult {
    Agreed,
    Differs,
    Incomplete,
}

/// One occurrence of a detector's finding, as controls recorded it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Finding {
    /// The finding's number, unique per node.
    pub id: u64,
    /// The detector's control id and implementation version.
    pub control: u32,
    pub version: u32,
    pub scope: Scope,
    pub severity: Severity,
    /// The detector's own reason number; `None` when its timer fired too late.
    pub reason: Option<u16>,
    /// The restriction asked for.
    pub restriction: Restriction,
    /// The values observed, `None` where one was missing, and the limit they were judged against.
    pub observed: [Option<Decimal>; 2],
    pub limit: Option<Decimal>,
    /// What was compared, when the finding is about a pair of bars.
    pub comparison: Option<controls_engine::Comparison>,
}

/// The record of one controls decision about a hold, as controls made it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Evidence {
    pub kind: EvidenceKind,
    /// The control that decided, and its configured version.
    pub control: u32,
    pub version: u32,
    /// The phase and session occurrence of the order, when the decision was about one.
    pub phase: Option<PhaseId>,
    pub scope: Scope,
    /// The reason of the hold the decision concerns, if any.
    pub cause: Option<Reason>,
    pub decision: DecisionCode,
    pub permission_epoch: u64,
    pub rule_version: Option<u32>,
    pub reference_revision: Option<u32>,
    pub at: Timestamp,
}

/// A request for approval, or what became of it, as controls published it. The approvals port
/// shows a pending one to an approver, who answers with an [`Approval`] naming its id and scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovalFact {
    pub request_id: CommandId,
    pub scope: Scope,
    /// The order's terms; `None` for an activation.
    pub order: Option<ApprovalTerms>,
    pub status: ApprovalStatus,
    /// The permission epoch the request binds.
    pub epoch: u64,
    pub expires_at: Timestamp,
}

/// What made risk judge its limits again in a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreachCause {
    /// An accepted market record.
    Mark,
    /// A booked fill.
    Fill,
    /// A fee that is waiting, overdue or applied.
    Fee,
    /// A cash movement or a conversion.
    Movement,
    /// An adopted position.
    Adoption,
}

/// A fact to publish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fact {
    Data(DataFact),
    /// An ordinary refusal, such as an order that fails a risk check.
    Rejected(TurnError),
    /// The check that refused an order, and the limit where it has one. It stands beside the
    /// order's [`Fact::Rejected`] or, for an approved order, its [`Fact::ApprovalRecheckFailed`].
    RiskRefused {
        strategy: ids::StrategyTag,
        client_order_id: ClientOrderId,
        refusal: risk_engine::RuleRefusal,
    },
    /// A limit that is already broken.
    Breach {
        breach: risk_engine::Breach,
        cause: BreachCause,
    },
    Order(OrderChange),
    Portfolio(PortfolioChange),
    /// A fee was admitted, applied or became overdue.
    Fee(FeeChange),
    Movement(MovementChange),
    /// Cash of one currency was turned into cash of another, both legs.
    Conversion(ConversionChange),
    /// The positions an account already held in one instrument were adopted.
    Adoption(AdoptionChange),
    /// A fee, movement, conversion or adoption that changed nothing.
    AccountingRefused(Refused),
    /// How the books' comparison with a report ended.
    BookReport(ReportSummary),
    /// One difference between a book and a report.
    BookDifference(ReportFinding),
    TimerScheduled(TimerFired),
    TimerCancelled(TimerFired),
    /// A timer a failed turn had suspended is armed again; its owner expects this firing.
    TimerRearmed(TimerFired),
    Hold(HoldChange),
    /// An operator's command was not carried out, for the reason it names.
    OperatorRefused {
        command_id: CommandId,
        principal: PrincipalTag,
        command: OperatorCommand,
        refusal: OperatorRefusal,
    },
    Command {
        command_id: CommandId,
        result: CommandResult,
    },
    Reconciliation {
        request_id: CommandId,
        result: ReconciliationResult,
    },
    Finding(Finding),
    Evidence(Evidence),
    Approval(ApprovalFact),
    /// Risk's recheck of an approved order refused it.
    ApprovalRecheckFailed {
        client_order_id: ClientOrderId,
    },
    /// A cleared or passed order that was not recorded: controls refused to clear it, or
    /// execution refused to place it. Risk releases the reservation behind it.
    Unplaced {
        client_order_id: ClientOrderId,
    },
    /// A read-only question for the venue, for the port that asks it once the turn commits.
    VenueQuery(Query),
    /// A report's comparison has more to do in a later turn.
    ReportPending {
        request_id: CommandId,
        scope: orders::Scope,
    },
    /// A kill's sweep has `due` marked orders left to visit, in later turns while it is not
    /// zero. Zero says nothing about what the venue did.
    Sweep {
        due: u32,
    },
}

/// A journal-only output. The emitter supplies the strategy's registered tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StrategyRecord {
    pub strategy: ids::StrategyTag,
    pub decision: strategy_engine::DecisionRecord,
}

/// Everything a turn can produce. `C` is the execution engine's [`Chain::Command`].
#[expect(
    clippy::large_enum_variant,
    reason = "a fact is passed by value: boxing it would allocate in the turn"
)]
#[derive(Debug)]
pub enum Output<C> {
    Command(C),
    Fact(Fact),
    Notice(Notice),
    StrategyRecord(StrategyRecord),
    HoldRequest(HoldRequest),
}

/// An output with its cause and its place among the turn's outputs.
#[derive(Debug)]
pub struct OutputEnvelope<C> {
    turn: TurnId,
    index: u32,
    output: Output<C>,
}

impl<C> OutputEnvelope<C> {
    /// Does not compile if the envelope is over the budget.
    #[must_use]
    pub fn new(turn: TurnId, index: u32, output: Output<C>) -> Self {
        const {
            assert!(size_of::<Self>() <= MAX_ENVELOPE_BYTES);
            assert!(align_of::<Self>() <= MAX_ENVELOPE_ALIGN);
        }
        Self { turn, index, output }
    }

    #[must_use]
    pub fn turn(&self) -> TurnId {
        self.turn
    }

    #[must_use]
    pub fn index(&self) -> u32 {
        self.index
    }

    #[must_use]
    pub fn output(&self) -> &Output<C> {
        &self.output
    }

    /// The journal position: after the input and the outputs before this one.
    pub fn seq(&self) -> Result<RecordSeq, journal::Invalid> {
        self.turn.seq().checked_add(u64::from(self.index))?.next()
    }
}

/// A change an engine asks of the node's timers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerRequest {
    /// Arm the timer, or move it if it is armed.
    Schedule {
        id: TimerId,
        deadline: Timestamp,
    },
    Cancel {
        id: TimerId,
    },
    /// Arm every suspended timer again, from the current time.
    Rearm,
}

/// What the bus carries within a turn.
#[derive(Debug)]
pub enum Message<C: Chain> {
    Input(Input),
    Intent(C::Intent),
    Passed(C::Passed),
    Cleared(C::Cleared),
    Command(C::Command),
    Fact(Fact),
    Notice(Notice),
    StrategyRecord(StrategyRecord),
    HoldRequest(HoldRequest),
    Timer(TimerRequest),
}

/// A bus message with its sequencing. Deliveries use no journal positions.
#[derive(Debug)]
pub struct Delivery<C: Chain> {
    pub turn: TurnId,
    pub index: u32,
    pub message: Message<C>,
}

const _: () = {
    assert!(size_of::<ReceivedInput>() <= MAX_ENVELOPE_BYTES);
    assert!(align_of::<ReceivedInput>() <= MAX_ENVELOPE_ALIGN);
};
