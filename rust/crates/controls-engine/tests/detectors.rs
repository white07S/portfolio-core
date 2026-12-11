#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "tests fail by panicking and use small invented numbers"
)]

mod common;
#[allow(dead_code, reason = "shared with the data tests; this file uses some of it")]
#[path = "../../data-engine/tests/common/mod.rs"]
mod data;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use cache::State;
use clock::Timestamp;
use common::{at, control, instrument, policies, principals};
use controls_engine::{
    ApprovalRecord, Config, Context, Control, ControlId, ControlType, ControlsState, Detector, DetectorFault,
    Evidence, EvidenceKind, Fact, FactKind, Finding, FindingRecord, Findings, HoldChange, InvalidDetector,
    Outcome, Output, Reason, Register, Registration, ReleaseRule, Restriction, RunResult, Severity, Source,
    Trigger, WatchError,
};
use data_engine::DataState;
use risk_engine::RiskScope;

/// Finds or clears according to the byte its parameters name, and counts its calls in its state.
struct Probe;

fn finding(scope: RiskScope, restriction: Restriction) -> Outcome {
    Outcome::Found(Finding {
        scope,
        severity: Severity::Critical,
        reason: 3,
        restriction,
        observed: [None, None],
        limit: None,
        comparison: None,
    })
}

impl Detector for Probe {
    fn name(&self) -> &str {
        "probe"
    }

    fn version(&self) -> u32 {
        3
    }

    fn evaluate(
        &self,
        context: &Context<'_>,
        fact: Fact<'_>,
        state: &mut [u8],
        out: &mut Findings<'_>,
    ) -> Result<(), DetectorFault> {
        state[0] += 1;
        let scope = RiskScope::Instrument(instrument("ACME"));
        let script = context.parameters.get("script").map(String::as_str);
        match script {
            Some("fail") => Err(DetectorFault),
            Some("outside") => out.push(finding(RiskScope::Node, Restriction::Halt)),
            Some("flood") => {
                // Ignoring the refusal does not hide it.
                for _ in 0..3 {
                    let _ = out.push(finding(scope, Restriction::ReduceOnly));
                }
                Ok(())
            }
            // The first call finds, later ones clear.
            _ if state[0] == 1 => out.push(finding(scope, Restriction::ReduceOnly)),
            _ => {
                let _ = fact;
                out.push(Outcome::ConditionCleared { scope, reason: 3 })
            }
        }
    }
}

#[derive(Default)]
struct Sink {
    findings: Vec<FindingRecord>,
    holds: Vec<(HoldChange, Evidence)>,
    timers: Vec<(ControlId, Timestamp)>,
}

impl Output for Sink {
    type Error = Infallible;
    fn finding(&mut self, record: FindingRecord) -> Result<(), Infallible> {
        self.findings.push(record);
        Ok(())
    }
    fn approval(&mut self, _: ApprovalRecord, _: Evidence) -> Result<(), Infallible> {
        Ok(())
    }
    fn refused(&mut self, _: Evidence) -> Result<(), Infallible> {
        Ok(())
    }
    fn hold_changed(&mut self, change: HoldChange, evidence: Evidence) -> Result<(), Infallible> {
        self.holds.push((change, evidence));
        Ok(())
    }
    fn schedule_timer(&mut self, control: ControlId, deadline: Timestamp) -> Result<(), Infallible> {
        self.timers.push((control, deadline));
        Ok(())
    }
}

fn entry(id: u32) -> Control {
    Control {
        kind: ControlType::Detective,
        trigger: Trigger::Timer(Duration::from_secs(10)),
        ..control(id)
    }
}

fn registration(id: u32, script: &str, release: ReleaseRule) -> Registration {
    Registration {
        control: ControlId(id),
        implementation: "probe".to_owned(),
        scopes: vec![RiskScope::Instrument(instrument("ACME"))],
        subscriptions: vec![FactKind::Order, FactKind::Control],
        parameters: BTreeMap::from([("script".to_owned(), script.to_owned())]),
        state_schema_version: 1,
        restriction: Restriction::Halt,
        release,
        state_bytes: 4,
        max_findings: 2,
        price_comparison: None,
    }
}

fn base() -> Config {
    let mut list = common::controls();
    list.extend([entry(20), entry(21)]);
    Config::new(
        Arc::new(Register::new(list).unwrap()),
        Arc::new(principals()),
        NonZeroUsize::new(4).unwrap(),
        &policies(&[1]),
    )
    .unwrap()
}

