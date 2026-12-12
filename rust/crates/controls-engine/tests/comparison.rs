//! The built-in cross-source price comparison over the made-up calendar of the data tests:
//! schedule 1 expects ten-nanosecond bars from 0 to 100, schedule 2 one bar for each of two
//! sessions with a closed span between them.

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
use common::{OPERATOR, control, instrument, policies, principals};
use controls_engine::{
    ApprovalRecord, BarField, CROSS_SOURCE, Config, Control, ControlId, ControlType, ControlsState, Evidence,
    Fact, FactKind, FindingRecord, HoldChange, InvalidDetector, Output, PriceComparison, Reason, Register,
    Registration, ReleaseRule, Restriction, SOURCE_DIVERGENCE, SOURCE_MISSING, Source, Trigger, WatchError,
};
use data_engine::{Admitted, BarInterval, Continuity, DataState, Defects, Freshness, Observation, Value};
use market_data::{Bar, Header, SourceTag};
use money::Size;
use risk_engine::RiskScope;

const ID: ControlId = ControlId(20);
const GRACE: i64 = 5;

fn nanos(value: i64) -> Timestamp {
    Timestamp::from_unix_nanos(value)
}

/// Sources 2 and 3 supply bars of the same instrument and interval.
fn data(schedule: u16, steps: [Option<&str>; 2]) -> DataState {
    let mut settings = data::settings();
    let mut second = settings.streams[2].clone();
    second.source = 3;
    settings.streams.push(second);
    for (bar, step) in settings.streams[2..].iter_mut().zip(steps) {
        bar.bar_schedule = Some(schedule.into());
        bar.bar_price_step = step.map(|text| text.to_owned().try_into().unwrap());
    }
    DataState::try_new(&data::config_of(settings)).unwrap()
}

fn comparison(pending: usize) -> PriceComparison {
    PriceComparison {
        sources: [SourceTag::new(2), SourceTag::new(3)],
        instrument: instrument("ACME"),
        bar_interval: BarInterval(1),
        field: BarField::Close,
        threshold: data::price("0.5"),
        grace: Duration::from_nanos(GRACE.unsigned_abs()),
        pending,
    }
}

fn registration(release: ReleaseRule) -> Registration {
    Registration {
        control: ID,
        implementation: CROSS_SOURCE.to_owned(),
        scopes: vec![RiskScope::Instrument(instrument("ACME"))],
        subscriptions: vec![FactKind::Data],
        parameters: BTreeMap::new(),
        state_schema_version: 1,
        restriction: Restriction::ReduceOnly,
        release,
        state_bytes: 0,
        max_findings: 4,
        price_comparison: Some(comparison(4)),
    }
}

fn with(trigger: Trigger, registration: Registration) -> Result<Config, InvalidDetector> {
    let mut list = common::controls();
    list.push(Control {
        id: ID,
        kind: ControlType::Detective,
        trigger,
        version: 1,
        last_test: controls_engine::LastTest::NotTested,
        ..control(ID.0)
    });
    Config::new(
        Arc::new(Register::new(list).unwrap()),
        Arc::new(principals()),
        NonZeroUsize::new(4).unwrap(),
        &policies(&[1]),
    )
    .unwrap()
    .with_detectors(vec![registration], &[], Duration::from_nanos(1))
}

#[derive(Default)]
struct Sink {
    findings: Vec<FindingRecord>,
    holds: Vec<(HoldChange, Evidence)>,
    timers: Vec<Timestamp>,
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
    fn schedule_timer(&mut self, _: ControlId, deadline: Timestamp) -> Result<(), Infallible> {
        self.timers.push(deadline);
        Ok(())
    }
}

struct Run {
    config: Config,
    state: ControlsState,
    data: DataState,
    sink: Sink,
}

fn admitted(source: u16, close: i64, price: &str, defects: Defects) -> Admitted {
    let price = data::price(price);
    let bar = Bar::new(
        Header::new(
            instrument("ACME"),
            SourceTag::new(source),
            nanos(close),
            nanos(close),
        ),
        nanos(close - 10),
        price,
        price,
        price,
        price,
        Size::ZERO,
    );
    Admitted {
        observation: Observation {
            value: Value::Bar(bar, BarInterval(1)),
            revision: 1,
            generation: 1,
            sequence: 1,
        },
        continuity: Continuity::IngressCounter,
        defects,
        missing: None,
        freshness: Freshness::Current,
    }
}

