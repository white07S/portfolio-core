//! One turn: an input, its synchronous consequences and the two controls barriers, or the
//! reserved fault path when that fails.

#![expect(
    clippy::result_large_err,
    reason = "boxing would allocate; a turn error is fixed-size"
)]

use std::num::NonZeroU32;
use std::time::Duration;

use bus::{InvalidCapacity, QueueFull};
use cache::{Banks, Read, Write};
use clock::Timestamp;
use journal::{Disposition, RecordSeq, TurnId};
use orders::Execution;
use timers::{TimerError, TimerFired, Timers};

use portfolio_engine::Output as _;

use crate::booking::Booked;
use crate::schedule::{count_turn, is_coverage_end, is_strategy_timer, select};
use crate::subscriptions::Frozen;
use crate::{
    Books, BreachCause, Chain, Code, CommandResult, ControlsEmitter, ControlsState, ControlsViews,
    Correlation, DataEmitter, DataFact, DataViews, Engine, ExecutionEmitter, ExecutionViews, Fact, FillViews,
    HoldRequest, Input, LifecycleInput, Mailbox, Message, NodeState, Notice, OrderChange, Output,
    OutputEnvelope, Partitions, PortfolioEmitter, PortfolioViews, Reason, ReceivedInput, Restriction,
    RiskEmitter, RiskViews, Scope, Selection, Severity, StateConfig, StateError, StrategyEmitter,
    StrategyViews, Subscriptions, Tag, TimerRequest, TurnError, ValidatorsEmitter, VenueFact, Views,
};

/// The outputs reserved for a failed turn: the fault, the hold request and the hold change.
const FAULT_OUTPUTS: usize = 3;

/// What a subscriber is given.
#[derive(Debug, Clone, Copy)]
pub enum Event<'a> {
    Input(&'a Input),
    Fact(&'a Fact),
}

/// What controls decides about a staged command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Permit,
    /// Drop the command and publish this disposition.
    Refuse {
        code: Code,
    },
}