fn with(registrations: Vec<Registration>) -> Result<Config, InvalidDetector> {
    base().with_detectors(registrations, &[Arc::new(Probe)], Duration::from_secs(1))
}

fn state(registrations: Vec<Registration>) -> ControlsState {
    ControlsState::try_new(&with(registrations).unwrap()).unwrap()
}

fn data() -> DataState {
    DataState::try_new(&data::config()).unwrap()
}

fn control_fact(state: &ControlsState) -> controls_engine::Hold {
    *state.holds().next().unwrap()
}

#[test]
fn registrations_are_refused_unless_register_and_implementation_agree() {
    let one = |edit: fn(&mut Registration)| {
        let mut registration = registration(20, "", ReleaseRule::Condition);
        edit(&mut registration);
        with(vec![registration]).map(|_| ())
    };
    assert_eq!(
        one(|r| r.control = ControlId(4)),
        Err(InvalidDetector::NotRegistered(ControlId(4)))
    );
    assert_eq!(
        one(|r| r.implementation = "other".to_owned()),
        Err(InvalidDetector::NoImplementation(ControlId(20)))
    );
    assert_eq!(
        one(|r| r.scopes.clear()),
        Err(InvalidDetector::Incomplete(ControlId(20)))
    );
    assert_eq!(
        one(|r| r.max_findings = 0),
        Err(InvalidDetector::Incomplete(ControlId(20)))
    );
    let twice = registration(20, "", ReleaseRule::Condition);
    assert_eq!(
        with(vec![twice.clone(), twice]).map(|_| ()),
        Err(InvalidDetector::Duplicate(ControlId(20)))
    );
}

#[test]
fn detectors_run_in_id_order_and_controls_owns_their_holds() {
    let mut state = state(vec![
        registration(21, "", ReleaseRule::Operator),
        registration(20, "", ReleaseRule::Condition),
    ]);
    let (data, mut sink) = (data(), Sink::default());
    let startup = control_fact(&state);
    state
        .observe(Fact::Control(&startup), &data, at(2), &mut sink)
        .unwrap();
    let order: Vec<_> = sink.findings.iter().map(|record| record.control).collect();
    assert_eq!(order, [ControlId(20), ControlId(21)]);
    assert_eq!(sink.holds.len(), 2);
    assert_eq!(sink.holds[0].1.kind, EvidenceKind::Finding);
    assert_eq!(sink.holds[0].0.hold.key.source(), Source::Control(ControlId(20)));
    assert_eq!(sink.holds[0].0.hold.key.reason(), Reason::Finding(3));
    assert_eq!(
        state.last_run(ControlId(20)).unwrap().result,
        Some(RunResult::Finding)
    );

    // Cleared: only the condition hold goes; the operator's stays and no pass is claimed for it.
    sink.holds.clear();
    state
        .observe(Fact::Control(&startup), &data, at(3), &mut sink)
        .unwrap();
    assert_eq!(sink.holds.len(), 1);
    assert_eq!(sink.holds[0].1.kind, EvidenceKind::Release);
    assert_eq!(sink.holds[0].0.hold.key.source(), Source::Control(ControlId(20)));
    assert_eq!(
        state.last_run(ControlId(20)).unwrap().result,
        Some(RunResult::Pass)
    );
    assert_eq!(
        state.last_run(ControlId(21)).unwrap().result,
        Some(RunResult::Finding)
    );
    assert_eq!(state.holds().count(), 2);
}

#[test]
fn a_repeat_updates_the_hold_and_each_occurrence_is_published() {
    let mut registration = registration(20, "", ReleaseRule::Condition);
    registration.max_findings = 3;
    registration
        .parameters
        .insert("script".to_owned(), "flood".to_owned());
    let mut state = state(vec![registration]);
    let (data, mut sink) = (data(), Sink::default());
    let startup = control_fact(&state);
    state
        .observe(Fact::Control(&startup), &data, at(2), &mut sink)
        .unwrap();
    assert_eq!(sink.findings.len(), 3);
    let ids: Vec<_> = sink.findings.iter().map(|record| record.id.0).collect();
    assert_eq!(ids, [0, 1, 2]);
    assert_eq!(sink.holds.last().unwrap().0.hold.occurrences, 3);
    assert_eq!(state.holds().count(), 2);
}

#[test]
fn a_detector_that_fails_or_oversteps_fails_the_turn() {
    for (script, expected) in [
        ("fail", WatchError::Fault(ControlId(20))),
        ("flood", WatchError::Fault(ControlId(20))),
        ("outside", WatchError::NotAllowed(ControlId(20))),
    ] {
        let mut state = state(vec![registration(20, script, ReleaseRule::Condition)]);
        let startup = control_fact(&state);
        let result = state.observe(Fact::Control(&startup), &data(), at(2), &mut Sink::default());
        assert_eq!(result, Err(expected), "{script}");
    }
}