impl Run {
    fn new(registration: Registration, schedule: u16) -> Self {
        let config = with(Trigger::OnFact, registration).unwrap();
        let state = ControlsState::try_new(&config).unwrap();
        let sink = Sink {
            findings: Vec::with_capacity(32),
            holds: Vec::with_capacity(32),
            timers: Vec::with_capacity(32),
        };
        let mut run = Self {
            config,
            state,
            data: data(schedule, [None; 2]),
            sink,
        };
        run.state
            .arm_detectors(&run.data, nanos(1), &mut run.sink)
            .unwrap();
        run
    }

    fn bar(&mut self, source: u16, close: i64, price: &str, now: i64) {
        let bar = admitted(source, close, price, Defects::NONE);
        self.observe(&bar, now).unwrap();
    }

    fn observe(&mut self, bar: &Admitted, now: i64) -> Result<(), WatchError<Infallible>> {
        self.state
            .observe(Fact::Data(bar), &self.data, nanos(now), &mut self.sink)
    }

    /// Fires the armed timer on time and returns when it was.
    fn fire(&mut self) -> i64 {
        let deadline = *self.sink.timers.last().unwrap();
        self.state
            .fire_detector(ID, deadline, &self.data, deadline, &mut self.sink)
            .unwrap();
        deadline.unix_nanos()
    }

    fn reasons(&self) -> Vec<(Reason, i64)> {
        self.sink
            .findings
            .iter()
            .filter_map(|record| Some((record.cause, record.comparison?.close_time.unix_nanos())))
            .collect()
    }

    fn held(&self) -> Vec<Reason> {
        self.state
            .holds()
            .filter(|hold| hold.key.source() == Source::Control(ID))
            .map(|hold| hold.key.reason())
            .collect()
    }
}

const DIVERGED: Reason = Reason::Finding(SOURCE_DIVERGENCE);
const MISSING: Reason = Reason::Finding(SOURCE_MISSING);

#[test]
fn a_distance_above_the_threshold_diverges_and_equality_passes() {
    let mut run = Run::new(registration(ReleaseRule::Condition), 1);
    run.bar(2, 10, "10", 10);
    run.bar(3, 10, "10.5", 11);
    assert!(run.sink.findings.is_empty());
    run.bar(3, 20, "10.500000001", 20);
    run.bar(2, 20, "10", 21);
    // Judged on the second arrival, before the deadline.
    assert_eq!(run.reasons(), [(DIVERGED, 20)]);
    let record = run.sink.findings[0];
    assert_eq!(
        (record.scope, record.restriction, record.observed, record.limit),
        (
            RiskScope::Instrument(instrument("ACME")),
            Restriction::ReduceOnly,
            [Some(data::decimal("10")), Some(data::decimal("10.500000001"))],
            Some(data::decimal("0.5")),
        )
    );
    let evidence = record.comparison.unwrap();
    assert_eq!(evidence.sources, [SourceTag::new(2), SourceTag::new(3)]);
    assert_eq!(
        (evidence.field, evidence.bar_interval),
        (BarField::Close, BarInterval(1))
    );
    assert_eq!((evidence.close_time, evidence.deadline), (nanos(20), nanos(25)));
    assert_eq!(evidence.quality, [Defects::NONE, Defects::NONE]);
    assert_eq!(run.held(), [DIVERGED]);
}

#[test]
fn a_bar_that_is_absent_or_defective_at_the_deadline_is_missing() {
    let mut run = Run::new(registration(ReleaseRule::Condition), 1);
    assert_eq!(run.sink.timers, [nanos(15)]);
    run.bar(2, 10, "10", 10);
    let skewed = admitted(3, 20, "10", Defects::CLOCK_SKEW);
    assert!(run.sink.findings.is_empty());
    assert_eq!(run.fire(), 15);
    run.observe(&skewed, 20).unwrap();
    run.bar(2, 20, "10", 20);
    assert_eq!(run.reasons(), [(MISSING, 10)]);
    assert_eq!(run.sink.findings[0].observed, [Some(data::decimal("10")), None]);
    assert_eq!(run.fire(), 25);
    assert_eq!(run.reasons(), [(MISSING, 10), (MISSING, 20)]);
    let record = run.sink.findings[1];
    assert_eq!(record.observed, [Some(data::decimal("10")); 2]);
    assert_eq!(
        record.comparison.unwrap().quality,
        [Defects::NONE, Defects::CLOCK_SKEW]
    );
    // Neither bar of the next close arrived.
    assert_eq!(run.fire(), 35);
    assert_eq!(run.sink.findings[2].observed, [None, None]);
}

#[test]
fn a_bar_at_the_deadline_that_comes_before_the_timer_counts() {
    let mut run = Run::new(registration(ReleaseRule::Condition), 1);
    run.bar(2, 10, "10", 10);
    run.bar(3, 10, "10", 15);
    assert!(run.sink.findings.is_empty());
    assert_eq!(run.sink.timers.last(), Some(&nanos(25)));
}

