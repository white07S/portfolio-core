//! The data engine composed into a node: inputs, facts, holds, records, snapshots, allocations.

#![allow(
    unreachable_pub,
    dead_code,
    reason = "the made-up configuration is shared with the data engine's tests"
)]
#![allow(
    clippy::wildcard_enum_match_arm,
    reason = "tests pick the one variant they look at"
)]
#![allow(clippy::unwrap_used, reason = "test helpers fail the test by panicking")]
#![allow(
    clippy::result_large_err,
    reason = "the trait returns a fixed-size turn error"
)]

#[path = "../../data-engine/tests/common/mod.rs"]
mod common;

use std::time::Duration;

use cache::{Read, Write};
use clock::{Clock, SimulatedClock, Timestamp};
use common::{acme, at, bar, config, quote};
use data_engine::{
    DataState, Defects, Freshness, Observation, Refusal, admit, check, recover, select_revision,
};
use journal::{Codec, CodecError, Limits, MAX_MESSAGE_BYTES, ManifestId, RecordSeq, StreamId, TurnId};
use market_data::SourceTag;
use node::{
    Chain, Code, ControlsEmitter, ControlsState, ControlsViews, DataEmitter, DataFact, DataViews, Durable,
    Engine, Engines, Event, ExecutionEmitter, ExecutionViews, Fact, HoldChange, HoldRequest, Input,
    LifecycleInput, MarketData, Node, NodeConfig, Output, Partitions, Persist, Reason, ReceivedInput,
    Recorder, RestoreError, Restriction, RiskEmitter, RiskViews, Scope, Selection, StateConfig, StateRefused,
    StrategyEmitter, StrategyViews, Subscriptions, Tag, TurnError, Verdict, data_timer, decode_snapshot,
    decode_turn, received_input,
};

const STREAM: StreamId = StreamId::new([1; 16]);
const MANIFEST: ManifestId = ManifestId::new([2; 16]);

#[derive(Debug, Default)]
struct Nothing;

impl cache::State for Nothing {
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
    fn apply_fault_hold(&mut self, code: Code, _: clock::Timestamp) -> HoldChange {
        HoldChange {
            hold: HoldRequest::fault(code),
            placed: true,
            state: node::TradingState::Halted,
        }
    }
    fn fault_hold(&self) -> Option<Code> {
        None
    }
}

struct Data;

impl Chain for Data {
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

impl Partitions for Data {
    type Data = DataState;
    type Strategy = Nothing;
    type Risk = Nothing;
    type Controls = Nothing;
    type Execution = Nothing;
    type Portfolio = Nothing;
}

impl Durable for Data {
    type CommandData = ();
    fn command_data((): &()) {}
}

#[derive(Default)]
struct Composition {
    strategy_calls: usize,
    last_observation: Option<Observation>,
    holds: usize,
    last_hold: Option<HoldRequest>,
}

impl Engines<Data> for Composition {
    fn data(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        state: Write<'_, DataState>,
        _: DataViews<'_, Data>,
        mut out: DataEmitter<'_, Data>,
    ) -> Result<(), TurnError> {
        let result = match event {
            Event::Input(Input::Market(MarketData::Observation(observation))) => {
                admit(state, received.source, received.now, observation, &mut out)
            }
            Event::Input(Input::Market(MarketData::Recovery(baseline))) => {
                recover(state, received.source, received.now, baseline, &mut out)
            }
            Event::Input(Input::Market(MarketData::InstrumentRevision { instrument, revision })) => {
                select_revision(state, received.source, *instrument, *revision, &mut out)
            }
            Event::Input(Input::Timer(_) | Input::Lifecycle(LifecycleInput::Start)) => {
                check(state, received.now, &mut out)
            }
            _ => Ok(()),
        };
        result.unwrap();
        Ok(())
    }

    fn strategy(
        &mut self,
        _: &ReceivedInput,
        event: Event<'_>,
        _: Write<'_, Nothing>,
        _: StrategyViews<'_, Data>,
        _: StrategyEmitter<'_, Data>,
    ) -> Result<(), TurnError> {
        self.strategy_calls = self.strategy_calls.saturating_add(1);
        if let Event::Fact(Fact::Data(DataFact::Admitted(admitted))) = event {
            self.last_observation = Some(admitted.observation);
        }
        Ok(())
    }

