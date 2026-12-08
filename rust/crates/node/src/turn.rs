//! The ordinary turn: one input, its synchronous consequences and the two controls barriers.

#![expect(
    clippy::result_large_err,
    reason = "boxing would allocate; a turn error is fixed-size"
)]

use bus::{InvalidCapacity, QueueFull};
use cache::{Banks, Read, Write};
use ids::CommandId;

use crate::subscriptions::Frozen;
use crate::{
    Chain, Code, CommandResult, ControlsEmitter, ControlsViews, Correlation, DataEmitter, DataFact,
    DataViews, Engine, ExecutionEmitter, ExecutionViews, Fact, HoldRequest, Input, Mailbox, Message,
    NodeState, Output, OutputEnvelope, Partitions, PortfolioEmitter, PortfolioViews, ReceivedInput,
    RiskEmitter, RiskViews, Scope, StateConfig, StateError, StrategyEmitter, StrategyViews, Subscriptions,
    Tag, TurnError, ValidatorsEmitter, Views,
};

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
        command_id: CommandId,
        code: Code,
    },
}

/// Your engines, as the turn calls them. Each call gets the admitted input with its turn and
/// time, the engine's one write handle, read views of the other partitions and its emitter.
///
/// The methods named after an engine receive the events it subscribed to and do nothing unless
/// implemented. An error abandons the turn; an ordinary refusal is a fact, not an error.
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

    /// Second barrier: whether a staged command, other than a cancel, may leave.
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

/// The required start-up settings of a node. There are no defaults.
pub struct NodeConfig<N: Partitions> {
    /// The most messages one turn may append, its input included.
    pub messages: usize,
    /// The most outputs one turn may produce.
    pub outputs: usize,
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
    banks: Banks<NodeState<N>>,
    turn: Turn<N>,
}

struct Turn<N: Chain> {
    mailbox: Mailbox<N>,
    subscriptions: Frozen,
    /// Commands waiting for the second barrier, in the order execution emitted them.
    staged: Vec<Option<N::Command>>,
    outputs: Vec<OutputEnvelope<N::Command>>,
    output_capacity: usize,
    /// Whether controls has made its preventative check in this turn.
    checked: bool,
    /// Whether the staged commands have to be judged again.
    unjudged: bool,
}

/// A turn that ran to its end and is not installed yet. Drop it to discard it.
#[must_use = "a candidate that is not committed is discarded"]
pub struct Candidate<'a, N: Chain + Partitions> {
    node: &'a mut Node<N>,
}

impl<N: Chain + Partitions> Candidate<'_, N> {
    /// In journal order.
    #[must_use]
    pub fn outputs(&self) -> &[OutputEnvelope<N::Command>] {
        &self.node.turn.outputs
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
        outputs.try_reserve_exact(capacity).map_err(|_| refused)?;
        let mut staged = Vec::new();
        staged
            .try_reserve_exact(config.messages)
            .map_err(|_| InvalidCapacity::TooLarge {
                capacity: config.messages,
            })?;
        Ok(Self {
            banks: Banks::try_new(&config.state)?,
            turn: Turn {
                mailbox,
                subscriptions: config.subscriptions.freeze(),
                staged,
                outputs,
                output_capacity: capacity,
                checked: false,
                unjudged: false,
            },
        })
    }

    /// Observe the committed state.
    pub fn read<R>(&self, read: impl FnOnce(Read<'_, NodeState<N>>) -> R) -> R {
        self.banks.read(read)
    }

    /// Run one admitted input to completion against a copy of the committed state.
    ///
    /// On an error the turn has no outputs and cannot be committed.
    pub fn step(
        &mut self,
        received: &ReceivedInput,
        engines: &mut impl Engines<N>,
    ) -> Result<Candidate<'_, N>, TurnError> {
        self.banks.reset();
        let turn = &mut self.turn;
        self.banks
            .with_working(|state| turn.run(received, state, engines))?;
        Ok(Candidate { node: self })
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
        self.mailbox
            .begin(received.turn, received.input.clone())
            .map_err(full)?;
        loop {
            self.drain(received, state, engines)?;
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
                    let tag = Tag::of_input(&input);
                    self.publish(received, tag, Event::Input(&input), state, engines)?;
                }
                Message::Fact(fact) => {
                    self.output(received, Output::Fact(fact))?;
                    let tag = Tag::of_fact(&fact);
                    self.publish(received, tag, Event::Fact(&fact), state, engines)?;
                }
                Message::Intent(intent) => {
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
                Message::Notice(notice) => self.output(received, Output::Notice(notice))?,
                Message::HoldRequest(request) => self.output(received, Output::HoldRequest(request))?,
            }
            self.refuse_overflow()?;
        }
        Ok(())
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
                Engine::Validators => {
                    let out = self.mailbox.validators();
                    engines.validators(received, event, state.views(), out)?;
                }
                Engine::Data => {
                    let (own, views) = state.data();
                    engines.data(received, event, own, views, self.mailbox.data())?;
                }
                Engine::Strategy => {
                    if matches!(event, Event::Fact(Fact::Data(DataFact::Rejected(_)))) {
                        continue;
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
        for slot in &mut self.staged {
            let Some(command) = slot.as_ref().filter(|command| !N::is_cancel(command)) else {
                continue;
            };
            let (own, views) = state.controls();
            let verdict = engines.permit(received, command, own.read(), views, self.mailbox.controls())?;
            if let Verdict::Refuse { command_id, code } = verdict {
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