#[test]
fn a_pass_clears_a_condition_hold_but_not_for_an_older_close() {
    let mut run = Run::new(registration(ReleaseRule::Condition), 1);
    // Close 10 is still waiting when close 20 fails.
    run.bar(2, 10, "10", 10);
    run.bar(2, 20, "10", 20 - GRACE);
    run.bar(3, 20, "20", 20 - GRACE);
    assert_eq!(run.held(), [DIVERGED]);
    run.bar(3, 10, "10", 15);
    assert_eq!(run.held(), [DIVERGED]);
    run.bar(2, 30, "10", 16);
    run.bar(3, 30, "10", 16);
    assert!(run.held().is_empty());
    let (change, evidence) = run.sink.holds.last().unwrap();
    assert_eq!(change.hold.key.reason(), DIVERGED);
    assert_eq!(evidence.decision, controls_engine::DecisionCode::ConditionCleared);

    let mut run = Run::new(registration(ReleaseRule::Operator), 1);
    run.fire();
    run.bar(2, 20, "10", 20);
    run.bar(3, 20, "10", 20);
    assert_eq!(run.held(), [MISSING]);
    let id = run
        .state
        .holds()
        .find(|hold| hold.key.reason() == MISSING)
        .unwrap()
        .id;
    assert!(
        run.state
            .release_by_operator(id, OPERATOR, nanos(21))
            .result
            .is_ok()
    );
}

#[test]
fn only_expected_bars_are_owed() {
    // Schedule 2 expects a bar closing at 100000 and the next one at 300000.
    let mut run = Run::new(registration(ReleaseRule::Condition), 2);
    assert_eq!(run.fire(), 100_005);
    assert_eq!(run.sink.timers.last(), Some(&nanos(300_005)));
    assert_eq!(run.fire(), 300_005);
    assert_eq!(run.reasons(), [(MISSING, 100_000), (MISSING, 300_000)]);
    // No expected close is left, so nothing is armed.
    assert_eq!(run.sink.timers.len(), 2);
}

#[test]
fn a_late_start_owes_only_deadlines_not_yet_passed() {
    let config = with(Trigger::OnFact, registration(ReleaseRule::Condition)).unwrap();
    let mut state = ControlsState::try_new(&config).unwrap();
    let mut sink = Sink::default();
    state
        .arm_detectors(&data(1, [None; 2]), nanos(36), &mut sink)
        .unwrap();
    assert_eq!(sink.timers, [nanos(45)]);
}

#[test]
fn a_full_table_of_pending_pairs_faults() {
    let mut registration = registration(ReleaseRule::Condition);
    registration.price_comparison = Some(comparison(2));
    let mut run = Run::new(registration, 1);
    run.bar(2, 10, "10", 10);
    run.bar(2, 20, "10", 10);
    let third = admitted(2, 30, "10", Defects::NONE);
    assert_eq!(run.observe(&third, 10), Err(WatchError::Fault(ID)));
}

#[test]
fn deadlines_beyond_the_finding_capacity_come_back_at_once() {
    let mut registration = registration(ReleaseRule::Condition);
    registration.max_findings = 2;
    let mut run = Run::new(registration, 1);
    // All of ten closes are overdue when the first timer is handled.
    run.state
        .fire_detector(ID, nanos(15), &run.data, nanos(200), &mut run.sink)
        .unwrap();
    let mut asked = 1;
    while run.sink.timers.len() > asked {
        asked = run.sink.timers.len();
        assert_eq!(run.fire(), 200);
    }
    let closes: Vec<i64> = run
        .reasons()
        .iter()
        .filter(|(reason, _)| *reason == MISSING)
        .map(|(_, close)| *close)
        .collect();
    assert_eq!(closes, (1..=10).map(|n| n * 10).collect::<Vec<_>>());
}

#[test]
fn a_completed_pair_is_judged_on_arrival_ahead_of_an_overdue_backlog() {
    let mut registration = registration(ReleaseRule::Condition);
    registration.max_findings = 2;
    let mut run = Run::new(registration, 1);
    // Closes 10 to 50 are overdue: more than two callbacks can report.
    run.bar(2, 60, "10", 60);
    run.bar(3, 60, "20", 60);
    // The divergence takes one of the two outcomes, so the next overdue close takes the other.
    assert_eq!(
        run.reasons(),
        [(MISSING, 10), (MISSING, 20), (DIVERGED, 60), (MISSING, 30)]
    );
    assert_eq!(run.sink.timers.last(), Some(&nanos(60)));
}

