//! A node whose controls publish every record the audit log holds, run live and again from the
//! recorded inputs.

use std::time::Duration;

use cache::{State, Write};
use clock::Timestamp;
use ids::{CommandId, InstrumentId, PrincipalTag};
use journal::test_support::{MANIFEST, STREAM};
use journal::{RecordSeq, TurnId};
use node::{
    Approval, ApprovalFact, ApprovalStatus, Chain, Code, ControlsEmitter, ControlsState, ControlsViews,
    Correlation, DecisionCode, Durable, Engine, Engines, Event, Evidence, EvidenceKind, ExecutionEmitter,
    ExecutionViews, Finding, HoldChange, HoldRequest, Input, LifecycleInput, MarketData, Node, NodeConfig,
    OperatorCommand, OperatorInput, Partitions, Persist, ReceivedInput, Recorder, Restriction, RiskEmitter,
    RiskViews, Scope, Severity, SourceTag, StateConfig, StateRefused, Subscriptions, Tag, TradingState,
    TurnError, Verdict, received_input,
};

use super::{DurableTurn, scope};

/// The scripted engines keep nothing.
pub(crate) struct Nothing;

impl State for Nothing {
    type Config = ();
    type Error = std::convert::Infallible;
    fn try_new((): &()) -> Result<Self, Self::Error> {
        Ok(Self)
    }
    fn copy_from(&mut self, _: &Self) {}
}

impl Persist for Nothing {
    type Data = ();
    fn empty_data(&self) {}
    fn save(&self, (): &mut ()) {}
    fn restore(&mut self, (): &()) -> Result<(), StateRefused> {
        Ok(())
    }
}

impl ControlsState for Nothing {
    fn apply_fault_hold(&mut self, code: Code, _: Timestamp) -> HoldChange {
        HoldChange {
            hold: HoldRequest::fault(code),
            placed: true,
            state: TradingState::Halted,
        }
    }
    fn fault_hold(&self) -> Option<Code> {
        None
    }
}

struct Script;

impl Partitions for Script {
    type Data = Nothing;
    type Strategy = Nothing;
    type Risk = Nothing;
    type Controls = Nothing;
    type Execution = Nothing;
    type Portfolio = Nothing;
}

impl Chain for Script {
    type Intent = ();
    type Passed = ();
    type Cleared = ();
    type Command = ();
    fn is_cancel((): &()) -> bool {
        false
    }
    fn command_id((): &()) -> CommandId {
        CommandId::new("command-1").unwrap()
    }
}

impl Durable for Script {
    type CommandData = serde_json::Value;
    fn command_data((): &()) -> serde_json::Value {
        serde_json::Value::Null
    }
}

struct Publishing;

impl Engines<Script> for Publishing {
    fn controls(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        _: Write<'_, Nothing>,
        _: ControlsViews<'_, Script>,
        mut out: ControlsEmitter<'_, Script>,
    ) -> Result<(), TurnError> {
        let evidence = |kind, decision| Evidence {
            kind,
            control: 1,
            version: 1,
            phase: None,
            scope: Scope::Node,
            cause: None,
            decision,
            permission_epoch: 1,
            rule_version: None,
            reference_revision: None,
            at: received.now,
        };
        match event {
            Event::Input(Input::Operator(_)) => {
                out.hold_changed(HoldChange {
                    hold: HoldRequest::fault(Code::InvalidInput),
                    placed: true,
                    state: TradingState::Halted,
                })
                .unwrap();
                out.notice(
                    Severity::Warning,
                    Code::InvalidInput,
                    Scope::Node,
                    Correlation::default(),
                )
                .unwrap();
            }
            Event::Input(Input::Market(_)) => {
                out.found(Finding {
                    id: 1,
                    control: 1,
                    version: 1,
                    scope: Scope::Node,
                    severity: Severity::Critical,
                    reason: Some(1),
                    restriction: Restriction::Halt,
                    observed: [None, None],
                    limit: None,
                    comparison: None,
                })
                .unwrap();
                out.evidence(evidence(EvidenceKind::Refusal, DecisionCode::Held))
                    .unwrap();
            }
            Event::Input(Input::Approval(approval)) => {
                out.approval_changed(ApprovalFact {
                    request_id: approval.request_id,
                    scope: approval.scope,
                    order: None,
                    status: ApprovalStatus::Approved,
                    epoch: 1,
                    expires_at: approval.expires_at,
                })
                .unwrap();
                // A pass is not a record of the audit log.
                out.evidence(evidence(EvidenceKind::Pass, DecisionCode::Permitted))
                    .unwrap();
            }
            Event::Input(_) | Event::Fact(_) => {}
        }
        Ok(())
    }

