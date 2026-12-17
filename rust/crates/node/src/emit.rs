//! The bus, private to this crate, and one restricted emitter per producing engine.

use bus::{InvalidCapacity, Queue, QueueFull};
use clock::Timestamp;
use journal::TurnId;
use portfolio_engine::{
    AdoptionChange, Alert, ConversionChange, Defect, FeeChange, MovementChange, PortfolioChange, Refused,
    ReportFault, ReportFinding, ReportResult, ReportSummary,
};

use controls_engine::{ChangeKind, Restriction as HoldRestriction};
use execution_engine::Query;
use ids::{ClientOrderId, CommandId};
use risk_engine::{Excess, RiskScope};

use crate::controls::scope;

use crate::{
    ApprovalFact, BreachCause, Chain, Code, Correlation, DataFact, Delivery, Engine, Evidence, Fact, Finding,
    HoldChange, HoldRequest, Input, MAX_ENVELOPE_ALIGN, MAX_ENVELOPE_BYTES, Message, Notice, OperatorInput,
    OperatorRefusal, OrderChange, Reason, ReconciliationResult, Restriction, Scope, Severity, TimerRequest,
    TurnError, controls_timer, data_timer, portfolio_timer, report_timer_id, strategy_timer,
};

/// Where emitters write.
#[derive(Debug)]
struct Outbound<C: Chain> {
    messages: Queue<Message<C>>,
    /// The hold requests controls has not applied yet. Each is also in `messages`, so this
    /// queue of the same capacity never fills first.
    holds: Queue<HoldRequest>,
    /// Set by a refused append, so that a caller that ignores the refusal cannot lose it.
    overflowed: bool,
}

impl<C: Chain> Outbound<C> {
    fn push(&mut self, message: Message<C>) -> Result<(), QueueFull> {
        let pushed = self.messages.push(message);
        self.overflowed |= pushed.is_err();
        pushed
    }

    fn push_hold(&mut self, request: HoldRequest) -> Result<(), QueueFull> {
        self.push(Message::HoldRequest(request))?;
        self.holds.push(request)
    }
}

/// The messages of one turn, delivered first in, first out.
///
/// The composer of a node holds the mailbox and hands each engine its emitter for one call. An
/// engine sees only its emitter, through an output trait the engine itself declares.
///
/// Every emit fails with [`QueueFull`] once the turn has used its capacity; abandon the turn.
#[derive(Debug)]
pub struct Mailbox<C: Chain> {
    queue: Outbound<C>,
    turn: Option<TurnId>,
}

impl<C: Chain> Mailbox<C> {
    /// Reserve room for the most messages one turn may append, its input included. Does not
    /// compile if a [`Delivery`] of this chain is over the envelope budget.
    pub fn new(capacity: usize) -> Result<Self, InvalidCapacity> {
        const {
            assert!(size_of::<Delivery<C>>() <= MAX_ENVELOPE_BYTES);
            assert!(align_of::<Delivery<C>>() <= MAX_ENVELOPE_ALIGN);
        }
        // Delivery indices are `u32`.
        if u32::try_from(capacity).is_err() {
            return Err(InvalidCapacity::TooLarge { capacity });
        }
        Ok(Self {
            queue: Outbound {
                messages: Queue::new(capacity)?,
                holds: Queue::new(capacity)?,
                overflowed: false,
            },
            turn: None,
        })
    }

    /// Drop whatever is left of the last turn and queue this turn's input.
    pub fn begin(&mut self, turn: TurnId, input: Input) -> Result<(), QueueFull> {
        self.queue.messages.clear();
        self.queue.holds.clear();
        self.queue.overflowed = false;
        self.turn = Some(turn);
        self.queue.push(Message::Input(input))
    }

    /// The oldest message not yet delivered.
    pub fn deliver(&mut self) -> Option<Delivery<C>> {
        let turn = self.turn?;
        let (index, message) = self.queue.messages.pop()?;
        let index = u32::try_from(index).ok()?;
        Some(Delivery { turn, index, message })
    }