    fn check(
        &mut self,
        _: &ReceivedInput,
        (): (),
        _: Write<'_, Nothing>,
        _: RiskViews<'_, Data>,
        _: RiskEmitter<'_, Data>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn clear(
        &mut self,
        _: &ReceivedInput,
        (): (),
        _: Write<'_, Nothing>,
        _: ControlsViews<'_, Data>,
        _: ControlsEmitter<'_, Data>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn place(
        &mut self,
        _: &ReceivedInput,
        (): (),
        _: Write<'_, Nothing>,
        _: ExecutionViews<'_, Data>,
        _: ExecutionEmitter<'_, Data>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn apply_hold(
        &mut self,
        _: &ReceivedInput,
        request: HoldRequest,
        _: Write<'_, Nothing>,
        _: ControlsViews<'_, Data>,
        _: ControlsEmitter<'_, Data>,
    ) -> Result<(), TurnError> {
        self.holds = self.holds.saturating_add(1);
        self.last_hold = Some(request);
        Ok(())
    }

    fn preventative(
        &mut self,
        _: &ReceivedInput,
        _: Write<'_, Nothing>,
        _: ControlsViews<'_, Data>,
        _: ControlsEmitter<'_, Data>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn permit(
        &mut self,
        _: &ReceivedInput,
        (): &(),
        _: Read<'_, Nothing>,
        _: ControlsViews<'_, Data>,
        _: ControlsEmitter<'_, Data>,
    ) -> Result<Verdict, TurnError> {
        Ok(Verdict::Permit)
    }
}

fn node() -> Node<Data> {
    node_with(config())
}

fn node_with(data: data_engine::DataConfig) -> Node<Data> {
    let mut subscriptions = Subscriptions::new();
    for (tag, engine) in [
        (Tag::MarketInput, Engine::Data),
        (Tag::TimerInput, Engine::Data),
        (Tag::LifecycleInput, Engine::Data),
        (Tag::DataFact, Engine::Strategy),
    ] {
        subscriptions.subscribe(tag, engine).unwrap();
    }
    Node::try_new(NodeConfig {
        messages: 16,
        outputs: 8,
        timer_burst_limit: None,
        timer_late_after: Duration::from_secs(1),
        subscriptions,
        state: StateConfig {
            timers: 1,
            calendars: [].into(),
            data,
            strategy: (),
            risk: (),
            controls: (),
            execution: (),
            portfolio: (),
        },
    })
    .unwrap()
}

fn received(turn: u64, observation: Observation) -> ReceivedInput {
    ReceivedInput {
        turn: TurnId::new(RecordSeq::new(turn).unwrap()).unwrap(),
        now: at(100),
        source: SourceTag::new(1),
        source_key: None,
        input: Input::Market(MarketData::Observation(observation)),
    }
}

fn at_time(turn: u64, now: i64, input: Input) -> ReceivedInput {
    ReceivedInput {
        now: at(now),
        input,
        ..received(turn, quote(0, 0, "1", "2"))
    }
}

fn facts(candidate: &node::Candidate<'_, Data>) -> Vec<Fact> {
    candidate
        .outputs()
        .iter()
        .filter_map(|envelope| match envelope.output() {
            Output::Fact(fact) => Some(*fact),
            _ => None,
        })
        .collect()
}

/// An accepted record, a gap, a conflict and a time regression.
fn trace() -> [ReceivedInput; 4] {
    [
        received(1, quote(101, 10, "10", "10.02")),
        received(10, quote(103, 20, "10", "10.02")),
        received(20, quote(103, 20, "10", "10.03")),
        received(30, quote(104, 19, "10", "10.02")),
    ]
}

fn codec() -> Codec {
    Codec::new(Limits::new(8, 1024, 64 * 1024).unwrap())
}

#[test]
fn turns_publish_the_dispositions_ask_for_holds_and_round_trip() {
    let mut node = node();
    let mut engines = Composition::default();
    let mut recorder = Recorder::try_new(&node, STREAM, MANIFEST, SourceTag::new(9)).unwrap();
    let mut bytes = vec![0; MAX_MESSAGE_BYTES];
    let mut scratch = vec![0; MAX_MESSAGE_BYTES];
    let mut facts = Vec::new();
    for input in trace() {
        let candidate = node.step(&input, &mut engines);
        assert_eq!(candidate.fault(), None);
        facts.extend(
            candidate
                .outputs()
                .iter()
                .filter_map(|envelope| match envelope.output() {
                    Output::Fact(Fact::Data(fact)) => Some(*fact),
                    _ => None,
                }),
        );
        let turn = recorder.record(&candidate).unwrap();
        let len = codec().encode_turn(&turn, &mut bytes).unwrap();
        let stored = decode_turn::<()>(codec(), &bytes[..len], &mut scratch[..len]).unwrap();
        assert_eq!(stored, turn);
        recorder.recycle(turn);
        candidate.commit();
    }
    assert!(matches!(
        facts.as_slice(),
        [
            DataFact::Admitted(first),
            DataFact::Admitted(gap),
            DataFact::Refused(conflict),
            DataFact::Refused(regression),
        ] if first.defects.is_empty()
            && gap.defects == Defects::GAP
            && conflict.reason == Refusal::DuplicateConflict
            && regression.reason == Refusal::TimeRegression
    ));
    // The strategy sees what was admitted, never what was refused.
    assert_eq!(engines.strategy_calls, 2);
    assert_eq!(engines.holds, 3);
    assert_eq!(
        engines.last_hold,
        Some(HoldRequest {
            source: Engine::Data,
            scope: Scope::Instrument(acme()),
            reason: Reason::Fault(Code::InvalidInput),
            restriction: Restriction::Halt,
        })
    );
}

#[test]
fn a_snapshot_restores_the_data_partition_and_a_wrong_one_is_refused() {
    let mut live = node();
    for input in trace() {
        live.step(&input, &mut Composition::default()).commit();
    }
    let mut data = live.empty_data();
    let mut bytes = vec![0; 64 * 1024];
    let mut scratch = vec![0; 64 * 1024];
    let snapshot = live.snapshot(STREAM, MANIFEST, &mut data).unwrap();
    let len = codec().encode_snapshot(&snapshot, &mut bytes).unwrap();
    let saved = String::from_utf8(bytes[..len].to_vec()).unwrap();

    let read = |text: &str, scratch: &mut [u8]| {
        decode_snapshot(codec(), text.as_bytes(), &mut scratch[..text.len()]).unwrap()
    };
    let mut restored = node();
    restored
        .restore(STREAM, MANIFEST, &read(&saved, &mut scratch))
        .unwrap();
    let entries = |node: &Node<Data>| {
        node.read(|state| {
            let data = state.get().views().data;
            data.get()
                .streams()
                .map(|stream| *stream.entry)
                .collect::<Vec<_>>()
        })
    };
    assert_eq!(entries(&restored), entries(&live));
    let armed = |node: &Node<Data>| node.read(|state| state.get().views().data.get().armed());
    assert_eq!(armed(&restored), armed(&live));
    assert!(armed(&live).is_some());
    // The flag of a rearmed timer is left out unless set, so a snapshot made before it was kept
    // reads as this one does. Set, it is restored and written again.
    assert!(!saved.contains("rearmed"));
    let deadline = armed(&live).unwrap().unix_nanos();
    let field = format!("\"armed\":{deadline}");
    let rearmed = saved.replace(&field, &format!("{field},\"rearmed\":true"));
    assert_ne!(rearmed, saved);
    let mut restored = node();
    restored
        .restore(STREAM, MANIFEST, &read(&rearmed, &mut scratch))
        .unwrap();
    let again = restored.snapshot(STREAM, MANIFEST, &mut data).unwrap();
    let len = codec().encode_snapshot(&again, &mut bytes).unwrap();
    assert_eq!(std::str::from_utf8(&bytes[..len]), Ok(rearmed.as_str()));

    // A cursor that no admission could have left, and a price off the grid.
    for (from, to) in [
        ("\"sequence\":103", "\"sequence\":99"),
        ("\"10.02\"", "\"10.025\""),
    ] {
        let broken = saved.replace(from, to);
        assert_ne!(broken, saved);
        let refused = node().restore(STREAM, MANIFEST, &read(&broken, &mut scratch));
        assert!(refused.is_err(), "{to}");
    }
}

#[test]
fn admission_turns_and_snapshots_do_not_allocate() {
    let mut node = node();
    let mut engines = Composition::default();
    let mut data = node.empty_data();
    let inputs = trace();
    let info = allocation_counter::measure(|| {
        for input in &inputs {
            node.step(input, &mut engines).commit();
        }
        node.snapshot(STREAM, MANIFEST, &mut data).unwrap();
    });
    assert_eq!(info.count_total, 0);
    let saved = node.snapshot(STREAM, MANIFEST, &mut data).unwrap();
    let mut bytes = vec![0; 64 * 1024];
    let mut scratch = vec![0; 64 * 1024];
    let len = codec().encode_snapshot(&saved, &mut bytes).unwrap();
    let saved = decode_snapshot(codec(), &bytes[..len], &mut scratch[..len]).unwrap();
    let info = allocation_counter::measure(|| node.restore(STREAM, MANIFEST, &saved).unwrap());
    assert_eq!(info.count_total, 0);
}

#[test]
fn silence_is_noticed_through_the_nodes_timer_and_recovery_clears_a_gap() {
    use data_engine::{StreamKey, StreamKind};

    let mut node = node();
    let mut engines = Composition::default();
    let mut recorder = Recorder::try_new(&node, STREAM, MANIFEST, SourceTag::new(9)).unwrap();
    let mut bytes = vec![0; MAX_MESSAGE_BYTES];
    let mut scratch = vec![0; MAX_MESSAGE_BYTES];
    let mut play = |node: &mut Node<Data>, engines: &mut Composition, input: ReceivedInput| {
        let candidate = node.step(&input, engines);
        assert_eq!(candidate.fault(), None);
        let facts = facts(&candidate);
        // Every turn is journalled and read back the same.
        let record = recorder.record(&candidate).unwrap();
        let len = codec().encode_turn(&record, &mut bytes).unwrap();
        let stored = decode_turn::<()>(codec(), &bytes[..len], &mut scratch[..len]).unwrap();
        assert_eq!(stored, record);
        recorder.recycle(record);
        candidate.commit();
        facts
    };

    // The first record arms the engine's timer. The bar stream has delivered nothing, and its
    // next expected bar falls due at 102, before the quote expires at 1010.
    let facts_in = play(
        &mut node,
        &mut engines,
        received(1, quote(101, 10, "10", "10.02")),
    );
    assert!(facts_in.iter().any(|fact| matches!(
        fact,
        Fact::TimerScheduled(fired) if fired.timer_id == data_timer(0) && fired.scheduled_at == at(102)
    )));
    let Selection::Timer(fired) = node.select(at(102), false) else {
        panic!("the data timer is due")
    };
    let facts_missed = play(&mut node, &mut engines, at_time(2, 102, Input::Timer(fired)));
    assert!(facts_missed.iter().any(|fact| matches!(
        fact,
        Fact::Data(DataFact::Quality(change)) if change.defects == Defects::MISSING_BAR
    )));
    assert_eq!(node.select(at(1009), false), Selection::Idle);
    let Selection::Timer(fired) = node.select(at(1010), false) else {
        panic!("the data timer is due")
    };
    assert_eq!(fired.timer_id, data_timer(0));

    // Its firing is a turn like any other: the stale quote is reported and held, and the timer
    // moves to the close of the session.
    let facts_out = play(&mut node, &mut engines, at_time(3, 1010, Input::Timer(fired)));
    assert!(facts_out.iter().any(|fact| matches!(
        fact,
        Fact::Data(DataFact::Quality(change)) if change.freshness == Freshness::Stale
    )));
    assert!(facts_out.iter().any(|fact| matches!(
        fact,
        Fact::TimerScheduled(next) if next.scheduled_at == at(100_000)
    )));
    assert_eq!(
        engines.last_hold.map(|hold| hold.reason),
        Some(Reason::Fault(Code::StaleData))
    );

    // A gap, then a recovery of a later generation.
    play(
        &mut node,
        &mut engines,
        at_time(
            4,
            1020,
            Input::Market(MarketData::Observation(quote(104, 1020, "10", "10.02"))),
        ),
    );
    let mut baseline = quote(1, 1030, "10", "10.04");
    baseline.generation = 8;
    let facts_out = play(
        &mut node,
        &mut engines,
        at_time(5, 1030, Input::Market(MarketData::Recovery(baseline))),
    );
    let key = StreamKey {
        source: SourceTag::new(1),
        instrument: acme(),
        kind: StreamKind::Quote,
    };
    assert!(facts_out.iter().any(|fact| matches!(
        fact,
        Fact::Data(DataFact::Recovered(recovered))
            if recovered.stream == key && recovered.generation == 8 && recovered.cleared == Defects::GAP
    )));
    let entry = node.read(|state| *state.get().views().data.get().stream(&key).unwrap().entry);
    assert_eq!((entry.generation, entry.defects), (8, Defects::NONE));
}

/// An external input and the time and source it arrives with.
type Arrival = (i64, u16, Input);

/// A start, a gap, a late bar, and then silence across a closed session.
fn script() -> [Arrival; 5] {
    let market = |observation| Input::Market(MarketData::Observation(observation));
    let prices = ["10", "10.015", "10", "10.005"];
    [
        (0, 9, Input::Lifecycle(LifecycleInput::Start)),
        (10, 1, market(quote(101, 10, "10", "10.02"))),
        (10, 2, market(bar(1, 0, 10, prices))),
        (20, 1, market(quote(103, 20, "10", "10.02"))),
        (25, 2, market(bar(2, 10, 20, prices))),
    ]
}

/// A node with the journal of the turns it has run.
struct Run {
    node: Node<Data>,
    engines: Composition,
    recorder: Recorder<Data>,
    journal: Vec<Vec<u8>>,
}

impl Run {
    fn new(node: Node<Data>) -> Self {
        let recorder = Recorder::try_new(&node, STREAM, MANIFEST, SourceTag::new(9)).unwrap();
        Self {
            node,
            engines: Composition::default(),
            recorder,
            journal: Vec::new(),
        }
    }

