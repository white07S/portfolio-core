//! Timer selection, the burst bound and coverage-end timers, with no market data.

#![allow(
    unreachable_pub,
    dead_code,
    reason = "the test engines are shared with other tests, as separate crates would be"
)]
#![allow(clippy::unwrap_used, reason = "test helpers fail the test by panicking")]
#![allow(clippy::arithmetic_side_effects, reason = "small test counters")]
#![allow(
    clippy::result_large_err,
    reason = "the trait returns a fixed-size turn error"
)]

mod engines;
#[path = "engines/wiring.rs"]
mod wiring;

use std::future::Future;
use std::num::NonZeroU32;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use cache::{Read, Write};
use clock::Timestamp;
use contracts::ClientOrderId;
use engines::{Counter, controls, execution, risk, strategy};
use journal::{
    Append, Appended, BuildId, Capacity, Codec, Disposition, Fault, Frame, Journal, Limits, Manifest,
    ManifestData, ManifestId, MemoryStore, Record, RecordSeq, StoreError, StreamId, Turn, TurnId,
};
use market_data::SourceTag;
use node::{
    Code, ControlsEmitter, ControlsViews, DEFAULT_TIMER_BURST_LIMIT, DataEmitter, DataFact, DataViews,
    Engine, Engines, Event, ExecutionEmitter, ExecutionViews, Fact, HoldRequest, Input, LifecycleInput,
    MarketData, Node, NodeConfig, OperatorCommand, OperatorInput, Output, PrincipalTag, Reason,
    ReceivedInput, Restriction, RiskEmitter, RiskViews, Scope, Selection, StateConfig, StateError,
    StrategyEmitter, StrategyViews, Subscriptions, Tag, TurnError, Verdict, controls_timer, coverage_timer,
    strategy_timer,
};
use timers::{Calendar, Generation, Interval, TimerFired, TimerId};
use wiring::{Holds, Test};

fn at(nanos: i64) -> Timestamp {
    Timestamp::from_unix_nanos(nanos)
}

/// Engines whose controls makes the scripted timer requests on a lifecycle input, and whose
/// strategy rearms its timer at every firing.
#[derive(Default)]
struct Timing {
    /// The strategy's timers to arm: local id and deadline.
    arm: &'static [(u32, i64)],
    cancel: Option<u32>,
    /// Have the strategy arm its timer 7 on a lifecycle input.
    seed: bool,
    fired: u32,
    holds: u32,
}

impl Engines<Test> for Timing {
    fn data(
        &mut self,
        _: &ReceivedInput,
        _: Event<'_>,
        _: Write<'_, Counter>,
        _: DataViews<'_, Test>,
        mut out: DataEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        if self.seed {
            let revision = MarketData::InstrumentRevision {
                instrument: ids::InstrumentId::new("instrument-1").unwrap(),
                revision: 1,
            };
            out.data(DataFact::Accepted(revision)).unwrap();
        }
        Ok(())
    }

    fn strategy(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        _: Write<'_, Counter>,
        _: StrategyViews<'_, Test>,
        mut out: StrategyEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        match event {
            Event::Fact(Fact::Data(_)) => {
                let next = at(received.now.unix_nanos() + 1);
                out.schedule_timer(7, next).unwrap();
            }
            Event::Input(Input::Timer(fired)) => {
                assert_eq!(fired.timer_id, strategy_timer(7));
                self.fired += 1;
                let next = at(received.now.unix_nanos() + 1);
                out.schedule_timer(7, next).unwrap();
            }
            Event::Input(_) | Event::Fact(_) => {}
        }
        Ok(())
    }

    fn controls(
        &mut self,
        _: &ReceivedInput,
        event: Event<'_>,
        _: Write<'_, Holds>,
        _: ControlsViews<'_, Test>,
        mut out: ControlsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        if matches!(event, Event::Input(Input::Lifecycle(_))) {
            for &(local, deadline) in self.arm {
                out.schedule_timer(local, at(deadline)).unwrap();
            }
            if let Some(local) = self.cancel {
                out.cancel_timer(local).unwrap();
            }
        }
        Ok(())
    }