    pub fn validators(&mut self) -> ValidatorsEmitter<'_, C> {
        ValidatorsEmitter {
            queue: &mut self.queue,
        }
    }

    pub fn data(&mut self) -> DataEmitter<'_, C> {
        DataEmitter {
            queue: &mut self.queue,
        }
    }

    pub fn strategy(&mut self) -> StrategyEmitter<'_, C> {
        StrategyEmitter {
            queue: &mut self.queue,
        }
    }

    pub fn risk(&mut self) -> RiskEmitter<'_, C> {
        RiskEmitter {
            queue: &mut self.queue,
        }
    }

    pub fn controls(&mut self) -> ControlsEmitter<'_, C> {
        ControlsEmitter {
            queue: &mut self.queue,
        }
    }

    pub fn execution(&mut self) -> ExecutionEmitter<'_, C> {
        ExecutionEmitter {
            queue: &mut self.queue,
        }
    }

    pub fn portfolio(&mut self) -> PortfolioEmitter<'_, C> {
        PortfolioEmitter {
            queue: &mut self.queue,
        }
    }

    /// The oldest hold request controls has not applied.
    pub(crate) fn take_hold(&mut self) -> Option<HoldRequest> {
        self.queue.holds.pop().map(|(_, request)| request)
    }

    /// Whether any append of this turn was refused.
    pub(crate) fn overflowed(&self) -> bool {
        self.queue.overflowed
    }

    /// Append a fact the kernel itself states.
    pub(crate) fn kernel_fact(&mut self, fact: Fact) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(fact))
    }

    /// Append a notice the kernel itself gives.
    pub(crate) fn kernel_notice(&mut self, notice: Notice) -> Result<(), QueueFull> {
        self.queue.push(Message::Notice(notice))
    }

    /// Ask controls for a hold in the kernel's name.
    pub(crate) fn kernel_hold(&mut self, request: HoldRequest) -> Result<(), QueueFull> {
        self.queue.push_hold(request)
    }
}

/// Declares an emitter's timer methods, over the ids that engine owns.
macro_rules! timer_methods {
    ($emitter:ident, $id:ident) => {
        impl<C: Chain> $emitter<'_, C> {
            /// Arm the engine's timer `local` to fire at `deadline`, replacing an earlier deadline.
            pub fn schedule_timer(&mut self, local: u32, deadline: Timestamp) -> Result<(), QueueFull> {
                let id = $id(local);
                self.queue
                    .push(Message::Timer(TimerRequest::Schedule { id, deadline }))
            }

            /// Cancel the engine's timer `local`, if it is armed.
            pub fn cancel_timer(&mut self, local: u32) -> Result<(), QueueFull> {
                let id = $id(local);
                self.queue.push(Message::Timer(TimerRequest::Cancel { id }))
            }
        }
    };
}

timer_methods!(StrategyEmitter, strategy_timer);
timer_methods!(ControlsEmitter, controls_timer);
timer_methods!(DataEmitter, data_timer);

impl<C: Chain> ControlsEmitter<'_, C> {
    /// Ask the node to arm every suspended timer again. Call it only on evidence that what the
    /// failed turns lost is made good. With none suspended it does nothing.
    pub fn rearm_suspended_timers(&mut self) -> Result<(), QueueFull> {
        self.queue.push(Message::Timer(TimerRequest::Rearm))
    }
}

/// Declares an emitter with what every engine may do: ask for a hold and give notice.
macro_rules! emitter {
    ($(#[$meta:meta])* $name:ident, $engine:ident) => {
        $(#[$meta])*
        pub struct $name<'a, C: Chain> {
            queue: &'a mut Outbound<C>,
        }

        impl<C: Chain> $name<'_, C> {
            pub fn request_hold(
                &mut self,
                scope: Scope,
                reason: Reason,
                restriction: Restriction,
            ) -> Result<(), QueueFull> {
                self.queue.push_hold(HoldRequest {
                    source: Engine::$engine,
                    scope,
                    reason,
                    restriction,
                })
            }

            pub fn notice(
                &mut self,
                severity: Severity,
                code: Code,
                scope: Scope,
                correlation: Correlation,
            ) -> Result<(), QueueFull> {
                self.queue.push(Message::Notice(Notice {
                    hold_reason: None,
                    source: Engine::$engine,
                    severity,
                    code,
                    scope,
                    correlation,
                }))
            }
        }
    };
}