    fn apply_hold(
        &mut self,
        _: &ReceivedInput,
        hold: HoldRequest,
        _: Write<'_, Nothing>,
        _: ControlsViews<'_, Script>,
        mut out: ControlsEmitter<'_, Script>,
    ) -> Result<(), TurnError> {
        out.hold_changed(HoldChange {
            hold,
            placed: true,
            state: TradingState::Halted,
        })
        .unwrap();
        Ok(())
    }

    fn check(
        &mut self,
        _: &ReceivedInput,
        (): (),
        _: Write<'_, Nothing>,
        _: RiskViews<'_, Script>,
        _: RiskEmitter<'_, Script>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn clear(
        &mut self,
        _: &ReceivedInput,
        (): (),
        _: Write<'_, Nothing>,
        _: ControlsViews<'_, Script>,
        _: ControlsEmitter<'_, Script>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn place(
        &mut self,
        _: &ReceivedInput,
        (): (),
        _: Write<'_, Nothing>,
        _: ExecutionViews<'_, Script>,
        _: ExecutionEmitter<'_, Script>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn preventative(
        &mut self,
        _: &ReceivedInput,
        _: Write<'_, Nothing>,
        _: ControlsViews<'_, Script>,
        _: ControlsEmitter<'_, Script>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn permit(
        &mut self,
        _: &ReceivedInput,
        (): &(),
        _: cache::Read<'_, Nothing>,
        _: ControlsViews<'_, Script>,
        _: ControlsEmitter<'_, Script>,
    ) -> Result<Verdict, TurnError> {
        Ok(Verdict::Permit)
    }
}

/// A node from its start, and the recorder of its turns.
fn start() -> (Node<Script>, Recorder<Script>) {
    let mut subscriptions = Subscriptions::new();
    for tag in [Tag::MarketInput, Tag::OperatorInput, Tag::ApprovalInput] {
        subscriptions.subscribe(tag, Engine::Controls).unwrap();
    }
    let node = Node::try_new(NodeConfig {
        messages: 16,
        outputs: 4,
        timer_burst_limit: None,
        timer_late_after: Duration::from_secs(1),
        subscriptions,
        state: StateConfig {
            timers: 1,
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
    let recorder = Recorder::try_new(&node, STREAM, MANIFEST, SourceTag::new(0)).unwrap();
    (node, recorder)
}

fn step(node: &mut Node<Script>, recorder: &mut Recorder<Script>, received: &ReceivedInput) -> DurableTurn {
    let candidate = node.step(received, &mut Publishing);
    assert_eq!(candidate.fault(), None);
    let turn = recorder.record(&candidate).unwrap();
    candidate.commit();
    let stored = turn.clone();
    recorder.recycle(turn);
    stored
}

/// The turns of a live run.
pub(crate) fn live() -> Vec<DurableTurn> {
    let inputs = [
        Input::Lifecycle(LifecycleInput::Start),
        Input::Operator(OperatorInput {
            command_id: CommandId::new("command-1").unwrap(),
            principal: PrincipalTag(3),
            expires_at: clock::Timestamp::from_unix_nanos(3_000_000_000_000),
            command: OperatorCommand::Halt { scope: Scope::Node },
        }),
        Input::Market(MarketData::InstrumentRevision {
            instrument: InstrumentId::new("ACME").unwrap(),
            revision: 1,
        }),
        Input::Approval(Approval {
            request_id: CommandId::new("command-2").unwrap(),
            approved: true,
            scope: Scope::Account(scope()),
            principal: PrincipalTag(4),
            expires_at: Timestamp::from_unix_nanos(1_000),
        }),
    ];
    let (mut node, mut recorder) = start();
    let mut position = RecordSeq::BEFORE_FIRST;
    let mut turns = Vec::new();
    for (now, input) in (100..).zip(inputs) {
        let received = ReceivedInput {
            turn: TurnId::new(position.next().unwrap()).unwrap(),
            now: Timestamp::from_unix_nanos(now),
            source: SourceTag::new(7),
            source_key: None,
            input,
        };
        let turn = step(&mut node, &mut recorder, &received);
        position = turn.footer().end;
        turns.push(turn);
    }
    turns
}

/// The turns a fresh node makes of the recorded inputs; no recorded output is reused.
pub(crate) fn replayed(recorded: &[DurableTurn]) -> Vec<DurableTurn> {
    let (mut node, mut recorder) = start();
    recorded
        .iter()
        .map(|turn| {
            let received = received_input(turn.input()).unwrap();
            step(&mut node, &mut recorder, &received)
        })
        .collect()
}