    fn check(
        &mut self,
        _: &ReceivedInput,
        _: strategy::Intent,
        _: Write<'_, Counter>,
        _: RiskViews<'_, Test>,
        _: RiskEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn clear(
        &mut self,
        _: &ReceivedInput,
        _: risk::Passed,
        _: Write<'_, Holds>,
        _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn place(
        &mut self,
        _: &ReceivedInput,
        _: controls::Cleared,
        _: Write<'_, Counter>,
        _: ExecutionViews<'_, Test>,
        _: ExecutionEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn apply_hold(
        &mut self,
        _: &ReceivedInput,
        request: HoldRequest,
        mut state: Write<'_, Holds>,
        _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        self.holds += 1;
        if let Reason::Fault(code) = request.reason {
            state.get_mut().1 = Some(code);
        }
        Ok(())
    }

    fn preventative(
        &mut self,
        _: &ReceivedInput,
        _: Write<'_, Holds>,
        _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn permit(
        &mut self,
        _: &ReceivedInput,
        _: &execution::Command,
        _: Read<'_, Holds>,
        _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>,
    ) -> Result<Verdict, TurnError> {
        Ok(Verdict::Permit)
    }
}

fn calendar(end: i64) -> Calendar {
    let coverage = Interval {
        start: at(0),
        end: at(end),
    };
    Calendar::new(1, coverage, Vec::new(), Vec::new()).unwrap()
}

fn config(timers: usize, calendars: Vec<Calendar>, burst: Option<u32>) -> NodeConfig<Test> {
    let mut subscriptions = Subscriptions::new();
    subscriptions
        .subscribe(Tag::LifecycleInput, Engine::Controls)
        .unwrap();
    subscriptions
        .subscribe(Tag::LifecycleInput, Engine::Data)
        .unwrap();
    for tag in [Tag::DataFact, Tag::TimerInput] {
        subscriptions.subscribe(tag, Engine::Strategy).unwrap();
    }
    NodeConfig {
        messages: 16,
        outputs: 16,
        timer_burst_limit: burst.and_then(NonZeroU32::new),
        timer_late_after: Duration::from_nanos(10),
        subscriptions,
        state: StateConfig {
            timers,
            calendars: calendars.into(),
            data: (),
            strategy: (),
            risk: (),
            controls: (),
            execution: (),
            portfolio: (),
        },
    }
}

fn node(calendars: Vec<Calendar>, burst: Option<u32>) -> Node<Test> {
    Node::try_new(config(4, calendars, burst)).unwrap()
}

fn received(now: i64, input: Input) -> ReceivedInput {
    ReceivedInput {
        turn: TurnId::new(RecordSeq::FIRST).unwrap(),
        now: at(now),
        source: SourceTag::new(1),
        source_key: None,
        input,
    }
}

/// A lifecycle input that asks for nothing by itself.
fn tick(now: i64) -> ReceivedInput {
    let record = journal::RecordSeq::FIRST;
    let code = node::Code::StaleClearance;
    let command_id = contracts::CommandId::new("command-1").unwrap();
    let check = LifecycleInput::DeliveryCheck {
        record,
        command_id,
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        code,
    };
    received(now, Input::Lifecycle(check))
}

fn operator(now: i64) -> ReceivedInput {
    let input = OperatorInput {
        command_id: ids::CommandId::new("command-1").unwrap(),
        principal: PrincipalTag(1),
        expires_at: clock::Timestamp::from_unix_nanos(3_000_000_000_000),
        command: OperatorCommand::Halt { scope: Scope::Node },
    };
    received(now, Input::Operator(input))
}

fn due(node: &Node<Test>, now: i64) -> TimerFired {
    let selection = node.select(at(now), false);
    let Selection::Timer(fired) = selection else {
        unreachable!("expected a due timer, not {selection:?}")
    };
    fired
}

/// Arm the strategy's repeating timer.
fn seed(node: &mut Node<Test>) {
    let mut engines = Timing {
        seed: true,
        ..Timing::default()
    };
    node.step(&tick(0), &mut engines).commit();
}

fn held(node: &Node<Test>) -> Option<Code> {
    node.read(|state| state.get().views().controls.get().1)
}

/// Timers arm only on commit, fire in order and are consumed only by a committed turn.
#[test]
fn a_firing_is_selected_in_order_and_consumed_on_commit() {
    let mut node = node(Vec::new(), None);
    let mut engines = Timing {
        arm: &[(2, 5), (1, 5), (3, 4)],
        ..Timing::default()
    };
    let candidate = node.step(&tick(0), &mut engines);
    let scheduled = candidate
        .outputs()
        .iter()
        .filter(|o| matches!(o.output(), Output::Fact(Fact::TimerScheduled(_))))
        .count();
    assert_eq!(scheduled, 3);
    drop(candidate);
    assert_eq!(node.select(at(9), false), Selection::Idle);

    node.step(&tick(0), &mut engines).commit();
    assert_eq!(node.select(at(3), false), Selection::Idle);
    assert_eq!(node.select(at(3), true), Selection::External);
    for local in [3, 1, 2] {
        let fired = due(&node, 5);
        assert_eq!(fired.timer_id, controls_timer(local));
        let input = received(5, Input::Timer(fired));
        let _ = node.step(&input, &mut engines);
        assert_eq!(due(&node, 5), fired);
        let candidate = node.step(&input, &mut engines);
        assert_eq!(candidate.disposition(), Disposition::Applied);
        assert!(candidate.outputs().is_empty());
        candidate.commit();
    }
    assert_eq!(node.select(at(5), false), Selection::Idle);
}

#[test]
fn a_cancelled_firing_cannot_be_replayed() {
    let mut node = node(Vec::new(), None);
    let mut engines = Timing {
        arm: &[(1, 5)],
        ..Timing::default()
    };
    node.step(&tick(0), &mut engines).commit();
    let old = due(&node, 5);

    let mut engines = Timing {
        cancel: Some(1),
        ..Timing::default()
    };
    let candidate = node.step(&tick(1), &mut engines);
    assert!(matches!(
        candidate.outputs()[0].output(),
        Output::Fact(Fact::TimerCancelled(fired)) if *fired == old
    ));
    candidate.commit();

    let candidate = node.step(&received(5, Input::Timer(old)), &mut engines);
    assert_eq!(candidate.fault().unwrap().code, Code::InvariantViolation);
}

#[test]
fn an_early_firing_fails_and_keeps_its_timer_armed() {
    let mut node = node(vec![calendar(100)], None);
    let fired = due(&node, 100);
    let candidate = node.step(&received(99, Input::Timer(fired)), &mut Timing::default());
    assert_eq!(candidate.fault().unwrap().code, Code::InvariantViolation);
    candidate.commit();
    assert_eq!(due(&node, 100), fired);
}

#[test]
fn a_past_deadline_is_refused_without_a_halt() {
    let mut node = node(Vec::new(), None);
    let mut engines = Timing {
        arm: &[(1, 5)],
        ..Timing::default()
    };
    let candidate = node.step(&tick(5), &mut engines);
    assert_eq!(candidate.disposition(), Disposition::Applied);
    assert!(matches!(
        candidate.outputs()[0].output(),
        Output::Fact(Fact::Rejected(error)) if error.code == Code::InvalidInput
    ));
}

#[test]
fn a_full_timer_table_fails_the_turn() {
    let mut node = Node::try_new(config(1, Vec::new(), None)).unwrap();
    let mut engines = Timing {
        arm: &[(1, 5), (2, 5)],
        ..Timing::default()
    };
    let candidate = node.step(&tick(0), &mut engines);
    assert_eq!(candidate.fault().unwrap().code, Code::CapacityReached);
}

/// A timer that rearms itself at every firing cannot starve a queued input.
#[test]
fn the_burst_limit_lets_a_queued_input_in() {
    for (setting, limit) in [(Some(3), 3), (None, DEFAULT_TIMER_BURST_LIMIT.get())] {
        let mut node = node(Vec::new(), setting);
        let mut engines = Timing::default();
        seed(&mut node);
        let mut now = 0;
        for _ in 0..2 {
            for _ in 0..limit {
                now += 1;
                let Selection::Timer(fired) = node.select(at(now), true) else {
                    unreachable!("the burst is not spent")
                };
                node.step(&received(now, Input::Timer(fired)), &mut engines)
                    .commit();
            }
            now += 1;
            assert_eq!(node.select(at(now), true), Selection::External);
            // With nothing queued the timer goes on, and a lifecycle turn does not reset.
            assert!(matches!(node.select(at(now), false), Selection::Timer(_)));
            node.step(&tick(now), &mut Timing::default()).commit();
            assert_eq!(node.select(at(now), true), Selection::External);
            node.step(&operator(now), &mut engines).commit();
        }
        assert_eq!(engines.fired, 2 * limit);
    }
}

/// The end of the coverage halts the node with nothing but the firing.
#[test]
fn the_end_of_coverage_halts_without_market_data() {
    let mut node = node(vec![calendar(200), calendar(100)], None);
    assert_eq!(node.select(at(99), false), Selection::Idle);
    let fired = due(&node, 100);
    assert_eq!((fired.timer_id, fired.scheduled_at), (coverage_timer(1), at(100)));

    let mut engines = Timing::default();
    let candidate = node.step(&received(100, Input::Timer(fired)), &mut engines);
    assert_eq!(candidate.disposition(), Disposition::Applied);
    let [output] = candidate.outputs() else {
        unreachable!("one hold request")
    };
    let expected = HoldRequest {
        source: Engine::Kernel,
        scope: Scope::Node,
        reason: Reason::Fault(Code::CalendarUnavailable),
        restriction: Restriction::Halt,
    };
    assert!(matches!(output.output(), Output::HoldRequest(sent) if *sent == expected));
    candidate.commit();
    assert_eq!(engines.holds, 1);
    assert_eq!(held(&node), Some(Code::CalendarUnavailable));
    assert_eq!(node.select(at(199), false), Selection::Idle);
    assert_eq!(due(&node, 200).timer_id, coverage_timer(0));
}

/// A journalled firing: timer id, generation and deadline. The outputs are kept as their debug
/// text; the node has no durable form of its messages yet.
type Journalled = Turn<(u64, u64, i64), String>;

const MANIFEST: ManifestId = ManifestId::new([2; 16]);

/// Drive a future of the in-memory store, which never waits.
fn ready<F: Future>(future: F) -> F::Output {
    let mut context = Context::from_waker(Waker::noop());
    let Poll::Ready(output) = pin!(future).poll(&mut context) else {
        unreachable!("the in-memory store never waits")
    };
    output
}

fn codec() -> Codec {
    Codec::new(Limits::new(4, 1024, 1024).unwrap())
}

fn store() -> MemoryStore {
    let data = ManifestData {
        configuration: (),
        definitions: (),
        calendar: (),
        initial_balances: (),
        strategy_id: BuildId::new("strategy-v1").unwrap(),
        build_id: BuildId::new("build-v1").unwrap(),
        initial_counters: (),
    };
    let manifest = Manifest::new(StreamId::new([1; 16]), MANIFEST, data);
    let capacity = Capacity {
        turns: 1,
        bytes: 4096,
        obligations: 0,
    };
    MemoryStore::new(codec(), &manifest, capacity).unwrap()
}

fn texts(outputs: &[node::OutputEnvelope<execution::Command>]) -> Vec<String> {
    outputs.iter().map(|o| format!("{:?}", o.output())).collect()
}

fn append(store: &mut MemoryStore, turn: &Journalled) -> Result<Appended, StoreError> {
    ready(store.append(Append {
        expected_end: RecordSeq::BEFORE_FIRST,
        turns: std::slice::from_ref(turn),
        obligations: &[],
    }))
}

/// The coverage firing is its own journalled input: its timer is consumed only once the turn is
/// recorded, and the record alone replays the halt.
#[test]
fn a_journalled_coverage_firing_replays_the_halt() {
    let mut live = node(vec![calendar(100)], None);
    let fired = due(&live, 100);
    let mut store = store();

    let candidate = live.step(&received(100, Input::Timer(fired)), &mut Timing::default());
    let payload = (
        fired.timer_id.get(),
        fired.generation.get(),
        fired.scheduled_at.unix_nanos(),
    );
    let stream = StreamId::new([1; 16]);
    let input = Record::input(
        stream,
        RecordSeq::FIRST,
        at(100),
        SourceTag::new(1),
        None,
        payload,
    )
    .unwrap();
    let outputs = texts(candidate.outputs())
        .into_iter()
        .zip(0..)
        .map(|(text, index)| Record::output(&input, index, SourceTag::new(0), text).unwrap())
        .collect();
    let turn = Turn::new(MANIFEST, input, outputs, candidate.disposition()).unwrap();

    // A failed append: the candidate is dropped and the timer is still due.
    store.inject(Fault::Unavailable);
    assert!(matches!(append(&mut store, &turn), Err(StoreError::Unavailable)));
    drop(candidate);
    assert_eq!(due(&live, 100), fired);
    assert_eq!(held(&live), None);

    let candidate = live.step(&received(100, Input::Timer(fired)), &mut Timing::default());
    assert!(matches!(
        append(&mut store, &turn),
        Ok(Appended::Committed { .. })
    ));
    candidate.commit();

    let mut bytes = [0; 4096];
    let mut frames = [Frame::default()];
    let page = ready(store.read(RecordSeq::BEFORE_FIRST, &mut bytes, &mut frames)).unwrap();
    assert_eq!(page.turns, 1);
    let recorded: Journalled = codec().decode_turn(&bytes[..frames[0].len]).unwrap();
    assert_eq!(recorded.footer().disposition, Disposition::Applied);
    let &(timer_id, generation, deadline) = recorded.input().payload();
    let replayed_fired = TimerFired {
        timer_id: TimerId::new(timer_id),
        generation: Generation::new(generation),
        scheduled_at: at(deadline),
    };
    assert_eq!(replayed_fired, fired);

    let mut replay = node(vec![calendar(100)], None);
    let now = recorded.input().now().unix_nanos();
    let candidate = replay.step(
        &received(now, Input::Timer(replayed_fired)),
        &mut Timing::default(),
    );
    assert_eq!(candidate.disposition(), recorded.footer().disposition);
    let kept: Vec<&String> = recorded.outputs().iter().map(Record::payload).collect();
    assert_eq!(texts(candidate.outputs()).iter().collect::<Vec<_>>(), kept);
    assert!(!kept.is_empty());
    candidate.commit();
    for node in [&live, &replay] {
        assert_eq!(held(node), Some(Code::CalendarUnavailable));
        assert_eq!(node.select(at(1_000), false), Selection::Idle);
    }
}

/// A node started after its coverage halts on its first selection, and says the firing is late.
#[test]
fn a_coverage_that_already_ended_is_due_at_once() {
    let mut node = node(vec![calendar(100)], None);
    let fired = due(&node, 1_000);
    let candidate = node.step(&received(1_000, Input::Timer(fired)), &mut Timing::default());
    let late = candidate
        .outputs()
        .iter()
        .any(|o| matches!(o.output(), Output::Notice(n) if n.code == Code::TimerLate));
    assert!(late);
    candidate.commit();
    assert_eq!(held(&node), Some(Code::CalendarUnavailable));
}

#[test]
fn every_calendar_needs_room_for_its_timer() {
    let refused = Node::try_new(config(1, vec![calendar(1), calendar(2)], None));
    assert!(matches!(
        refused,
        Err(node::NodeError::State(StateError::Coverage { calendar: 1, .. }))
    ));
}

#[test]
fn scheduling_and_firing_allocate_nothing() {
    let mut node = node(vec![calendar(1_000_000)], Some(3));
    let mut engines = Timing::default();
    seed(&mut node);
    let allocated = allocation_counter::measure(|| {
        for now in 1..100 {
            if let Selection::Timer(fired) = node.select(at(now), false) {
                node.step(&received(now, Input::Timer(fired)), &mut engines)
                    .commit();
            }
        }
    });
    assert_eq!(allocated.count_total, 0);
    assert_eq!(engines.fired, 99);
}

#[test]
fn starting_and_stopping_ask_controls_for_a_halt_and_keep_the_turn_time() {
    let mut node = node(Vec::new(), None);
    for (input, reason) in [
        (LifecycleInput::Start, Reason::Startup),
        (LifecycleInput::Stop, Reason::Shutdown),
    ] {
        let mut engines = Timing::default();
        let candidate = node.step(&received(7, Input::Lifecycle(input)), &mut engines);
        let expected = HoldRequest {
            source: Engine::Kernel,
            scope: Scope::Node,
            reason,
            restriction: Restriction::Halt,
        };
        assert!(
            candidate
                .outputs()
                .iter()
                .any(|o| matches!(o.output(), Output::HoldRequest(request) if *request == expected))
        );
        candidate.commit();
        assert_eq!(engines.holds, 1);
    }
    node.read(|state| assert_eq!(state.get().views().kernel.get().last_now, at(7)));
}