emitter!(
    /// Hold requests and notices only.
    ValidatorsEmitter, Validators
);
emitter!(
    /// Accepted and rejected data.
    DataEmitter, Data
);
emitter!(
    /// Order intents, decision records and its own timers. No proof, command or fact can be emitted through this.
    StrategyEmitter, Strategy
);
emitter!(
    /// Passed orders and risk refusals.
    RiskEmitter, Risk
);
emitter!(
    /// Cleared orders, hold changes, refusals and its own timers.
    ControlsEmitter, Controls
);
emitter!(
    /// Order commands, order changes and refusals.
    ExecutionEmitter, Execution
);
emitter!(
    /// Accounting facts.
    PortfolioEmitter, Portfolio
);

impl<C: Chain> DataEmitter<'_, C> {
    pub fn data(&mut self, fact: DataFact) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::Data(fact)))
    }
}

impl<C: Chain> StrategyEmitter<'_, C> {
    pub(crate) fn strategy_record(&mut self, record: crate::StrategyRecord) -> Result<(), QueueFull> {
        self.queue.push(Message::StrategyRecord(record))
    }

    pub fn intent(&mut self, intent: C::Intent) -> Result<(), QueueFull> {
        self.queue.push(Message::Intent(intent))
    }
}

impl<C: Chain> RiskEmitter<'_, C> {
    pub fn passed(&mut self, order: C::Passed) -> Result<(), QueueFull> {
        self.queue.push(Message::Passed(order))
    }

    pub fn rejected(&mut self, error: TurnError) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::Rejected(error)))
    }

    /// The check and limit that refused an order.
    pub fn risk_refused(
        &mut self,
        strategy: ids::StrategyTag,
        client_order_id: ClientOrderId,
        refusal: risk_engine::RuleRefusal,
    ) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::RiskRefused {
            strategy,
            client_order_id,
            refusal,
        }))
    }

    /// One excess of [`risk_engine::RiskState::breaches`]: the report of a broken limit, and the
    /// request for reduce-only at its scope. A value that cannot be known has no report: it asks
    /// for a halt of the instrument without a reference and reduce-only at the rule's scope.
    ///
    /// A limit that stays broken is reported once: while `holds` has the breach's hold of the
    /// rule at the scope, at least as strict, neither the report nor the request is repeated.
    pub fn excess(
        &mut self,
        cause: BreachCause,
        excess: Excess,
        holds: &controls_engine::ControlsState,
    ) -> Result<(), QueueFull> {
        match excess {
            Excess::Breach(breach) => {
                if holds.holds_breach(breach.rule, breach.scope, HoldRestriction::ReduceOnly) {
                    return Ok(());
                }
                self.queue.push(Message::Fact(Fact::Breach { breach, cause }))?;
                let reason = Reason::Breach {
                    rule: breach.rule.map(|rule| rule.0),
                };
                self.request_hold(scope(breach.scope), reason, Restriction::ReduceOnly)
            }
            Excess::Unvalued {
                rule,
                scope: breached,
                instrument,
            } => {
                let reason = Reason::Breach { rule: Some(rule.0) };
                let own = RiskScope::Instrument(instrument);
                if !holds.holds_breach(Some(rule), own, HoldRestriction::Halt) {
                    self.request_hold(Scope::Instrument(instrument), reason, Restriction::Halt)?;
                }
                // A halt of the instrument's own rule is already stricter.
                if breached == own || holds.holds_breach(Some(rule), breached, HoldRestriction::ReduceOnly) {
                    return Ok(());
                }
                self.request_hold(scope(breached), reason, Restriction::ReduceOnly)
            }
        }
    }

    /// The recheck of an approved order refused it: controls withdraws its request.
    pub fn recheck_failed(&mut self, client_order_id: ClientOrderId) -> Result<(), QueueFull> {
        self.queue
            .push(Message::Fact(Fact::ApprovalRecheckFailed { client_order_id }))
    }
}

