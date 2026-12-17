//! The controls partition composed into a node: its detectors run on facts and timers, and what
//! they find stops commands that were already staged.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "tests fail by panicking and use small invented numbers"
)]

#[path = "../../controls-engine/tests/common/mod.rs"]
mod common;
#[allow(dead_code, reason = "shared with the data tests; this file uses some of it")]
#[path = "../../data-engine/tests/common/mod.rs"]
mod data;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use cache::{Read, State, Write};
use clock::Timestamp;
use controls_engine::{
    Config, Context, Control, ControlId, ControlType, ControlsState, Detector, DetectorFault, Fact as Seen,
    FactKind, Finding, Findings, Outcome, Register, Registration, ReleaseRule, Restriction, Severity,
    Trigger,
};
use data_engine::{DataState, Defects, Freshness, QualityChange, StreamKey, StreamKind};
use journal::{RecordSeq, TurnId};
use market_data::SourceTag;
use node::{
    Chain, Code, CommandResult, ControlsEmitter, ControlsViews, DataViews, DecisionCode, Engine, Engines,
    Event, EvidenceKind, ExecutionEmitter, ExecutionViews, Fact, HoldRequest, Input, MarketData, Node,
    NodeConfig, Output, Partitions, ReceivedInput, RiskEmitter, RiskViews, StateConfig, Subscriptions, Tag,
    TurnError, Verdict, controls_timer_owner,
};
use risk_engine::RiskScope;

struct Empty;
impl State for Empty {
    type Config = ();
    type Error = Infallible;
    fn try_new((): &()) -> Result<Self, Infallible> {
        Ok(Self)
    }
    fn copy_from(&mut self, _: &Self) {}
}

struct Fakes;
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
impl Partitions for Fakes {
    type Data = DataState;
    type Strategy = Empty;
    type Risk = Empty;
    type Controls = ControlsState;
    type Execution = Empty;
    type Portfolio = Empty;
}

/// Finds a stale stream on its first quality fact, clears it on later ones, and fails on its timer.
struct Probe;
impl Detector for Probe {
    fn name(&self) -> &str {
        "probe"
    }
    fn version(&self) -> u32 {
        3
    }
    fn evaluate(
        &self,
        _: &Context<'_>,
        fact: Seen<'_>,
        state: &mut [u8],
        out: &mut Findings<'_>,
    ) -> Result<(), DetectorFault> {
        match fact {
            Seen::Quality(change) => {
                let scope = RiskScope::Instrument(change.stream.instrument);
                if std::mem::replace(&mut state[0], 1) != 0 {
                    return out.push(Outcome::ConditionCleared { scope, reason: 4 });
                }
                out.push(Outcome::Found(Finding {
                    scope,
                    severity: Severity::Warning,
                    reason: 4,
                    restriction: Restriction::Halt,
                    observed: [None, None],
                    limit: None,
                    comparison: None,
                }))
            }
            Seen::Data(_) | Seen::Accounting(_) | Seen::Order(_) | Seen::Control(_) | Seen::Timer { .. } => {
                Err(DetectorFault)
            }
        }
    }
}

fn quality() -> QualityChange {
    QualityChange {
        stream: StreamKey {
            source: SourceTag::new(1),
            instrument: data::acme(),
            kind: StreamKind::Quote,
        },
        freshness: Freshness::Stale,
        defects: Defects::NONE,
        missing: None,
    }
}

/// Execution stages a command for each market input; controls hears of the same input afterwards
/// and judges the command at the final barrier.
struct Wiring;

fn fault<E>(_: E) -> TurnError {
    TurnError {
        code: Code::InvariantViolation,
        scope: node::Scope::Node,
        correlation: node::Correlation::default(),
    }
}

impl Engines<Fakes> for Wiring {
    fn execution(
        &mut self,
        _: &ReceivedInput,
        _: Event<'_>,
        _: Write<'_, Empty>,
        _: ExecutionViews<'_, Fakes>,
        mut out: ExecutionEmitter<'_, Fakes>,
    ) -> Result<(), TurnError> {
        out.command(()).map_err(fault)
    }