    fn turn(&mut self, now: Timestamp, source: u16, input: Input) {
        let position = self.node.read(|state| state.get().views().kernel.get().position);
        let received = ReceivedInput {
            turn: TurnId::new(position.next().unwrap()).unwrap(),
            now,
            source: SourceTag::new(source),
            source_key: None,
            input,
        };
        let candidate = self.node.step(&received, &mut self.engines);
        assert_eq!(candidate.fault(), None);
        let record = self.recorder.record(&candidate).unwrap();
        let mut bytes = vec![0; MAX_MESSAGE_BYTES];
        let len = codec().encode_turn(&record, &mut bytes).unwrap();
        bytes.truncate(len);
        self.journal.push(bytes);
        self.recorder.recycle(record);
        candidate.commit();
    }

    fn deadline(&self) -> Option<Timestamp> {
        self.node
            .read(|state| state.get().views().kernel.get().timers.next_deadline())
    }

    fn fire_due(&mut self, now: Timestamp) {
        while let Selection::Timer(fired) = self.node.select(now, false) {
            self.turn(now, 9, Input::Timer(fired));
        }
    }

    fn entries(&self) -> Vec<data_engine::Entry> {
        self.node.read(|state| {
            let data = state.get().views().data;
            data.get().streams().map(|stream| *stream.entry).collect()
        })
    }
}

const END: i64 = 200_001;

fn adjusted_node() -> Node<Data> {
    let mut data = config();
    let stream = data.settings.streams.last_mut().unwrap();
    stream.bar_price_step = Some("0.001".to_owned().try_into().unwrap());
    node_with(data)
}

/// History: the simulated clock jumps to each recorded time and each deadline between them.
fn history() -> Run {
    let mut run = Run::new(adjusted_node());
    let mut clock = SimulatedClock::new(at(0));
    let advance = |run: &mut Run, clock: &mut SimulatedClock, until: Timestamp| {
        while let Some(deadline) = run.deadline().filter(|deadline| *deadline < until) {
            clock.advance_to(deadline).unwrap();
            run.fire_due(clock.now());
        }
        clock.advance_to(until).unwrap();
    };
    for (now, source, input) in script() {
        advance(&mut run, &mut clock, at(now));
        run.turn(clock.now(), source, input);
    }
    advance(&mut run, &mut clock, at(END));
    run
}

/// Live: the clock passes through every instant, and the node is asked each time what is due.
fn live() -> Run {
    let mut run = Run::new(adjusted_node());
    let mut arrivals = script().into_iter().peekable();
    for instant in 0..END {
        while let Some((now, source, input)) = arrivals.next_if(|arrival| arrival.0 == instant) {
            run.turn(at(now), source, input);
        }
        run.fire_due(at(instant));
    }
    run
}

/// Step a new node with the journal's inputs and times, and compare every regenerated turn.
/// Returns the position of the first turn that differs.
fn replay(journal: &[Vec<u8>]) -> Result<Run, usize> {
    let mut run = Run::new(adjusted_node());
    let mut clock = SimulatedClock::new(at(0));
    let mut scratch = vec![0; MAX_MESSAGE_BYTES];
    for (index, bytes) in journal.iter().enumerate() {
        let stored = decode_turn::<()>(codec(), bytes, &mut scratch).unwrap();
        let received = received_input(stored.input()).unwrap();
        clock.advance_to(received.now).unwrap();
        let candidate = run.node.step(&received, &mut run.engines);
        let regenerated = run.recorder.record(&candidate).unwrap();
        if regenerated != stored {
            return Err(index);
        }
        run.recorder.recycle(regenerated);
        candidate.commit();
    }
    Ok(run)
}

#[test]
fn history_live_and_replay_see_identical_traces_at_identical_times() {
    let history = history();
    let live = live();
    assert_eq!(history.journal, live.journal);
    assert_eq!(history.entries(), live.entries());
    let last = bar(2, 10, 20, ["10", "10.015", "10", "10.005"]);
    assert_eq!(live.engines.last_observation, Some(last));
    assert_eq!(history.engines.last_observation, Some(last));

    let replayed = replay(&history.journal).unwrap();
    assert_eq!(replayed.entries(), history.entries());

    // The trace reaches expiry, a missed bar and the closed session, and a replay notices a
    // verdict that differs from the recorded one.
    let text: Vec<&str> = history
        .journal
        .iter()
        .map(|bytes| std::str::from_utf8(bytes).unwrap())
        .collect();
    for verdict in ["stale", "closed", "current"] {
        let found = format!("\"freshness\":\"{verdict}\"");
        assert!(text.iter().any(|turn| turn.contains(&found)), "{verdict}");
    }
    let (index, turn) = text
        .iter()
        .enumerate()
        .find(|(_, turn)| turn.contains("\"freshness\":\"stale\""))
        .unwrap();
    let mut altered = history.journal.clone();
    altered[index] = turn
        .replacen("\"freshness\":\"stale\"", "\"freshness\":\"closed\"", 1)
        .into_bytes();
    assert_eq!(replay(&altered).err(), Some(index));
}

#[test]
fn a_record_or_snapshot_without_freshness_is_refused_by_the_codec() {
    let mut run = Run::new(node());
    run.turn(
        at(10),
        1,
        Input::Market(MarketData::Observation(quote(101, 10, "10", "10.02"))),
    );
    let mut data = run.node.empty_data();
    let snapshot = run.node.snapshot(STREAM, MANIFEST, &mut data).unwrap();
    let mut saved = vec![0; 64 * 1024];
    let len = codec().encode_snapshot(&snapshot, &mut saved).unwrap();
    let saved = std::str::from_utf8(&saved[..len]).unwrap();
    let turn = std::str::from_utf8(&run.journal[0]).unwrap();

    let mut scratch = vec![0; MAX_MESSAGE_BYTES];
    let field = ",\"freshness\":\"current\"";
    let earlier = turn.replacen(field, "", 1);
    assert_ne!(earlier, turn);
    assert!(matches!(
        decode_turn::<()>(codec(), earlier.as_bytes(), &mut scratch),
        Err(RestoreError::Codec(CodecError::Json(_)))
    ));
    let earlier = saved.replacen(field, "", 1);
    assert_ne!(earlier, saved);
    assert!(matches!(
        decode_snapshot::<node::NodeData<Data>>(codec(), earlier.as_bytes(), &mut scratch),
        Err(RestoreError::Codec(CodecError::Json(_)))
    ));
}