impl<C: Chain> ControlsEmitter<'_, C> {
    pub fn approval_changed(&mut self, fact: ApprovalFact) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::Approval(fact)))
    }

    pub fn found(&mut self, finding: Finding) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::Finding(finding)))
    }

    pub fn evidence(&mut self, record: Evidence) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::Evidence(record)))
    }

    /// The record of an operator's command that was not carried out, and why.
    pub fn operator_refused(
        &mut self,
        input: OperatorInput,
        refusal: OperatorRefusal,
    ) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::OperatorRefused {
            command_id: input.command_id,
            principal: input.principal,
            command: input.command,
            refusal,
        }))
    }

    pub fn cleared(&mut self, order: C::Cleared) -> Result<(), QueueFull> {
        self.queue.push(Message::Cleared(order))
    }

    pub fn hold_changed(&mut self, change: HoldChange) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::Hold(change)))
    }

    /// Keep publishing updates (a repeated kill restarts its sweep), but notify only
    /// on placement and release. The fact alone cannot distinguish an update.
    pub(crate) fn publish_hold(
        &mut self,
        transition: controls_engine::HoldChange,
    ) -> Result<Reason, QueueFull> {
        self.publish_change(crate::controls::change(transition), transition.kind)
    }

    pub(crate) fn publish_change(
        &mut self,
        change: HoldChange,
        kind: ChangeKind,
    ) -> Result<Reason, QueueFull> {
        self.hold_changed(change)?;
        let hold = change.hold;
        let (code, severity) = match (kind, hold.restriction) {
            (ChangeKind::Placed, Restriction::Halt) => (Code::HoldPlaced, Severity::Critical),
            (ChangeKind::Placed, Restriction::ReduceOnly) => (Code::HoldPlaced, Severity::Warning),
            (ChangeKind::Released, _) => (Code::HoldReleased, Severity::Info),
            (ChangeKind::Updated, _) => return Ok(hold.reason),
        };
        self.queue.push(Message::Notice(Notice {
            source: Engine::Controls,
            severity,
            code,
            hold_reason: Some(hold.reason),
            scope: hold.scope,
            correlation: Correlation::default(),
        }))?;
        Ok(hold.reason)
    }

    pub fn rejected(&mut self, error: TurnError) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::Rejected(error)))
    }
}

impl<C: Chain> ControlsEmitter<'_, C> {
    /// The order was refused clearance and will not be placed.
    pub fn unplaced(&mut self, client_order_id: ClientOrderId) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::Unplaced { client_order_id }))
    }
}

impl<C: Chain> ExecutionEmitter<'_, C> {
    /// Execution refused the order and recorded nothing for it.
    pub fn unplaced(&mut self, client_order_id: ClientOrderId) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::Unplaced { client_order_id }))
    }

    /// A question for the venue, as a fact: it is asked only after the turn commits.
    pub fn query(&mut self, query: Query) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::VenueQuery(query)))
    }

    /// A report's comparison has more to do. The composition has the runner admit
    /// [`crate::LifecycleInput::ReportContinue`] once the turn commits.
    pub fn report_pending(&mut self, request_id: CommandId, scope: orders::Scope) -> Result<(), QueueFull> {
        self.queue
            .push(Message::Fact(Fact::ReportPending { request_id, scope }))
    }

    /// How many marked orders a kill's sweep has left to visit. While `due` is not zero the composition has the runner admit
    /// [`crate::LifecycleInput::SweepContinue`] once the turn commits.
    pub fn sweep(&mut self, due: u32) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::Sweep { due }))
    }

    pub fn reconciled(
        &mut self,
        request_id: CommandId,
        result: ReconciliationResult,
    ) -> Result<(), QueueFull> {
        self.queue
            .push(Message::Fact(Fact::Reconciliation { request_id, result }))
    }

    pub fn command(&mut self, command: C::Command) -> Result<(), QueueFull> {
        self.queue.push(Message::Command(command))
    }

    pub fn order_changed(&mut self, change: OrderChange) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::Order(change)))
    }

    pub fn rejected(&mut self, error: TurnError) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::Rejected(error)))
    }
}

impl<C: Chain> PortfolioEmitter<'_, C> {
    pub fn booked(&mut self, change: PortfolioChange) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::Portfolio(change)))
    }
}