#[test]
fn timers_are_owned_rearmed_and_lateness_halts() {
    let mut state = state(vec![registration(20, "", ReleaseRule::Condition)]);
    let (data, mut sink) = (data(), Sink::default());
    state.arm_detectors(&data, at(100), &mut sink).unwrap();
    state.arm_detectors(&data, at(101), &mut sink).unwrap();
    assert_eq!(sink.timers, [(ControlId(20), at(110))]);

    // Armed again after a failed turn: only the new firing is accepted.
    state.timer_rearmed(ControlId(20), false, at(105));
    assert_eq!(
        state.fire_detector(ControlId(20), at(110), &data, at(110), &mut sink),
        Err(WatchError::UnknownTimer)
    );
    state.timer_rearmed(ControlId(20), false, at(110));
    assert_eq!(
        state.fire_detector(ControlId(20), at(109), &data, at(110), &mut sink),
        Err(WatchError::UnknownTimer)
    );
    assert_eq!(
        state.fire_detector(ControlId(21), at(110), &data, at(110), &mut sink),
        Err(WatchError::Unregistered)
    );
    // On the lateness limit: no halt.
    state
        .fire_detector(ControlId(20), at(110), &data, at(111), &mut sink)
        .unwrap();
    assert_eq!(sink.timers.last(), Some(&(ControlId(20), at(121))));
    assert!(
        sink.findings
            .iter()
            .all(|record| record.cause != Reason::TimerLate)
    );
    assert!(
        sink.holds
            .iter()
            .all(|(change, _)| change.hold.key.reason() != Reason::TimerLate)
    );
    state
        .fire_detector(ControlId(20), at(121), &data, at(123), &mut sink)
        .unwrap();
    let late = state
        .holds()
        .find(|hold| hold.key.reason() == Reason::TimerLate)
        .unwrap();
    assert_eq!(
        (late.restriction, late.release, late.key.scope()),
        (Restriction::Halt, ReleaseRule::Operator, RiskScope::Node)
    );
    // The lateness is a finding with its own occurrence number, kept as the last run's.
    let record = *sink
        .findings
        .iter()
        .find(|record| record.cause == Reason::TimerLate)
        .unwrap();
    assert_eq!(
        (
            record.control,
            record.version,
            record.scope,
            record.severity,
            record.at
        ),
        (ControlId(20), 3, RiskScope::Node, Severity::Critical, at(123))
    );
    assert_eq!(
        (record.observed[0], record.limit),
        (Some(2_000_000_000_u64.into()), Some(1_000_000_000_u64.into()))
    );
    assert_eq!(state.last_run(ControlId(20)).unwrap().finding, Some(record.id));
}

#[test]
fn the_values_stay_small() {
    assert!(size_of::<Finding>() <= 192);
    assert!(size_of::<FindingRecord>() <= 224);
    assert!(size_of::<controls_engine::ClearedOrder>() <= 320);
}

#[test]
fn state_copies_and_restores_without_allocating() {
    let config = with(vec![registration(20, "", ReleaseRule::Condition)]).unwrap();
    let mut state = ControlsState::try_new(&config).unwrap();
    let (data, mut sink) = (data(), Sink::default());
    sink.findings.reserve(8);
    sink.holds.reserve(8);
    sink.timers.reserve(8);
    let mut copy = ControlsState::try_new(&config).unwrap();
    let startup = control_fact(&state);
    let counted = allocation_counter::measure(|| {
        state.arm_detectors(&data, at(1), &mut sink).unwrap();
        state
            .observe(Fact::Control(&startup), &data, at(2), &mut sink)
            .unwrap();
        state
            .fire_detector(ControlId(20), at(11), &data, at(11), &mut sink)
            .unwrap();
        copy.copy_from(&state);
        let _ = state.snapshot();
    });
    assert_eq!(counted.count_total, 0);

    let snapshot = state.snapshot().clone();
    assert_eq!(copy.snapshot(), &snapshot);
    assert_eq!(snapshot.detectors[0].state, [2, 0, 0, 0]);
    let (mut restored, _) = ControlsState::restore(&config, &snapshot).unwrap();
    assert_eq!(restored.snapshot(), &snapshot);

    let mut other = snapshot.clone();
    other.detectors[0].state_schema_version = 2;
    assert!(ControlsState::restore(&config, &other).is_err());
}