/// Your engines, as the turn calls them. Each call gets the admitted input with its turn and
/// time, the engine's one write handle, read views of the other partitions and its emitter.
///
/// The methods named after an engine receive the events it subscribed to and do nothing unless
/// implemented. An error discards the turn's changes and outputs and takes the fault path (see
/// [`Node::step`]); an ordinary refusal is a fact, not an error.
pub trait Engines<N: Chain + Partitions> {
    fn validators(
        &mut self,
        _received: &ReceivedInput,
        _event: Event<'_>,
        _views: Views<'_, N>,
        _out: ValidatorsEmitter<'_, N>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn data(
        &mut self,
        _received: &ReceivedInput,
        _event: Event<'_>,
        _state: Write<'_, N::Data>,
        _views: DataViews<'_, N>,
        _out: DataEmitter<'_, N>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    /// Never called with refused data.
    fn strategy(
        &mut self,
        _received: &ReceivedInput,
        _event: Event<'_>,
        _state: Write<'_, N::Strategy>,
        _views: StrategyViews<'_, N>,
        _out: StrategyEmitter<'_, N>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn risk(
        &mut self,
        _received: &ReceivedInput,
        _event: Event<'_>,
        _state: Write<'_, N::Risk>,
        _views: RiskViews<'_, N>,
        _out: RiskEmitter<'_, N>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn controls(
        &mut self,
        _received: &ReceivedInput,
        _event: Event<'_>,
        _state: Write<'_, N::Controls>,
        _views: ControlsViews<'_, N>,
        _out: ControlsEmitter<'_, N>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn execution(
        &mut self,
        _received: &ReceivedInput,
        _event: Event<'_>,
        _state: Write<'_, N::Execution>,
        _views: ExecutionViews<'_, N>,
        _out: ExecutionEmitter<'_, N>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    /// Execution books the fill of this input. The node calls it for every
    /// [`crate::VenueFact::Execution`], whatever is subscribed, before any subscriber hears of
    /// the input, and this is the only call that is given [`Books`]. Admit the execution to the
    /// ledger and, if it is new, apply it with [`Books::apply`]: that books the order and the
    /// book together, and the node then publishes the accounting fact. A node that implements
    /// nothing here books no fill.
    fn fill(
        &mut self,
        _received: &ReceivedInput,
        _execution: &Execution,
        _state: Write<'_, N::Execution>,
        _books: Books<'_, N::Portfolio>,
        _views: FillViews<'_, N>,
        _out: ExecutionEmitter<'_, N>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn portfolio(
        &mut self,
        _received: &ReceivedInput,
        _event: Event<'_>,
        _state: Write<'_, N::Portfolio>,
        _views: PortfolioViews<'_, N>,
        _out: PortfolioEmitter<'_, N>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    /// Risk's judgment of the limits that are already broken. The node calls it in a turn that
    /// carried an accepted mark, a booked fill, a fee or a cash movement, whatever is
    /// subscribed: before the next intent is checked, or else once nothing is left to deliver.
    /// Every engine has heard of what came before by then. Give each excess of
    /// [`risk_engine::RiskState::breaches`] to [`RiskEmitter::excess`]; the holds it asks for are
    /// applied before the intent goes on. A node that implements nothing here judges nothing.
    fn breaches(
        &mut self,
        _received: &ReceivedInput,
        _cause: BreachCause,
        _state: Read<'_, N::Risk>,
        _views: RiskViews<'_, N>,
        _out: RiskEmitter<'_, N>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    /// Records an order fact for the strategy that owns the order, to be delivered by its
    /// notification timer in a later turn. The node calls it for every [`Fact::Order`], whatever
    /// is subscribed. It must not call a strategy: this is the only path from a turn's later
    /// phases back to one.
    fn disposition(
        &mut self,
        _received: &ReceivedInput,
        _change: &OrderChange,
        _state: Write<'_, N::Strategy>,
        _views: StrategyViews<'_, N>,
        _out: StrategyEmitter<'_, N>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    /// The lifecycle input the committed state has work waiting for, such as the next cancels
    /// of a kill's sweep. A runner admits it with no operator's action: see
    /// [`Node::continuation`].
    fn continuation(&self, _views: Views<'_, N>) -> Option<LifecycleInput> {
        None
    }

    /// Risk's check of one intent.
    fn check(
        &mut self,
        received: &ReceivedInput,
        intent: N::Intent,
        state: Write<'_, N::Risk>,
        views: RiskViews<'_, N>,
        out: RiskEmitter<'_, N>,
    ) -> Result<(), TurnError>;

    /// Controls' clearing of one passed order.
    fn clear(
        &mut self,
        received: &ReceivedInput,
        order: N::Passed,
        state: Write<'_, N::Controls>,
        views: ControlsViews<'_, N>,
        out: ControlsEmitter<'_, N>,
    ) -> Result<(), TurnError>;

    /// Execution's command for one cleared order.
    fn place(
        &mut self,
        received: &ReceivedInput,
        order: N::Cleared,
        state: Write<'_, N::Execution>,
        views: ExecutionViews<'_, N>,
        out: ExecutionEmitter<'_, N>,
    ) -> Result<(), TurnError>;

    /// First barrier: controls applies one hold request. Requests are applied before every
    /// strategy call and again before the final check.
    fn apply_hold(
        &mut self,
        received: &ReceivedInput,
        request: HoldRequest,
        state: Write<'_, N::Controls>,
        views: ControlsViews<'_, N>,
        out: ControlsEmitter<'_, N>,
    ) -> Result<(), TurnError>;

    /// First barrier: controls' preventative check, once, before the turn's first strategy call.
    fn preventative(
        &mut self,
        received: &ReceivedInput,
        state: Write<'_, N::Controls>,
        views: ControlsViews<'_, N>,
        out: ControlsEmitter<'_, N>,
    ) -> Result<(), TurnError>;

    /// Second barrier: whether a staged command, other than a cancel, may leave. It is not asked
    /// while controls' partition reports a fault hold ([`ControlsState::fault_hold`]): the node
    /// then refuses the command with that hold's code.
    ///
    /// Controls' state is read-only here, so one answer cannot silently change another. Record a
    /// finding with `out.request_hold`: it is applied and every command is judged again. A
    /// command is also asked about again after any later delivery, so answer from the state each
    /// time.
    fn permit(
        &mut self,
        received: &ReceivedInput,
        command: &N::Command,
        state: Read<'_, N::Controls>,
        views: ControlsViews<'_, N>,
        out: ControlsEmitter<'_, N>,
    ) -> Result<Verdict, TurnError>;
}

/// The start-up settings of a node. Only `timer_burst_limit` has a default.
pub struct NodeConfig<N: Partitions> {
    /// The most messages one turn may append, its input included.
    pub messages: usize,
    /// The most outputs one turn may produce. A failed turn's three outputs are reserved apart
    /// from this, so any value of at least 1 leaves room for them.
    pub outputs: usize,
    /// The most consecutive timer turns ahead of a queued external input; `None` is
    /// [`crate::DEFAULT_TIMER_BURST_LIMIT`].
    pub timer_burst_limit: Option<NonZeroU32>,
    /// A firing later than this after its deadline gives a [`Code::TimerLate`] notice.
    pub timer_late_after: Duration,
    pub subscriptions: Subscriptions,
    pub state: StateConfig<N>,
}

/// A node that could not be built.
#[derive(Debug, thiserror::Error)]
pub enum NodeError {
    #[error(transparent)]
    Messages(#[from] InvalidCapacity),
    #[error("cannot reserve {capacity} outputs")]
    Outputs { capacity: usize },
    #[error(transparent)]
    State(#[from] StateError),
}

/// The state banks and turn buffers of one node. Nothing allocates after [`Node::try_new`].
pub struct Node<N: Chain + Partitions> {
    pub(crate) banks: Banks<NodeState<N>>,
    turn: Turn<N>,
    timer_burst_limit: NonZeroU32,
}

struct Turn<N: Chain> {
    mailbox: Mailbox<N>,
    subscriptions: Frozen,
    /// What the turn's fill booked, until it is published.
    booked: Booked,
    /// Commands waiting for the second barrier, in the order execution emitted them.
    staged: Vec<Option<N::Command>>,
    outputs: Vec<OutputEnvelope<N::Command>>,
    output_capacity: usize,
    timer_late_after: Duration,
    /// Whether controls has made its preventative check in this turn.
    checked: bool,
    /// Whether the staged commands have to be judged again.
    unjudged: bool,
    /// What has changed the limits' inputs since risk last judged them.
    unassessed: Option<BreachCause>,
}

/// A turn that is not installed yet, applied or faulted. Drop it to discard it.
#[must_use = "a candidate that is not committed is discarded"]
pub struct Candidate<'a, N: Chain + Partitions> {
    node: &'a mut Node<N>,
    /// A copy, so that what is recorded is what was stepped.
    received: ReceivedInput,
    fault: Option<TurnError>,
}

impl<N: Chain + Partitions> Candidate<'_, N> {
    /// The turn this candidate is of.
    #[must_use]
    pub fn turn(&self) -> TurnId {
        self.received.turn
    }

    /// The input this candidate was stepped with.
    #[must_use]
    pub fn received(&self) -> &ReceivedInput {
        &self.received
    }

    /// In journal order.
    #[must_use]
    pub fn outputs(&self) -> &[OutputEnvelope<N::Command>] {
        &self.node.turn.outputs
    }

    /// What to record in the turn's footer. A turn that is `NotApplied` keeps its input for
    /// reconciliation: none of the input's business effects are in the state or the outputs.
    #[must_use]
    pub fn disposition(&self) -> Disposition {
        match self.fault {
            None => Disposition::Applied,
            Some(_) => Disposition::NotApplied,
        }
    }

    /// Why the turn was not applied.
    #[must_use]
    pub fn fault(&self) -> Option<TurnError> {
        self.fault
    }

    /// Install the turn's state. Call this only after its record is durably committed.
    pub fn commit(self) {
        self.node.banks.commit();
    }
}

impl<N: Chain + Partitions> Node<N> {
    pub fn try_new(config: NodeConfig<N>) -> Result<Self, NodeError> {
        let mailbox = Mailbox::new(config.messages)?;
        let capacity = config.outputs;
        let refused = NodeError::Outputs { capacity };
        if capacity == 0 || u32::try_from(capacity).is_err() {
            return Err(refused);
        }
        let mut outputs = Vec::new();
        outputs
            .try_reserve_exact(capacity.max(FAULT_OUTPUTS))
            .map_err(|_| refused)?;
        let mut staged = Vec::new();
        staged
            .try_reserve_exact(config.messages)
            .map_err(|_| InvalidCapacity::TooLarge {
                capacity: config.messages,
            })?;
        let booked = Booked::try_new(config.messages).ok_or(InvalidCapacity::TooLarge {
            capacity: config.messages,
        })?;
        Ok(Self {
            banks: Banks::try_new(&config.state)?,
            turn: Turn {
                mailbox,
                booked,
                subscriptions: config.subscriptions.freeze(),
                staged,
                outputs,
                output_capacity: capacity,
                timer_late_after: config.timer_late_after,
                checked: false,
                unjudged: false,
                unassessed: None,
            },
            timer_burst_limit: config
                .timer_burst_limit
                .unwrap_or(crate::DEFAULT_TIMER_BURST_LIMIT),
        })
    }

    /// The room in one turn's output budget: the most outputs a turn can have, a failed one's
    /// included. Size what receives a turn's outputs with it. It is the larger of the configured
    /// output capacity and the fault path's own outputs, so a turn that succeeds may be held to
    /// fewer.
    ///
    /// The value is fixed when the node is built and never changes for that node: turns, failed
    /// ones included, neither use it up nor alter it, and every turn starts with all of it. It is
    /// not a count of what the last turn left unused.
    pub fn output_room(&self) -> usize {
        self.turn.output_capacity.max(FAULT_OUTPUTS)
    }

    /// Observe the committed state.
    pub fn read<R>(&self, read: impl FnOnce(Read<'_, NodeState<N>>) -> R) -> R {
        self.banks.read(read)
    }

    /// What the next turn consumes at `now`, from the committed state. Sample `now` once, use it
    /// as that turn's [`ReceivedInput::now`], and say whether an external input is queued. Your
    /// reserved lifecycle and fault work goes first.
    ///
    /// A due timer comes before a queued input, in `(deadline, timer_id, generation)` order, until
    /// the burst limit is reached. It stays selected until its turn is committed. During replay,
    /// do not select: feed the recorded inputs.
    #[must_use]
    pub fn select(&self, now: Timestamp, external_queued: bool) -> Selection {
        let limit = self.timer_burst_limit;
        self.read(|state| select(state.get().views().kernel.get(), now, external_queued, limit))
    }

    /// What `engines` has work waiting for in the committed state. Ask after every committed
    /// turn, a failed one included, and after a restore.
    #[must_use]
    pub fn continuation(&self, engines: &impl Engines<N>) -> Option<LifecycleInput> {
        self.read(|state| engines.continuation(state.get().views()))
    }

    /// Run one admitted input to completion against a copy of the committed state.
    ///
    /// A [`LifecycleInput::Start`] or [`LifecycleInput::Stop`] asks controls for a node-wide
    /// halt, with [`Reason::Startup`] or [`Reason::Shutdown`].
    ///
    /// A timer input consumes its timer. A firing that does not name an armed, due timer fails the
    /// turn with [`Code::InvariantViolation`]. At the end of a calendar's coverage the node asks
    /// controls for a node-wide halt with [`Code::CalendarUnavailable`].
    ///
    /// An engine's error, or a full queue or output list, discards every change and output of
    /// the turn. The candidate is then [`Disposition::NotApplied`]: on the committed state, a
    /// timer input's firing is suspended and controls' partition places the node's halt
    /// ([`ControlsState::apply_fault_hold`]). No engine is called. Its outputs are a critical
    /// notice with the error's code, scope and ids, the request for the halt and the hold change
    /// controls returned. Record and commit it like any other turn.
    pub fn step(&mut self, received: &ReceivedInput, engines: &mut impl Engines<N>) -> Candidate<'_, N> {
        self.banks.reset();
        let turn = &mut self.turn;
        let fault = self
            .banks
            .with_working(|state| turn.run(received, state, engines))
            .err();
        if let Some(error) = fault {
            self.banks.reset();
            self.banks
                .with_working(|state| turn.fault(received, error, state));
        }
        // Admission reserves the positions of a turn, so the end of an admitted one fits.
        let outputs = u64::try_from(self.turn.outputs.len()).unwrap_or(u64::MAX);
        let end = received.turn.seq().checked_add(outputs).unwrap_or(RecordSeq::MAX);
        self.banks.with_working(|state| {
            let mut kernel = state.kernel();
            let kernel = kernel.get_mut();
            kernel.position = end;
            kernel.last_now = received.now;
        });
        Candidate {
            node: self,
            received: received.clone(),
            fault,
        }
    }
}

/// Whether `fact` can have put a position, an exposure or cash past its cap.
fn breach_cause(fact: &Fact) -> Option<BreachCause> {
    match fact {
        Fact::Data(DataFact::Accepted(_) | DataFact::Admitted(_)) => Some(BreachCause::Mark),
        Fact::Portfolio(_) => Some(BreachCause::Fill),
        Fact::Fee(_) => Some(BreachCause::Fee),
        Fact::Movement(_) | Fact::Conversion(_) => Some(BreachCause::Movement),
        Fact::Adoption(_) => Some(BreachCause::Adoption),
        Fact::Data(
            DataFact::Rejected(_) | DataFact::Refused(_) | DataFact::Quality(_) | DataFact::Recovered(_),
        )
        | Fact::Rejected(_)
        | Fact::RiskRefused { .. }
        | Fact::Breach { .. }
        | Fact::Order(_)
        | Fact::AccountingRefused(_)
        | Fact::BookReport(_)
        | Fact::BookDifference(_)
        | Fact::TimerScheduled(_)
        | Fact::TimerCancelled(_)
        | Fact::TimerRearmed(_)
        | Fact::Hold(_)
        | Fact::Command { .. }
        | Fact::Reconciliation { .. }
        | Fact::Finding(_)
        | Fact::Evidence(_)
        | Fact::Approval(_)
        | Fact::ApprovalRecheckFailed { .. }
        | Fact::Unplaced { .. }
        | Fact::VenueQuery(_)
        | Fact::ReportPending { .. }
        | Fact::Sweep { .. }
        | Fact::OperatorRefused { .. } => None,
    }
}

fn failure(code: Code) -> TurnError {
    TurnError {
        code,
        scope: Scope::Node,
        correlation: Correlation::default(),
    }
}

fn full(_: QueueFull) -> TurnError {
    failure(Code::CapacityReached)
}

impl<N: Chain + Partitions> Turn<N> {
    fn run(
        &mut self,
        received: &ReceivedInput,
        state: &mut NodeState<N>,
        engines: &mut impl Engines<N>,
    ) -> Result<(), TurnError> {
        self.staged.clear();
        self.outputs.clear();
        self.checked = false;
        self.unjudged = false;
        self.unassessed = None;
        self.mailbox
            .begin(received.turn, received.input.clone())
            .map_err(full)?;
        count_turn(state.kernel().get_mut(), &received.input);
        if let Input::Timer(fired) = received.input {
            self.fire(received.now, fired, state)?;
        }
        if let Input::Lifecycle(input) = received.input {
            self.lifecycle(input)?;
        }
        loop {
            self.drain(received, state, engines)?;
            if self.assess(received, state, engines)? {
                continue;
            }
            if self.apply_holds(received, state, engines)? {
                continue;
            }
            if !std::mem::take(&mut self.unjudged) {
                break;
            }
            self.judge(received, state, engines)?;
        }
        let mut staged = std::mem::take(&mut self.staged);
        let released = staged
            .drain(..)
            .flatten()
            .try_for_each(|command| self.output(received, Output::Command(command)));
        // Put the reserved storage back before looking at the result.
        self.staged = staged;
        released
    }

    /// Replace the failed turn's outputs with the reserved ones, without the ordinary queue.
    fn fault(&mut self, received: &ReceivedInput, error: TurnError, state: &mut NodeState<N>) {
        self.staged.clear();
        self.outputs.clear();
        count_turn(state.kernel().get_mut(), &received.input);
        if let Input::Timer(fired) = received.input
            && fired.scheduled_at <= received.now
        {
            // Otherwise the overdue timer would be selected and fail again. A refusal means no
            // armed timer matches this firing, so there is nothing that could be selected.
            let _ = state.kernel().get_mut().timers.suspend(fired);
        }
        let change = state
            .controls()
            .0
            .get_mut()
            .apply_fault_hold(error.code, received.now);
        let notice = Notice {
            hold_reason: None,
            source: Engine::Kernel,
            severity: Severity::Critical,
            code: error.code,
            scope: error.scope,
            correlation: error.correlation,
        };
        let reserved: [_; FAULT_OUTPUTS] = [
            Output::Notice(notice),
            Output::HoldRequest(HoldRequest::fault(error.code)),
            Output::Fact(Fact::Hold(change)),
        ];
        for (index, output) in (0..).zip(reserved) {
            self.outputs
                .push(OutputEnvelope::new(received.turn, index, output));
        }
    }

    /// A node that starts, stops, loses inbound deliveries or hears of a parked input asks
    /// controls for a node-wide halt.
    /// None of these holds expires.
    fn lifecycle(&mut self, input: LifecycleInput) -> Result<(), TurnError> {
        let reason = match input {
            LifecycleInput::Start => Reason::Startup,
            LifecycleInput::Stop => Reason::Shutdown,
            LifecycleInput::InputFault { code, .. } => {
                let notice = Notice {
                    hold_reason: None,
                    source: Engine::Kernel,
                    severity: Severity::Critical,
                    code,
                    scope: Scope::Node,
                    correlation: Correlation::default(),
                };
                self.mailbox.kernel_notice(notice).map_err(full)?;
                Reason::Fault(code)
            }
            LifecycleInput::IngressGap { .. } => Reason::IngressGap,
            LifecycleInput::DeliveryCheck { .. }
            | LifecycleInput::DeliveryFailed { .. }
            | LifecycleInput::ReportContinue { .. }
            | LifecycleInput::SweepContinue => return Ok(()),
        };
        let request = HoldRequest {
            source: Engine::Kernel,
            scope: Scope::Node,
            reason,
            restriction: Restriction::Halt,
        };
        self.mailbox.kernel_hold(request).map_err(full)
    }

    /// Consume the firing and add what the node itself has to say about it.
    fn fire(&mut self, now: Timestamp, fired: TimerFired, state: &mut NodeState<N>) -> Result<(), TurnError> {
        let mut kernel = state.kernel();
        let kernel = kernel.get_mut();
        kernel
            .timers
            .consume(fired, now)
            .map_err(|_| failure(Code::InvariantViolation))?;
        let lateness = i128::from(now.unix_nanos()).saturating_sub(fired.scheduled_at.unix_nanos().into());
        if u128::try_from(lateness).is_ok_and(|late| late > self.timer_late_after.as_nanos()) {
            let notice = Notice {
                hold_reason: None,
                source: Engine::Kernel,
                severity: Severity::Warning,
                code: Code::TimerLate,
                scope: Scope::Node,
                correlation: Correlation::default(),
            };
            self.mailbox.kernel_notice(notice).map_err(full)?;
        }
        if is_coverage_end(fired.timer_id, &kernel.calendars) {
            let request = HoldRequest {
                source: Engine::Kernel,
                scope: Scope::Node,
                reason: Reason::Fault(Code::CalendarUnavailable),
                restriction: Restriction::Halt,
            };
            self.mailbox.kernel_hold(request).map_err(full)?;
        }
        Ok(())
    }

    /// Apply an engine's request to the timers and publish what changed.
    fn timer(
        &mut self,
        now: Timestamp,
        request: TimerRequest,
        state: &mut NodeState<N>,
    ) -> Result<(), TurnError> {
        let mut kernel = state.kernel();
        let timers = &mut kernel.get_mut().timers;
        let changed = match request {
            TimerRequest::Rearm => return self.rearm(now, timers),
            TimerRequest::Schedule { id, deadline } => timers
                .schedule(id, deadline, now)
                .map(|armed| Some(Fact::TimerScheduled(armed))),
            TimerRequest::Cancel { id } => timers
                .cancel(id)
                .map(|cancelled| cancelled.map(Fact::TimerCancelled)),
        };
        let fact = match changed {
            Ok(fact) => fact,
            Err(TimerError::CapacityReached | TimerError::GenerationExhausted) => {
                return Err(failure(Code::CapacityReached));
            }
            // A past deadline or a suspended timer is an ordinary refusal.
            Err(_) => Some(Fact::Rejected(failure(Code::InvalidInput))),
        };
        match fact {
            Some(fact) => self.mailbox.kernel_fact(fact).map_err(full),
            None => Ok(()),
        }
    }

    /// Arm every suspended timer at the next instant after `now`: it fires once, however many
    /// deadlines it missed, and its owner goes on from there.
    fn rearm(&mut self, now: Timestamp, timers: &mut Timers) -> Result<(), TurnError> {
        let deadline = now.plus(Duration::from_nanos(1));
        // In the entries' order, not the heap's, so replay gives out the same generations.
        while let Some(entry) = timers.iter().filter(|entry| entry.suspended).min() {
            let armed = timers
                .rearm(entry.timer.timer_id, deadline, now)
                .map_err(|_| failure(Code::CapacityReached))?;
            self.mailbox
                .kernel_fact(Fact::TimerRearmed(armed))
                .map_err(full)?;
        }
        Ok(())
    }

    /// Deliver until the queue is empty, breadth first.
    fn drain(
        &mut self,
        received: &ReceivedInput,
        state: &mut NodeState<N>,
        engines: &mut impl Engines<N>,
    ) -> Result<(), TurnError> {
        while let Some(delivery) = self.mailbox.deliver() {
            match delivery.message {
                Message::Input(input) => {
                    if let Input::Venue(VenueFact::Execution(execution)) = &input {
                        self.fill(received, execution, state, engines)?;
                    }
                    let tag = Tag::of_input(&input);
                    self.publish(received, tag, Event::Input(&input), state, engines)?;
                }
                Message::Fact(fact) => {
                    self.unassessed = self.unassessed.or(breach_cause(&fact));
                    self.output(received, Output::Fact(fact))?;
                    if let Fact::Order(change) = &fact {
                        let (own, views) = state.strategy();
                        engines.disposition(received, change, own, views, self.mailbox.strategy())?;
                        self.refuse_overflow()?;
                    }
                    let tag = Tag::of_fact(&fact);
                    self.publish(received, tag, Event::Fact(&fact), state, engines)?;
                }
                Message::Intent(intent) => {
                    self.assess(received, state, engines)?;
                    let (own, views) = state.risk();
                    engines.check(received, intent, own, views, self.mailbox.risk())?;
                }
                Message::Passed(order) => {
                    self.unjudged = true;
                    let (own, views) = state.controls();
                    engines.clear(received, order, own, views, self.mailbox.controls())?;
                }
                Message::Cleared(order) => {
                    let (own, views) = state.execution();
                    engines.place(received, order, own, views, self.mailbox.execution())?;
                }
                Message::Command(command) => {
                    // At most one per message, so this stays within the reserved capacity.
                    self.staged.push(Some(command));
                    self.unjudged = true;
                }
                Message::StrategyRecord(record) => self.output(received, Output::StrategyRecord(record))?,
                Message::Notice(notice) => self.output(received, Output::Notice(notice))?,
                Message::HoldRequest(request) => self.output(received, Output::HoldRequest(request))?,
                Message::Timer(request) => self.timer(received.now, request, state)?,
            }
            self.refuse_overflow()?;
        }
        Ok(())
    }

    /// Have risk judge its limits, if something has changed their inputs; whether it did. The
    /// holds it asked for are applied at once: a later judgment of the turn sees them.
    fn assess(
        &mut self,
        received: &ReceivedInput,
        state: &mut NodeState<N>,
        engines: &mut impl Engines<N>,
    ) -> Result<bool, TurnError> {
        let Some(cause) = self.unassessed.take() else {
            return Ok(false);
        };
        let (own, views) = state.risk();
        engines.breaches(received, cause, own.read(), views, self.mailbox.risk())?;
        self.refuse_overflow()?;
        self.apply_holds(received, state, engines)?;
        Ok(true)
    }

    /// Execution's booking of one fill, then the accounting fact of what was booked.
    fn fill(
        &mut self,
        received: &ReceivedInput,
        execution: &Execution,
        state: &mut NodeState<N>,
        engines: &mut impl Engines<N>,
    ) -> Result<(), TurnError> {
        // Whatever is booked may change what the final check reads.
        self.unjudged = true;
        self.booked.clear();
        let (own, mut portfolio, views) = state.fill();
        let books = Books::new(portfolio.get_mut(), &mut self.booked, received.now);
        engines.fill(received, execution, own, books, views, self.mailbox.execution())?;
        if let Some(code) = self.booked.lost {
            return Err(failure(code));
        }
        let mut out = self.mailbox.portfolio();
        if let Some(change) = self.booked.change.take() {
            out.booked(change).map_err(full)?;
        }
        for change in self.booked.fees.drain(..) {
            out.fee(change).map_err(full)?;
        }
        if let Some((book, deadline)) = self.booked.timer.take() {
            out.fee_timer(book, deadline).map_err(full)?;
        }
        self.refuse_overflow()
    }

    fn publish(
        &mut self,
        received: &ReceivedInput,
        tag: Tag,
        event: Event<'_>,
        state: &mut NodeState<N>,
        engines: &mut impl Engines<N>,
    ) -> Result<(), TurnError> {
        for engine in self.subscriptions.engines(tag) {
            // Whatever a subscriber does may change what the final check reads.
            self.unjudged = true;
            match engine {
                // The node subscribes to nothing.
                Engine::Kernel => {}
                Engine::Validators => {
                    let out = self.mailbox.validators();
                    engines.validators(received, event, state.views(), out)?;
                }
                Engine::Data => {
                    let (own, views) = state.data();
                    engines.data(received, event, own, views, self.mailbox.data())?;
                }
                Engine::Strategy => {
                    match event {
                        Event::Fact(Fact::Data(DataFact::Rejected(_) | DataFact::Refused(_))) => continue,
                        Event::Input(Input::Timer(fired)) if !is_strategy_timer(fired.timer_id) => {
                            continue;
                        }
                        Event::Fact(Fact::TimerRearmed(armed)) if !is_strategy_timer(armed.timer_id) => {
                            continue;
                        }
                        Event::Input(_) | Event::Fact(_) => {}
                    }
                    self.barrier(received, state, engines)?;
                    let (own, views) = state.strategy();
                    engines.strategy(received, event, own, views, self.mailbox.strategy())?;
                }
                Engine::Risk => {
                    let (own, views) = state.risk();
                    engines.risk(received, event, own, views, self.mailbox.risk())?;
                }
                Engine::Controls => {
                    let (own, views) = state.controls();
                    engines.controls(received, event, own, views, self.mailbox.controls())?;
                }
                Engine::Execution => {
                    let (own, views) = state.execution();
                    engines.execution(received, event, own, views, self.mailbox.execution())?;
                }
                Engine::Portfolio => {
                    let (own, views) = state.portfolio();
                    engines.portfolio(received, event, own, views, self.mailbox.portfolio())?;
                }
            }
            self.refuse_overflow()?;
        }
        Ok(())
    }

    /// The first barrier, before a strategy call.
    fn barrier(
        &mut self,
        received: &ReceivedInput,
        state: &mut NodeState<N>,
        engines: &mut impl Engines<N>,
    ) -> Result<(), TurnError> {
        self.apply_holds(received, state, engines)?;
        if !self.checked {
            self.checked = true;
            let (own, views) = state.controls();
            engines.preventative(received, own, views, self.mailbox.controls())?;
            self.refuse_overflow()?;
            self.apply_holds(received, state, engines)?;
        }
        Ok(())
    }

    /// Whether there was a request to apply.
    fn apply_holds(
        &mut self,
        received: &ReceivedInput,
        state: &mut NodeState<N>,
        engines: &mut impl Engines<N>,
    ) -> Result<bool, TurnError> {
        let mut applied = false;
        while let Some(request) = self.mailbox.take_hold() {
            applied = true;
            self.unjudged = true;
            let (own, views) = state.controls();
            engines.apply_hold(received, request, own, views, self.mailbox.controls())?;
            self.refuse_overflow()?;
        }
        Ok(applied)
    }

    /// The second barrier: ask about every staged command that is not a cancel.
    fn judge(
        &mut self,
        received: &ReceivedInput,
        state: &mut NodeState<N>,
        engines: &mut impl Engines<N>,
    ) -> Result<(), TurnError> {
        let fault_code = state.views().controls.get().fault_hold();
        for slot in &mut self.staged {
            let Some(command) = slot.as_ref().filter(|command| !N::is_cancel(command)) else {
                continue;
            };
            let verdict = if let Some(code) = fault_code {
                Verdict::Refuse { code }
            } else {
                let (own, views) = state.controls();
                engines.permit(received, command, own.read(), views, self.mailbox.controls())?
            };
            if let Verdict::Refuse { code } = verdict {
                let command_id = N::command_id(command);
                *slot = None;
                let result = CommandResult::Refused(code);
                self.mailbox
                    .kernel_fact(Fact::Command { command_id, result })
                    .map_err(full)?;
            }
        }
        self.refuse_overflow()
    }

    fn refuse_overflow(&self) -> Result<(), TurnError> {
        if self.mailbox.overflowed() {
            return Err(failure(Code::CapacityReached));
        }
        Ok(())
    }

    fn output(&mut self, received: &ReceivedInput, output: Output<N::Command>) -> Result<(), TurnError> {
        if self.outputs.len() >= self.output_capacity {
            return Err(failure(Code::CapacityReached));
        }
        let index = u32::try_from(self.outputs.len()).map_err(|_| failure(Code::CapacityReached))?;
        self.outputs
            .push(OutputEnvelope::new(received.turn, index, output));
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "a test fails by panicking")]
mod tests {
    //! Timer suspension. Only the node writes its timers, so this test arms them from inside.

    use std::convert::Infallible;

    use clock::Timestamp;
    use market_data::SourceTag;
    use timers::{TimerFired, TimerId};

    use super::*;
    use crate::{HoldChange, TradingState};

    struct Empty;
    impl cache::State for Empty {
        type Config = ();
        type Error = Infallible;
        fn try_new((): &()) -> Result<Self, Infallible> {
            Ok(Self)
        }
        fn copy_from(&mut self, _: &Self) {}
    }

    struct Held(Option<Code>);
    impl cache::State for Held {
        type Config = ();
        type Error = Infallible;
        fn try_new((): &()) -> Result<Self, Infallible> {
            Ok(Self(None))
        }
        fn copy_from(&mut self, source: &Self) {
            self.0 = source.0;
        }
    }
    impl ControlsState for Held {
        fn apply_fault_hold(&mut self, code: Code, _: Timestamp) -> HoldChange {
            self.0 = Some(code);
            HoldChange {
                hold: HoldRequest::fault(code),
                placed: true,
                state: TradingState::Halted,
            }
        }
        fn fault_hold(&self) -> Option<Code> {
            self.0
        }
    }

    struct Plain;
    impl Chain for Plain {
        type Intent = ();
        type Passed = ();
        type Cleared = ();
        type Command = ();
        fn is_cancel((): &()) -> bool {
            false
        }
        fn command_id((): &()) -> ids::CommandId {
            ids::CommandId::new("command-1").unwrap()
        }
    }
    impl Partitions for Plain {
        type Data = Empty;
        type Strategy = Empty;
        type Risk = Empty;
        type Controls = Held;
        type Execution = Empty;
        type Portfolio = Empty;
    }

    struct Failing;
    #[rustfmt::skip]
    impl Engines<Plain> for Failing {
        fn data(&mut self, _: &ReceivedInput, _: Event<'_>, _: Write<'_, Empty>, _: DataViews<'_, Plain>,
            _: DataEmitter<'_, Plain>) -> Result<(), TurnError> {
            Err(failure(Code::InvariantViolation))
        }
        fn check(&mut self, _: &ReceivedInput, (): (), _: Write<'_, Empty>, _: RiskViews<'_, Plain>,
            _: RiskEmitter<'_, Plain>) -> Result<(), TurnError> {
            Ok(())
        }
        fn clear(&mut self, _: &ReceivedInput, (): (), _: Write<'_, Held>, _: ControlsViews<'_, Plain>,
            _: ControlsEmitter<'_, Plain>) -> Result<(), TurnError> {
            Ok(())
        }
        fn place(&mut self, _: &ReceivedInput, (): (), _: Write<'_, Empty>, _: ExecutionViews<'_, Plain>,
            _: ExecutionEmitter<'_, Plain>) -> Result<(), TurnError> {
            Ok(())
        }
        fn apply_hold(&mut self, _: &ReceivedInput, _: HoldRequest, _: Write<'_, Held>,
            _: ControlsViews<'_, Plain>, _: ControlsEmitter<'_, Plain>) -> Result<(), TurnError> {
            Ok(())
        }
        fn preventative(&mut self, _: &ReceivedInput, _: Write<'_, Held>, _: ControlsViews<'_, Plain>,
            _: ControlsEmitter<'_, Plain>) -> Result<(), TurnError> {
            Ok(())
        }
        fn permit(&mut self, _: &ReceivedInput, (): &(), _: Read<'_, Held>, _: ControlsViews<'_, Plain>,
            _: ControlsEmitter<'_, Plain>) -> Result<Verdict, TurnError> {
            Ok(Verdict::Permit)
        }
    }

    fn at(nanos: i64) -> Timestamp {
        Timestamp::from_unix_nanos(nanos)
    }

    /// A node whose timer table is full, with the two firings.
    fn armed() -> (Node<Plain>, TimerFired, TimerFired) {
        let mut subscriptions = Subscriptions::new();
        subscriptions.subscribe(Tag::TimerInput, Engine::Data).unwrap();
        let mut node = Node::<Plain>::try_new(NodeConfig {
            messages: 1,
            outputs: 1,
            timer_burst_limit: None,
            timer_late_after: Duration::from_secs(1),
            subscriptions,
            state: StateConfig {
                timers: 2,
                calendars: [].into(),
                data: (),
                strategy: (),
                risk: (),
                controls: (),
                execution: (),
                portfolio: (),
            },
        })
        .unwrap();
        node.banks.reset();
        let (first, second) = node.banks.with_working(|state| {
            let mut kernel = state.kernel();
            let timers = &mut kernel.get_mut().timers;
            let first = timers.schedule(TimerId::new(1), at(1), at(0)).unwrap();
            let second = timers.schedule(TimerId::new(2), at(2), at(0)).unwrap();
            (first, second)
        });
        node.banks.commit();
        (node, first, second)
    }

    fn firing(fired: TimerFired) -> ReceivedInput {
        ReceivedInput {
            turn: TurnId::new(RecordSeq::FIRST).unwrap(),
            now: at(5),
            source: SourceTag::new(1),
            source_key: None,
            input: Input::Timer(fired),
        }
    }

    fn next_due(node: &Node<Plain>) -> Option<TimerFired> {
        node.read(|state| state.get().views().kernel.get().timers.next_due(at(5)))
    }

    #[test]
    fn a_failed_timer_turn_suspends_that_firing_once_committed() {
        let (mut node, first, second) = armed();
        let received = firing(first);
        let _ = node.step(&received, &mut Failing);
        assert_eq!(next_due(&node), Some(first));

        let allocated = allocation_counter::measure(|| node.step(&received, &mut Failing).commit());
        assert_eq!(allocated.count_total, 0);
        assert_eq!(next_due(&node), Some(second));
        node.read(|state| {
            let views = state.get().views();
            assert_eq!(views.controls.get().fault_hold(), Some(Code::InvariantViolation));
            let timers = &views.kernel.get().timers;
            assert_eq!(timers.len(), 2);
            assert!(timers.iter().any(|entry| entry.suspended && entry.timer == first));
        });
    }

    #[test]
    fn a_failed_turn_for_a_stale_firing_leaves_the_timers_alone() {
        let (mut node, first, _) = armed();
        let stale = TimerFired {
            scheduled_at: at(3),
            ..first
        };
        node.step(&firing(stale), &mut Failing).commit();
        assert_eq!(next_due(&node), Some(first));
    }
}