/// The code of the halt a report asks for.
const fn report_fault_code(fault: ReportFault) -> Code {
    match fault {
        ReportFault::LeftOutMismatch => Code::LeftOutMismatch,
        ReportFault::LeftOutTraded => Code::LeftOutTraded,
        ReportFault::PositionMismatch => Code::PositionMismatch,
        ReportFault::CashMismatch => Code::CashMismatch,
        ReportFault::ConflictingExecution => Code::DuplicateConflict,
        ReportFault::ForeignExecution => Code::ForeignExecution,
        ReportFault::Defective(defect) => defect_code(defect),
        ReportFault::Stale => Code::ReportStale,
    }
}

const fn defect_code(defect: Defect) -> Code {
    match defect {
        Defect::LeftOutMismatch => Code::LeftOutMismatch,
        Defect::LeftOutTraded | Defect::LeftOutMismatchAndTraded => Code::LeftOutTraded,
        Defect::DuplicateRow | Defect::DuplicateRowAndTraded => Code::ReportDuplicateRow,
        Defect::ForeignScope | Defect::ForeignScopeAndTraded => Code::ReportForeignScope,
        Defect::Currency | Defect::CurrencyAndTraded => Code::ReportCurrency,
    }
}

/// The code of how a report of the books ended; `None` for an agreement.
#[must_use]
pub const fn book_report_code(result: ReportResult) -> Option<Code> {
    match result {
        ReportResult::Agreed => None,
        // Each difference was published with its own halt.
        ReportResult::Differs => None,
        ReportResult::Missing => Some(Code::ReportMissing),
        ReportResult::Incomplete => Some(Code::ReportIncomplete),
        ReportResult::Unaligned => Some(Code::ReportUnaligned),
        ReportResult::Stale => Some(Code::ReportStale),
        ReportResult::Defective(defect) => Some(defect_code(defect)),
    }
}

/// The portfolio engine's output over its emitter. An alert becomes a request for an
/// account-wide halt.
impl<C: Chain> portfolio_engine::Output for PortfolioEmitter<'_, C> {
    type Error = QueueFull;

    fn booked(&mut self, change: PortfolioChange) -> Result<(), QueueFull> {
        PortfolioEmitter::booked(self, change)
    }

    fn fee(&mut self, change: FeeChange) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::Fee(change)))
    }

    fn movement(&mut self, change: MovementChange) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::Movement(change)))
    }

    fn conversion(&mut self, change: ConversionChange) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::Conversion(change)))
    }

    fn adopted(&mut self, change: AdoptionChange) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::Adoption(change)))
    }

    fn refused(&mut self, refused: Refused) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::AccountingRefused(refused)))
    }

    fn alert(&mut self, scope: orders::Scope, alert: Alert) -> Result<(), QueueFull> {
        let code = match alert {
            Alert::Conflict => Code::AccountingConflict,
            Alert::FeeOverdue => Code::FeeExecutionOverdue,
            Alert::Report(fault) => report_fault_code(fault),
        };
        self.request_hold(Scope::Account(scope), Reason::Fault(code), Restriction::Halt)
    }

    fn fee_timer(&mut self, book: u32, deadline: Option<Timestamp>) -> Result<(), QueueFull> {
        let id = portfolio_timer(book);
        let request = match deadline {
            Some(deadline) => TimerRequest::Schedule { id, deadline },
            None => TimerRequest::Cancel { id },
        };
        self.queue.push(Message::Timer(request))
    }

    fn report_finding(&mut self, finding: ReportFinding) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::BookDifference(finding)))
    }

    fn reported(&mut self, summary: ReportSummary) -> Result<(), QueueFull> {
        self.queue.push(Message::Fact(Fact::BookReport(summary)))
    }

    fn report_pending(&mut self, request_id: CommandId, scope: orders::Scope) -> Result<(), QueueFull> {
        self.queue
            .push(Message::Fact(Fact::ReportPending { request_id, scope }))
    }

    fn report_timer(&mut self, book: u32, deadline: Timestamp) -> Result<(), QueueFull> {
        let id = report_timer_id(book);
        self.queue
            .push(Message::Timer(TimerRequest::Schedule { id, deadline }))
    }
}