    fn controls(
        &mut self,
        received: &ReceivedInput,
        _: Event<'_>,
        mut state: Write<'_, ControlsState>,
        views: ControlsViews<'_, Fakes>,
        mut out: ControlsEmitter<'_, Fakes>,
    ) -> Result<(), TurnError> {
        let (state, data) = (state.get_mut(), views.data.get());
        if let Some(healthy) = node::audit_log_health(received, MONITOR) {
            state.audit_log(healthy, received.now, &mut out).map_err(fault)?;
        }
        match &received.input {
            Input::Timer(fired) => {
                let owner = controls_timer_owner(fired.timer_id).ok_or_else(|| fault(()))?;
                state
                    .fire_detector(owner, fired.scheduled_at, data, received.now, &mut out)
                    .map_err(fault)
            }
            Input::Market(MarketData::InstrumentRevision { .. }) => state
                .observe(Seen::Quality(&quality()), data, received.now, &mut out)
                .map_err(fault),
            Input::Market(_)
            | Input::Venue(_)
            | Input::Operator(_)
            | Input::Approval(_)
            | Input::Accounting(_)
            | Input::Lifecycle(_) => state.arm_detectors(data, received.now, &mut out).map_err(fault),
        }
    }

    fn data(
        &mut self,
        _: &ReceivedInput,
        _: Event<'_>,
        _: Write<'_, DataState>,
        _: DataViews<'_, Fakes>,
        _: node::DataEmitter<'_, Fakes>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn check(
        &mut self,
        _: &ReceivedInput,
        (): (),
        _: Write<'_, Empty>,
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
        _: Write<'_, Empty>,
        _: ExecutionViews<'_, Fakes>,
        _: ExecutionEmitter<'_, Fakes>,
    ) -> Result<(), TurnError> {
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
        state: Read<'_, ControlsState>,
        _: ControlsViews<'_, Fakes>,
        _: ControlsEmitter<'_, Fakes>,
    ) -> Result<Verdict, TurnError> {
        // The startup hold stands in this test, so only the detector's own scope is asked.
        let scope = RiskScope::Instrument(data::acme());
        let found = state.get().holds().any(|hold| hold.key.scope() == scope);
        Ok(if found {
            Verdict::Refuse {
                code: Code::TradingHalted,
            }
        } else {
            Verdict::Permit
        })
    }
}

fn node() -> Node<Fakes> {
    let mut register = common::controls();
    register.extend([20, 21].map(|id| Control {
        kind: ControlType::Detective,
        trigger: Trigger::Timer(Duration::from_nanos(10)),
        ..common::control(id)
    }));
    let controls = Config::new(
        Arc::new(Register::new(register).unwrap()),
        Arc::new(common::principals()),
        NonZeroUsize::new(4).unwrap(),
        &common::policies(&[1]),
    )
    .unwrap()
    .with_detectors(
        [(20, ReleaseRule::Operator), (21, ReleaseRule::Condition)]
            .map(|(id, release)| Registration {
                control: ControlId(id),
                implementation: "probe".to_owned(),
                scopes: vec![RiskScope::Node],
                subscriptions: vec![FactKind::Quality],
                parameters: BTreeMap::new(),
                state_schema_version: 1,
                restriction: Restriction::Halt,
                release,
                state_bytes: 1,
                max_findings: 1,
                price_comparison: None,
            })
            .into(),
        &[Arc::new(Probe)],
        Duration::from_nanos(5),
    )
    .unwrap();
    configured(controls, subscriptions())
}

fn subscriptions() -> Subscriptions {
    let mut subscriptions = Subscriptions::new();
    for tag in [Tag::MarketInput, Tag::TimerInput, Tag::VenueInput] {
        subscriptions.subscribe(tag, Engine::Controls).unwrap();
    }
    subscriptions
        .subscribe(Tag::MarketInput, Engine::Execution)
        .unwrap();
    subscriptions
}

fn configured(controls: Config, subscriptions: Subscriptions) -> Node<Fakes> {
    Node::try_new(NodeConfig {
        messages: 16,
        outputs: 16,
        timer_burst_limit: None,
        timer_late_after: Duration::from_secs(1),
        subscriptions,
        state: StateConfig {
            timers: 4,
            calendars: [].into(),
            data: data::config(),
            strategy: (),
            risk: (),
            controls,
            execution: (),
            portfolio: (),
        },
    })
    .unwrap()
}