#[test]
fn a_bar_after_its_deadline_does_not_count_while_its_close_waits() {
    let mut registration = registration(ReleaseRule::Condition);
    registration.max_findings = 2;
    let mut run = Run::new(registration, 1);
    run.bar(2, 10, "10", 10);
    run.bar(2, 20, "10", 10);
    run.bar(2, 30, "10", 10);
    // All three are overdue; only two findings fit, so close 30 still waits.
    run.bar(3, 30, "10", 40);
    assert_eq!(run.reasons(), [(MISSING, 10), (MISSING, 20)]);
    assert_eq!(run.fire(), 40);
    assert_eq!(run.reasons(), [(MISSING, 10), (MISSING, 20), (MISSING, 30)]);
    assert_eq!(run.sink.findings[2].observed, [Some(data::decimal("10")), None]);
}

#[test]
fn streams_that_do_not_share_expected_closes_fault() {
    let config = with(Trigger::OnFact, registration(ReleaseRule::Condition)).unwrap();
    let mut state = ControlsState::try_new(&config).unwrap();
    let only_one = DataState::try_new(&data::config()).unwrap();
    assert_eq!(
        state.arm_detectors(&only_one, nanos(1), &mut Sink::default()),
        Err(WatchError::Fault(ID))
    );
}

#[test]
fn a_comparison_requires_the_same_price_grid_on_both_sources() {
    let config = with(Trigger::OnFact, registration(ReleaseRule::Condition)).unwrap();
    let arm = |steps| {
        let mut state = ControlsState::try_new(&config).unwrap();
        state.arm_detectors(&data(1, steps), nanos(1), &mut Sink::default())
    };
    arm([Some("0.001"), Some("0.0010")]).unwrap();
    for steps in [[None, Some("0.01")], [Some("0.001"), Some("0.002")]] {
        assert_eq!(arm(steps), Err(WatchError::Fault(ID)));
    }
}

#[test]
fn only_a_whole_comparison_is_activated() {
    let refused = |edit: fn(&mut Registration)| {
        let mut registration = registration(ReleaseRule::Condition);
        edit(&mut registration);
        assert_eq!(
            with(Trigger::OnFact, registration).map(|_| ()),
            Err(InvalidDetector::Comparison(ID))
        );
    };
    refused(|r| r.price_comparison = None);
    refused(|r| r.implementation = "other".to_owned());
    refused(|r| r.state_bytes = 1);
    refused(|r| r.max_findings = 1);
    refused(|r| r.subscriptions = vec![FactKind::Quality]);
    refused(|r| r.scopes = vec![RiskScope::Instrument(instrument("OTHER"))]);
    refused(|r| r.price_comparison.as_mut().unwrap().sources[1] = SourceTag::new(2));
    refused(|r| r.price_comparison.as_mut().unwrap().pending = 0);
    refused(|r| r.price_comparison.as_mut().unwrap().threshold = data::price("-1"));
    assert_eq!(
        with(
            Trigger::Timer(Duration::from_secs(1)),
            registration(ReleaseRule::Condition)
        )
        .map(|_| ()),
        Err(InvalidDetector::Comparison(ID))
    );
}

#[test]
fn pending_pairs_copy_and_restore_without_allocating() {
    let mut run = Run::new(registration(ReleaseRule::Condition), 1);
    let mut copy = ControlsState::try_new(&run.config).unwrap();
    let first = admitted(2, 10, "10", Defects::NONE);
    let second = admitted(2, 20, "10", Defects::NONE);
    let third = admitted(3, 20, "20", Defects::NONE);
    let counted = allocation_counter::measure(|| {
        run.observe(&first, 10).unwrap();
        run.observe(&second, 12).unwrap();
        run.observe(&third, 12).unwrap();
        copy.copy_from(&run.state);
        let _ = run.state.snapshot();
    });
    assert_eq!(counted.count_total, 0);

    let snapshot = run.state.snapshot().clone();
    assert_eq!(copy.snapshot(), &snapshot);
    run.state = ControlsState::restore(&run.config, &snapshot).unwrap().0;
    assert_eq!(run.state.snapshot(), &snapshot);
    // The bar of close 10 is still waiting. Close 20 is judged and its deadline passes in silence.
    let counted = allocation_counter::measure(|| {
        run.fire();
    });
    assert_eq!(counted.count_total, 0);
    assert_eq!(run.reasons(), [(DIVERGED, 20), (MISSING, 10)]);
    assert_eq!(run.sink.findings[1].observed, [Some(data::decimal("10")), None]);
    assert_eq!(run.sink.timers.last(), Some(&nanos(35)));
}
