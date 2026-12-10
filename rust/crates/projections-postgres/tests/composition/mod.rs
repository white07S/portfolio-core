//! A sample composition of the audit log's hold: controls' own state is the node's controls
//! partition, it is subscribed to venue inputs and takes the monitor's readings.

use std::time::Duration;

use cache::Write;
use clock::Timestamp;
use controls_engine::{ControlsState, Reason};
use journal::{RecordSeq, TurnId};
use node::{
    Chain, ControlsEmitter, ControlsViews, Engine, Engines, Event, ExecutionEmitter, ExecutionViews,
    HoldRequest, Input, Node, NodeConfig, Partitions, ReceivedInput, RiskEmitter, RiskViews, SourceTag,
    StateConfig, Subscriptions, Tag, TurnError, Verdict,
};

use super::controls_fixtures;
use super::script::Nothing;

struct Fakes;

impl Partitions for Fakes {
    type Data = Nothing;
    type Strategy = Nothing;
    type Risk = Nothing;
    type Controls = ControlsState;
    type Execution = Nothing;
    type Portfolio = Nothing;
}

impl Chain for Fakes {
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

/// The source tag this composition binds to the monitor.
struct Wiring(SourceTag);

impl Engines<Fakes> for Wiring {
    fn controls(
        &mut self,
        received: &ReceivedInput,
        _: Event<'_>,
        mut state: Write<'_, ControlsState>,
        _: ControlsViews<'_, Fakes>,
        mut out: ControlsEmitter<'_, Fakes>,
    ) -> Result<(), TurnError> {
        if let Some(healthy) = node::audit_log_health(received, self.0) {
            state
                .get_mut()
                .audit_log(healthy, received.now, &mut out)
                .unwrap();
        }
        Ok(())
    }

    fn apply_hold(
        &mut self,
        _: &ReceivedInput,
        _: HoldRequest,
        _: Write<'_, ControlsState>,
        _: ControlsViews<'_, Fakes>,
        _: ControlsEmitter<'_, Fakes>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn check(
        &mut self,
        _: &ReceivedInput,
        (): (),
        _: Write<'_, Nothing>,
        _: RiskViews<'_, Fakes>,
        _: RiskEmitter<'_, Fakes>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn clear(
        &mut self,
        _: &ReceivedInput,
        (): (),
        _: Write<'_, ControlsState>,
        _: ControlsViews<'_, Fakes>,
        _: ControlsEmitter<'_, Fakes>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn place(
        &mut self,
        _: &ReceivedInput,
        (): (),
        _: Write<'_, Nothing>,
        _: ExecutionViews<'_, Fakes>,
        _: ExecutionEmitter<'_, Fakes>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn preventative(
        &mut self,
        _: &ReceivedInput,
        _: Write<'_, ControlsState>,
        _: ControlsViews<'_, Fakes>,
        _: ControlsEmitter<'_, Fakes>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn permit(
        &mut self,
        _: &ReceivedInput,
        (): &(),
        _: cache::Read<'_, ControlsState>,
        _: ControlsViews<'_, Fakes>,
        _: ControlsEmitter<'_, Fakes>,
    ) -> Result<Verdict, TurnError> {
        Ok(Verdict::Permit)
    }
}

pub(crate) struct Composed {
    node: Node<Fakes>,
    wiring: Wiring,
    next: RecordSeq,
}

impl Composed {
    pub(crate) fn new(monitor: SourceTag) -> Self {
        let mut subscriptions = Subscriptions::new();
        subscriptions
            .subscribe(Tag::VenueInput, Engine::Controls)
            .unwrap();
        let node = Node::try_new(NodeConfig {
            messages: 16,
            outputs: 8,
            timer_burst_limit: None,
            timer_late_after: Duration::from_secs(1),
            subscriptions,
            state: StateConfig {
                timers: 1,
                calendars: [].into(),
                data: (),
                strategy: (),
                risk: (),
                controls: controls_fixtures::config(2),
                execution: (),
                portfolio: (),
            },
        })
        .unwrap();
        Self {
            node,
            wiring: Wiring(monitor),
            next: RecordSeq::BEFORE_FIRST.next().unwrap(),
        }
    }

    /// One turn of the node on `input`.
    pub(crate) fn take(&mut self, source: SourceTag, input: Input) {
        let received = ReceivedInput {
            turn: TurnId::new(self.next).unwrap(),
            now: Timestamp::from_unix_nanos(1),
            source,
            source_key: None,
            input,
        };
        let candidate = self.node.step(&received, &mut self.wiring);
        assert_eq!(candidate.fault(), None);
        // Room for the turn's own records.
        self.next = candidate.turn().seq().checked_add(16).unwrap();
        candidate.commit();
    }

    pub(crate) fn audit_held(&self) -> bool {
        self.node.read(|state| {
            let views = state.get().views();
            views
                .controls
                .get()
                .holds()
                .any(|hold| hold.key.reason() == Reason::AuditLog)
        })
    }
}