fn received(seq: u64, now: i64, input: Input) -> ReceivedInput {
    ReceivedInput {
        turn: TurnId::new(RecordSeq::new(seq).unwrap()).unwrap(),
        now: Timestamp::from_unix_nanos(now),
        source: SourceTag::new(1),
        source_key: None,
        input,
    }
}

fn selected(revision: u32) -> Input {
    Input::Market(MarketData::InstrumentRevision {
        instrument: data::acme(),
        revision,
    })
}

#[test]
fn a_late_finding_stops_a_staged_command() {
    let mut node = node();
    let candidate = node.step(&received(1, 1, selected(1)), &mut Wiring);
    assert_eq!(candidate.fault(), None);
    let mut notices = Vec::new();
    let facts: Vec<Fact> = candidate
        .outputs()
        .iter()
        .filter_map(|envelope| match envelope.output() {
            Output::Fact(fact) => Some(*fact),
            Output::Notice(notice) => {
                notices.push(*notice);
                None
            }
            other @ (Output::Command(()) | Output::StrategyRecord(_) | Output::HoldRequest(_)) => {
                panic!("unexpected output {other:?}")
            }
        })
        .collect();
    assert_eq!(notices.len(), 2);
    // Each detector's finding, hold and evidence. Same reason and scope, yet two holds.
    for (control, found) in [(20, &facts[0..3]), (21, &facts[3..6])] {
        let reason = node::Reason::Finding {
            control,
            number: Some(4),
        };
        assert!(
            matches!(found[0], Fact::Finding(finding) if finding.control == control && finding.reason == Some(4))
        );
        assert!(matches!(found[1], Fact::Hold(change) if change.placed && change.hold.reason == reason));
        assert!(notices.iter().any(|notice| notice.code == Code::HoldPlaced
            && notice.hold_reason == Some(reason)
            && notice.severity == node::Severity::Critical));
        assert!(
            matches!(found[2], Fact::Evidence(record) if record.control == control
            && record.version == 3
            && record.cause == Some(reason)
            && record.kind == EvidenceKind::Finding
            && record.decision == DecisionCode::FindingRaised)
        );
    }
    assert!(matches!(
        facts[6],
        Fact::Command {
            result: CommandResult::Refused(Code::TradingHalted),
            ..
        }
    ));
    assert_eq!(facts.len(), 7);
    // The new fact and hold reason have a journal form that reads back.
    for fact in &facts {
        let text = serde_json::to_string(&node::OutputData::<()>::Fact(*fact)).unwrap();
        let read: node::OutputData<()> = serde_json::from_str(&text).unwrap();
        assert_eq!(read, node::OutputData::Fact(*fact));
    }
    // The facts are fixed-size and allocate nothing, in a turn that finds and refuses.
    let again = received(1, 1, selected(1));
    let counted = allocation_counter::measure(|| drop(node.step(&again, &mut Wiring)));
    assert_eq!(counted.count_total, 0);
}

#[test]
fn a_condition_release_is_published_with_its_evidence() {
    let mut node = node();
    node.step(&received(1, 1, selected(1)), &mut Wiring).commit();
    // The second revision clears what the first one found; only detector 21 releases by itself.
    let candidate = node.step(&received(100, 2, selected(2)), &mut Wiring);
    assert_eq!(candidate.fault(), None);
    let released: Vec<Fact> = candidate
        .outputs()
        .iter()
        .filter_map(|envelope| match envelope.output() {
            Output::Fact(fact @ (Fact::Hold(_) | Fact::Evidence(_))) => Some(*fact),
            Output::Fact(_)
            | Output::Command(())
            | Output::Notice(_)
            | Output::StrategyRecord(_)
            | Output::HoldRequest(_) => None,
        })
        .collect();
    let reason = node::Reason::Finding {
        control: 21,
        number: Some(4),
    };
    let notices: Vec<_> = candidate
        .outputs()
        .iter()
        .filter_map(|envelope| match envelope.output() {
            Output::Notice(notice) => Some(*notice),
            Output::Fact(_) | Output::Command(()) | Output::StrategyRecord(_) | Output::HoldRequest(_) => {
                None
            }
        })
        .collect();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].code, Code::HoldReleased);
    assert_eq!(notices[0].hold_reason, Some(reason));
    assert_eq!(notices[0].severity, node::Severity::Info);
    assert!(matches!(released[0], Fact::Hold(change) if !change.placed && change.hold.reason == reason));
    assert!(
        matches!(released[1], Fact::Evidence(record) if record.control == 21
        && record.version == 3
        && record.cause == Some(reason)
        && record.kind == EvidenceKind::Release
        && record.decision == DecisionCode::ConditionCleared)
    );
    assert_eq!(released.len(), 2);
    for fact in &released {
        let text = serde_json::to_string(&node::OutputData::<()>::Fact(*fact)).unwrap();
        let read: node::OutputData<()> = serde_json::from_str(&text).unwrap();
        assert_eq!(read, node::OutputData::Fact(*fact));
    }
}

#[test]
fn a_detectors_timer_is_armed_and_its_failure_halts_the_node() {
    let mut node = node();
    let start = Input::Venue(node::VenueFact::SessionStatus {
        venue: ids::VenueId::new("XTST").unwrap(),
        connected: true,
    });
    let candidate = node.step(&received(1, 1, start), &mut Wiring);
    assert_eq!(candidate.fault(), None);
    let next = candidate.turn().seq().checked_add(10).unwrap().get();
    candidate.commit();
    let node::Selection::Timer(fired) = node.select(Timestamp::from_unix_nanos(11), false) else {
        panic!("the detector's timer is due")
    };
    assert_eq!(controls_timer_owner(fired.timer_id), Some(ControlId(20)));
    // The probe fails on its timer: the turn is not applied and the kernel halts.
    let candidate = node.step(&received(next, 11, Input::Timer(fired)), &mut Wiring);
    assert!(candidate.fault().is_some());
    candidate.commit();
    node.read(|state| {
        let views = state.get().views();
        let controls = views.controls.get();
        assert!(node::ControlsState::fault_hold(controls).is_some());
    });
}

#[test]
fn only_the_monitors_own_reading_is_the_audit_logs_health() {
    let reading = |source, venue: &str| {
        let mut received = received(
            1,
            1,
            Input::Venue(node::VenueFact::SessionStatus {
                venue: ids::VenueId::new(venue).unwrap(),
                connected: false,
            }),
        );
        received.source = SourceTag::new(source);
        node::audit_log_health(&received, SourceTag::new(9))
    };
    assert_eq!(reading(9, node::AUDIT_LOG_VENUE), Some(false));
    assert_eq!(reading(1, node::AUDIT_LOG_VENUE), None);
    assert_eq!(reading(9, "XTST"), None);
}

/// The source tag the composition binds to the audit log's monitor.
const MONITOR: SourceTag = SourceTag::new(9);

#[test]
fn a_node_with_the_least_controls_enforces_the_audit_logs_hold() {
    // No detector, no setting of the hold: only the register's mandatory controls.
    let controls = Config::new(
        Arc::new(Register::new(common::controls()).unwrap()),
        Arc::new(common::principals()),
        NonZeroUsize::new(4).unwrap(),
        &common::policies(&[1]),
    )
    .unwrap();
    let mut node = configured(controls, subscriptions());
    let mut audit_held = |seq, source, healthy| {
        let mut received = received(
            seq,
            1,
            Input::Venue(node::VenueFact::SessionStatus {
                venue: ids::VenueId::new(node::AUDIT_LOG_VENUE).unwrap(),
                connected: healthy,
            }),
        );
        received.source = source;
        let candidate = node.step(&received, &mut Wiring);
        assert_eq!(candidate.fault(), None);
        candidate.commit();
        node.read(|state| {
            let views = state.get().views();
            views
                .controls
                .get()
                .holds()
                .any(|hold| hold.key.reason() == controls_engine::Reason::AuditLog)
        })
    };
    assert!(!audit_held(1, SourceTag::new(1), false));
    assert!(audit_held(10, MONITOR, false));
    // Only the monitor's own reading lifts it.
    assert!(audit_held(20, SourceTag::new(1), true));
    assert!(!audit_held(30, MONITOR, true));
}
