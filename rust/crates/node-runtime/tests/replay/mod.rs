//! Replay tests reuse the commit runner's fake clock, arrivals, store and release collector.
#![allow(
    clippy::indexing_slicing,
    reason = "fixed trace indices; a missing entry fails the test"
)]
use super::*;

use contracts::OrderSide;
use ids::{ClientOrderId, ExecutionId, InstrumentId};
use journal::Snapshot;
use money::{Currency, Price, Quantity};
use orders::{Execution, Fill};
use rust_decimal::Decimal;
use serde::Deserialize;

/// Bounded fake partitions exercise the kernel contract, not production engine policy.
/// Each partition has its own counter, retained input and hold flags in the state banks.
#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptState {
    counter: u32,
    retained: Option<InputData>,
    held: bool,
    faulted: bool,
}
impl cache::State for ScriptState {
    type Config = ();
    type Error = std::convert::Infallible;
    fn try_new(_: &()) -> Result<Self, Self::Error> {
        Ok(Self::default())
    }
    fn copy_from(&mut self, source: &Self) {
        self.clone_from(source);
    }
}
impl Persist for ScriptState {
    type Data = Self;
    fn empty_data(&self) -> Self {
        Self::default()
    }
    fn save(&self, data: &mut Self) {
        data.clone_from(self);
    }
    fn restore(&mut self, data: &Self) -> Result<(), StateRefused> {
        self.clone_from(data);
        Ok(())
    }
}
impl ControlsState for ScriptState {
    fn apply_fault_hold(&mut self, code: Code, _: Timestamp) -> HoldChange {
        self.faulted = true;
        HoldChange {
            hold: HoldRequest::fault(code),
            placed: true,
            state: TradingState::Halted,
        }
    }
    fn fault_hold(&self) -> Option<Code> {
        self.faulted.then_some(Code::InvariantViolation)
    }
}
struct Script;
impl Partitions for Script {
    type Data = ScriptState;
    type Strategy = ScriptState;
    type Risk = ScriptState;
    type Controls = ScriptState;
    type Execution = ScriptState;
    type Portfolio = ScriptState;
}
impl Chain for Script {
    type Intent = u32;
    type Passed = u32;
    type Cleared = u32;
    type Command = u32;
    fn is_cancel(_: &u32) -> bool {
        false
    }
    fn command_id(_: &u32) -> CommandId {
        CommandId::new("command-1").unwrap()
    }
}
impl Durable for Script {
    type CommandData = u32;
    fn command_data(command: &u32) -> u32 {
        *command
    }
}

/// One order on market data, a retained partial fill, and a hold on a conflicting execution.
/// Counter changes make every partition visible to the final state comparison.
struct Scripted;
#[rustfmt::skip]
impl Engines<Script> for Scripted {
    fn data(&mut self, _: &ReceivedInput, event: Event<'_>, mut state: Write<'_, ScriptState>,
        _: DataViews<'_, Script>, mut out: DataEmitter<'_, Script>) -> Result<(), TurnError> {
        if let Event::Input(Input::Market(data)) = event {
            state.get_mut().counter += 1;
            out.data(DataFact::Accepted(*data)).unwrap();
        }
        Ok(())
    }
    fn strategy(&mut self, received: &ReceivedInput, _: Event<'_>, mut state: Write<'_, ScriptState>,
        _: StrategyViews<'_, Script>, mut out: StrategyEmitter<'_, Script>) -> Result<(), TurnError> {
        state.get_mut().counter += 1;
        out.intent(state.get_mut().counter).unwrap();
        out.schedule_timer(1, Timestamp::from_unix_nanos(received.now.unix_nanos() + 10)).unwrap();
        Ok(())
    }
    fn check(&mut self, _: &ReceivedInput, intent: u32, mut state: Write<'_, ScriptState>,
        _: RiskViews<'_, Script>, mut out: RiskEmitter<'_, Script>) -> Result<(), TurnError> {
        state.get_mut().counter += intent;
        out.passed(intent).unwrap();
        Ok(())
    }
    fn clear(&mut self, _: &ReceivedInput, passed: u32, _: Write<'_, ScriptState>,
        _: ControlsViews<'_, Script>, mut out: ControlsEmitter<'_, Script>) -> Result<(), TurnError> {
        out.cleared(passed).unwrap();
        Ok(())
    }
    fn place(&mut self, _: &ReceivedInput, cleared: u32, mut state: Write<'_, ScriptState>,
        _: ExecutionViews<'_, Script>, mut out: ExecutionEmitter<'_, Script>) -> Result<(), TurnError> {
        state.get_mut().counter += 1;
        out.command(cleared).unwrap();
        Ok(())
    }
    fn execution(&mut self, _: &ReceivedInput, event: Event<'_>, mut state: Write<'_, ScriptState>,
        _: ExecutionViews<'_, Script>, mut out: ExecutionEmitter<'_, Script>) -> Result<(), TurnError> {
        if let Event::Input(input @ Input::Venue(VenueFact::Execution(_))) = event {
            let saved = InputData(input.clone());
            match &state.get_mut().retained {
                None => {
                    state.get_mut().retained = Some(saved);
                    out.order_changed(OrderChange {
                        client_order_id: ClientOrderId::new("order-1").unwrap(),
                        status: orders::Status::PartiallyFilled,
                        filled: money::Size::from_decimal(Decimal::ONE).unwrap(),
                    }).unwrap();
                }
                Some(previous) if previous == &saved => {}
                Some(_) => out.request_hold(Scope::Node, Reason::Fault(Code::InvariantViolation), Restriction::Halt).unwrap(),
            }
        }
        Ok(())
    }
    fn portfolio(&mut self, _: &ReceivedInput, _: Event<'_>, mut state: Write<'_, ScriptState>,
        _: PortfolioViews<'_, Script>, _: PortfolioEmitter<'_, Script>) -> Result<(), TurnError> {
        state.get_mut().counter += 1;
        Ok(())
    }
    fn controls(&mut self, _: &ReceivedInput, event: Event<'_>, mut state: Write<'_, ScriptState>,
        _: ControlsViews<'_, Script>, mut out: ControlsEmitter<'_, Script>) -> Result<(), TurnError> {
        if let Event::Input(Input::Approval(approval)) = event {
            assert!(approval.approved);
            state.get_mut().held = false;
            out.hold_changed(HoldChange {
                hold: HoldRequest::fault(Code::InvariantViolation), placed: false, state: TradingState::Active,
            }).unwrap();
        }
        Ok(())
    }
    fn apply_hold(&mut self, _: &ReceivedInput, hold: HoldRequest, mut state: Write<'_, ScriptState>,
        _: ControlsViews<'_, Script>, mut out: ControlsEmitter<'_, Script>) -> Result<(), TurnError> {
        // This script plays the history after its start-up hold was approved.
        if !matches!(hold.reason, Reason::Fault(_)) {
            return Ok(());
        }
        state.get_mut().held = true;
        out.hold_changed(HoldChange { hold, placed: true, state: TradingState::Halted }).unwrap();
        Ok(())
    }
    fn preventative(&mut self, _: &ReceivedInput, _: Write<'_, ScriptState>,
        _: ControlsViews<'_, Script>, _: ControlsEmitter<'_, Script>) -> Result<(), TurnError> { Ok(()) }
    fn permit(&mut self, _: &ReceivedInput, _: &u32, state: Read<'_, ScriptState>,
        _: ControlsViews<'_, Script>, _: ControlsEmitter<'_, Script>) -> Result<Verdict, TurnError> {
        Ok(if state.get().held { Verdict::Refuse { code: Code::InvariantViolation } } else { Verdict::Permit })
    }
}

fn scripted_node() -> Node<Script> {
    let mut subscriptions = Subscriptions::new();
    for (tag, engine) in [
        (Tag::MarketInput, Engine::Data),
        (Tag::DataFact, Engine::Strategy),
        (Tag::VenueInput, Engine::Execution),
        (Tag::OrderFact, Engine::Portfolio),
        (Tag::ApprovalInput, Engine::Controls),
    ] {
        subscriptions.subscribe(tag, engine).unwrap();
    }
    Node::try_new(NodeConfig {
        messages: 16,
        outputs: OUTPUTS,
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
    .unwrap()
}

fn snapshot<N: Durable>(node: &Node<N>) -> Snapshot<NodeData<N>> {
    let mut data = node.empty_data();
    let at = node.snapshot(STREAM, MANIFEST, &mut data).unwrap().at();
    Snapshot::new(STREAM, MANIFEST, at, data).unwrap()
}

fn replay<N: Durable, E: Engines<N>>(node: Node<N>, engines: E) -> Replay<N, E> {
    let manifest = manifest();
    Replay::try_new(node, engines, &manifest, &manifest, OWN).unwrap()
}

fn execution(quantity: i64) -> Input {
    Input::Venue(VenueFact::Execution(Execution {
        scope: orders::Scope::new("example-venue", "ACC-0001").unwrap(),
        instrument: InstrumentId::new("EXAMPLE").unwrap(),
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        side: OrderSide::Buy,
        fill: Fill {
            execution_id: ExecutionId::new("execution-1").unwrap(),
            quantity: Quantity::from_decimal(Decimal::new(quantity, 0)).unwrap(),
            price: Price::from_decimal(Decimal::TEN).unwrap(),
            executed_at: Timestamp::from_unix_nanos(101),
        },
        currency: Currency::new("USD", 2).unwrap(),
    }))
}

struct Trace {
    turns: Vec<DurableTurn<u32>>,
    middle: Snapshot<NodeData<Script>>,
    final_state: Snapshot<NodeData<Script>>,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Interruption {
    BeforeAppend,
    AfterCommit,
    AfterPublish,
}

fn trace(interruption: Option<Interruption>) -> Trace {
    let clock = Wound(Rc::new(Cell::new(100)));
    let mut live = Runner::try_new(
        scripted_node(),
        Scripted,
        Store {
            inner: memory(),
            delay: 0,
            unreadable: false,
            pause_after_commit: false,
            inbox: Default::default(),
        },
        clock.clone(),
        Released(Vec::with_capacity(16)),
        config(OUTPUTS),
    )
    .unwrap();
    let market = Input::Market(MarketData::InstrumentRevision {
        instrument: InstrumentId::new("EXAMPLE").unwrap(),
        revision: 1,
    });
    let approval = Input::Approval(Approval {
        request_id: CommandId::new("approval-1").unwrap(),
        approved: true,
        scope: Scope::Node,
        principal: PrincipalTag(1),
        expires_at: Timestamp::from_unix_nanos(200),
    });
    committed(run(live.turn(&mut Feed::default())));
    committed(run(live.turn(&mut queued([arrival("market", market)]))));
    run(live.store_snapshot()).unwrap();
    let prefix = snapshot(live.node());
    let mut feed = queued([arrival("fill", execution(1))]);
    match interruption {
        Some(Interruption::BeforeAppend) => {
            live.journal_mut().inner.inject(Fault::Unavailable);
            assert!(matches!(
                run(live.turn(&mut feed)),
                Err(RunError::NotCommitted(_))
            ));
            assert_eq!(snapshot(live.node()), prefix);
            assert_eq!(live.release_mut().0.len(), 2);
            assert_eq!(history_turns(live.journal_mut()).len(), 2);
        }
        Some(Interruption::AfterCommit) => {
            live.journal_mut().pause_after_commit = true;
            {
                let mut future = pin!(live.turn(&mut feed));
                assert!(
                    future
                        .as_mut()
                        .poll(&mut Context::from_waker(Waker::noop()))
                        .is_pending()
                );
            }
            assert_eq!(snapshot(live.node()), prefix);
            assert_eq!(live.release_mut().0.len(), 2, "uninstalled output was released");
            assert_eq!(history_turns(live.journal_mut()).len(), 3);
        }
        Some(Interruption::AfterPublish) | None => {
            committed(run(live.turn(&mut feed)));
        }
    }
    if let Some(interruption) = interruption {
        let mut pending = [RecordSeq::BEFORE_FIRST; 64];
        let count = run(live
            .journal_mut()
            .inner
            .pending(PUBLISH, RecordSeq::BEFORE_FIRST, &mut pending))
        .unwrap();
        let mut receiver = std::collections::BTreeSet::new();
        if interruption == Interruption::AfterPublish {
            // Publish succeeded; the process stops without marking any obligation settled.
            receiver.extend(pending[..count].iter().copied());
        }
        let mut store = std::mem::replace(
            live.journal_mut(),
            Store {
                inner: memory(),
                delay: 0,
                unreadable: false,
                pause_after_commit: false,
                inbox: Default::default(),
            },
        );
        store.pause_after_commit = false;
        let history = history_turns(&mut store);
        drop(live);
        let (node, engines) = run(restore(
            scripted_node(),
            Scripted,
            &mut store,
            &manifest(),
            &config(OUTPUTS),
            RestoreFrom::LatestSnapshot,
        ))
        .unwrap();
        live = Runner::try_new(
            node,
            engines,
            store,
            clock.clone(),
            Released(Vec::with_capacity(16)),
            config(OUTPUTS),
        )
        .unwrap();
        committed(run(live.turn(&mut Feed::default())));
        // The source retries the same identity after its acknowledgement was lost.
        let retried = run(live.turn(&mut queued([arrival("fill", execution(1))])));
        if interruption == Interruption::BeforeAppend {
            committed(retried);
            assert_eq!(live.release_mut().0.len(), 2);
        } else {
            let Turned::AlreadyRecorded { original, .. } = retried.unwrap() else {
                panic!("the committed fill must not be installed or released again");
            };
            assert_eq!(original, history[2].input().turn_id());
            assert_eq!(live.release_mut().0.len(), 1, "only the new start was released");
        }
        if interruption == Interruption::AfterPublish {
            let mut retried = [RecordSeq::BEFORE_FIRST; 64];
            let retry_count =
                run(live
                    .journal_mut()
                    .inner
                    .pending(PUBLISH, RecordSeq::BEFORE_FIRST, &mut retried))
                .unwrap();
            // The new start added its own; the earlier ones keep their identities.
            assert_eq!(retried[..count], pending[..count]);
            for seq in &retried[..count] {
                assert!(
                    !receiver.insert(*seq),
                    "retry must have its original durable identity"
                );
                run(live.journal_mut().inner.settle(
                    journal::Obligation {
                        seq: *seq,
                        destination: PUBLISH,
                    },
                    journal::Progress::Acknowledged,
                ))
                .unwrap();
            }
            assert_eq!(receiver.len(), count);
            assert_eq!(
                run(live
                    .journal_mut()
                    .inner
                    .pending(PUBLISH, RecordSeq::BEFORE_FIRST, &mut retried))
                .unwrap(),
                retry_count - count
            );
        }
    }
    // Contains a reservation, command counter, partial fill, ledger entry and pending timer.
    let middle = snapshot(live.node());
    for input in [execution(1), execution(2)] {
        committed(run(
            live.turn(&mut queued([External::new(FEED, None, input).unwrap()]))
        ));
    }
    assert!(snapshot(live.node()).state().controls.held);
    // The timer is selected by the live scheduler. Replay must consume exactly this firing.
    clock.0.set(110);
    committed(run(live.turn(&mut Feed::default())));
    committed(run(
        live.turn(&mut queued([External::new(FEED, None, approval).unwrap()]))
    ));
    let final_state = snapshot(live.node());
    let turns = history_turns(live.journal_mut());
    Trace {
        turns,
        middle,
        final_state,
    }
}

#[test]
fn genesis_and_snapshot_reproduce_every_output_and_partition_without_allocating() {
    let trace = trace(None);
    assert_eq!(trace.turns.len(), 7);
    assert!(
        trace
            .turns
            .iter()
            .any(|turn| matches!(turn.input().payload().0, Input::Timer(_)))
    );
    assert!(
        trace
            .turns
            .iter()
            .flat_map(|turn| turn.outputs())
            .any(|r| matches!(r.payload(), OutputData::Command(1)))
    );
    assert_eq!(
        trace.final_state.state().portfolio.counter,
        1,
        "duplicate/conflict booked twice"
    );
    assert_eq!(
        trace.final_state.state().execution.retained,
        Some(InputData(execution(1)))
    );
    assert_eq!(trace.final_state.state().risk.counter, 1);
    assert!(!trace.final_state.state().controls.held);
    assert!(trace.final_state.state().kernel.timers.is_empty());

    let mut genesis = replay(scripted_node(), Scripted);
    let mut restored = scripted_node();
    let allocations =
        allocation_counter::measure(|| restored.restore(STREAM, MANIFEST, &trace.middle).unwrap());
    assert_eq!(allocations.count_total, 0);
    let mut suffix = replay(restored, Scripted);
    let allocations = allocation_counter::measure(|| {
        for turn in &trace.turns {
            genesis.turn(turn).unwrap();
        }
        for turn in trace
            .turns
            .iter()
            .filter(|turn| turn.input().seq() > trace.middle.at())
        {
            suffix.turn(turn).unwrap();
        }
        genesis.compare_state(&trace.final_state).unwrap();
        suffix.compare_state(&trace.final_state).unwrap();
    });
    assert_eq!(allocations.count_total, 0);
    assert_eq!(genesis.now(), Timestamp::from_unix_nanos(110));
    assert_eq!(suffix.now(), genesis.now());
}

#[test]
fn every_partition_and_kernel_field_is_compared_logically() {
    let trace = trace(None);
    type Change = fn(&mut NodeData<Script>);
    let changes: [Change; 10] = [
        |s| s.data.counter += 1,
        |s| s.strategy.counter += 1,
        |s| s.risk.counter += 1,
        |s| s.controls.held = true,
        |s| s.execution.retained = None,
        |s| s.portfolio.counter += 1,
        |s| s.kernel.timer_burst += 1,
        |s| s.kernel.last_generation += 1,
        |s| s.kernel.timers[0].suspended = true,
        |s| s.kernel.timers[0].scheduled_at = Timestamp::from_unix_nanos(999),
    ];
    for change in changes {
        let mut replay = replay(scripted_node(), Scripted);
        for turn in trace.turns.iter().take(3) {
            replay.turn(turn).unwrap();
        }
        let mut data = trace.middle.state().clone();
        change(&mut data);
        let wrong = Snapshot::new(STREAM, MANIFEST, trace.middle.at(), data).unwrap();
        let allocated = allocation_counter::measure(|| {
            assert_eq!(
                replay.compare_state(&wrong),
                Err(ReplayError {
                    at: trace.middle.at(),
                    kind: Mismatch::State
                })
            );
        });
        assert_eq!(allocated.count_total, 0);
    }
}

/// Rebuild validated framing around deliberately changed output payloads/metadata.
fn outputs(
    turn: &DurableTurn<u32>,
    payloads: impl IntoIterator<Item = OutputData<u32>>,
    source: SourceTag,
) -> DurableTurn<u32> {
    let records = payloads
        .into_iter()
        .enumerate()
        .map(|(index, payload)| Record::output(turn.input(), index as u64, source, payload).unwrap())
        .collect();
    Turn::new(
        turn.manifest_id(),
        turn.input().clone(),
        records,
        turn.footer().disposition,
    )
    .unwrap()
}

#[test]
fn output_contents_order_identity_count_and_disposition_fail_at_the_first_difference() {
    let trace = trace(None);
    let first = &trace.turns[1];
    let original: Vec<_> = first.outputs().iter().map(|r| r.payload().clone()).collect();
    assert!(original.len() >= 2);
    let mut reversed = original.clone();
    reversed.reverse();
    let mut changed = original.clone();
    *changed.first_mut().unwrap() = OutputData::Command(999);
    let mut extra = original.clone();
    extra.push(OutputData::Command(999));
    let cases = [
        (
            outputs(first, changed, OWN),
            first.outputs()[0].seq(),
            Mismatch::Output,
        ),
        (
            outputs(first, reversed, OWN),
            first.outputs()[0].seq(),
            Mismatch::Output,
        ),
        (
            outputs(first, original.clone(), FEED),
            first.outputs()[0].seq(),
            Mismatch::Output,
        ),
        (
            outputs(first, original.iter().take(original.len() - 1).cloned(), OWN),
            first.footer().end,
            Mismatch::Output,
        ),
        (
            outputs(first, extra, OWN),
            first.footer().end.next().unwrap(),
            Mismatch::Output,
        ),
        (
            Turn::new(
                MANIFEST,
                first.input().clone(),
                first.outputs().to_vec(),
                Disposition::NotApplied,
            )
            .unwrap(),
            first.footer().end,
            Mismatch::Footer,
        ),
    ];
    for (wrong, at, kind) in cases {
        let mut replay = replay(scripted_node(), Scripted);
        replay.turn(&trace.turns[0]).unwrap();
        let error = ReplayError { at, kind };
        let allocated = allocation_counter::measure(|| {
            assert_eq!(replay.turn(&wrong), Err(error));
            assert_eq!(replay.turn(first), Err(error), "divergence must remain stopped");
        });
        assert_eq!(allocated.count_total, 0);
        assert_eq!(
            replay.node().read(|s| s.get().views().kernel.get().position),
            trace.turns[0].footer().end
        );
        assert_eq!(replay.now(), trace.turns[0].input().now());
    }
}

#[test]
fn gaps_repeats_wrong_manifests_streams_backwards_time_and_truncation_are_refused() {
    let trace = trace(None);
    let first = trace.turns.first().unwrap();
    let mut gap = replay(scripted_node(), Scripted);
    assert_eq!(
        gap.turn(&trace.turns[1]),
        Err(ReplayError {
            at: RecordSeq::FIRST,
            kind: Mismatch::Position
        })
    );
    let mut duplicate = replay(scripted_node(), Scripted);
    duplicate.turn(first).unwrap();
    assert_eq!(
        duplicate.turn(first),
        Err(ReplayError {
            at: first.footer().end.next().unwrap(),
            kind: Mismatch::Position
        })
    );
    let wrong_manifest = Turn::new(
        ManifestId::new([9; 16]),
        first.input().clone(),
        first.outputs().to_vec(),
        first.footer().disposition,
    )
    .unwrap();
    let wrong_stream = Turn::new(
        MANIFEST,
        Record::input(
            StreamId::new([9; 16]),
            RecordSeq::FIRST,
            first.input().now(),
            FEED,
            None,
            first.input().payload().clone(),
        )
        .unwrap(),
        vec![],
        Disposition::Applied,
    )
    .unwrap();
    for (wrong, kind) in [
        (wrong_manifest, Mismatch::Manifest),
        (wrong_stream, Mismatch::Stream),
    ] {
        assert_eq!(
            replay(scripted_node(), Scripted).turn(&wrong),
            Err(ReplayError {
                at: RecordSeq::FIRST,
                kind
            })
        );
    }
    // A node whose last turn was later than the next recorded one.
    let mut later = trace.middle.state().clone();
    later.kernel.last_now = Timestamp::from_unix_nanos(101);
    let later = Snapshot::new(STREAM, MANIFEST, first.footer().end, later).unwrap();
    let mut ahead = scripted_node();
    ahead.restore(STREAM, MANIFEST, &later).unwrap();
    let mut backwards = replay(ahead, Scripted);
    assert_eq!(
        backwards.turn(&trace.turns[1]),
        Err(ReplayError {
            at: trace.turns[1].input().seq(),
            kind: Mismatch::Time
        })
    );
    let mut truncated = replay(scripted_node(), Scripted);
    truncated.turn(first).unwrap();
    assert_eq!(
        truncated.compare_state(&trace.final_state),
        Err(ReplayError {
            at: first.footer().end,
            kind: Mismatch::Position
        })
    );
}

#[test]
fn a_changed_build_strategy_or_configuration_requires_migration() {
    let recorded = manifest();
    for field in 0..3 {
        let mut data = recorded.data().clone();
        match field {
            0 => data.build_id = BuildId::new("other-build").unwrap(),
            1 => data.strategy_id = BuildId::new("other-strategy").unwrap(),
            _ => data.configuration = 2,
        }
        let expected = Manifest::new(STREAM, MANIFEST, data);
        assert!(matches!(
            Replay::try_new(scripted_node(), Scripted, &recorded, &expected, OWN),
            Err(ReplaySetupError::Manifest)
        ));
    }
}

#[test]
fn replay_survives_stops_before_append_after_commit_and_after_publish() {
    let baseline = trace(None);
    for interruption in [
        Interruption::BeforeAppend,
        Interruption::AfterCommit,
        Interruption::AfterPublish,
    ] {
        let recovered = trace(Some(interruption));
        // The restart added one start turn; the business state is the same.
        assert_eq!(recovered.turns.len(), baseline.turns.len() + 1);
        let (got, wanted) = (recovered.final_state.state(), baseline.final_state.state());
        assert_eq!(
            (&got.data, &got.strategy, &got.risk, &got.controls),
            (&wanted.data, &wanted.strategy, &wanted.risk, &wanted.controls),
            "{interruption:?}"
        );
        assert_eq!(
            (&got.execution, &got.portfolio),
            (&wanted.execution, &wanted.portfolio),
            "{interruption:?}"
        );
        let mut replay = replay(scripted_node(), Scripted);
        for turn in &recovered.turns {
            replay.turn(turn).unwrap();
        }
        replay.compare_state(&recovered.final_state).unwrap();
    }
}

#[test]
fn recorded_timer_identity_and_due_time_are_checked_by_the_same_heap() {
    let trace = trace(None);
    let timer_turn = &trace.turns[5];
    let Input::Timer(fired) = timer_turn.input().payload().0 else {
        panic!("expected a timer");
    };
    for (timer, now) in [
        (
            timers::TimerFired {
                generation: timers::Generation::new(99),
                ..fired
            },
            timer_turn.input().now(),
        ),
        (fired, Timestamp::from_unix_nanos(109)),
        (
            timers::TimerFired {
                scheduled_at: Timestamp::from_unix_nanos(109),
                ..fired
            },
            timer_turn.input().now(),
        ),
    ] {
        let input = Record::input(
            STREAM,
            timer_turn.input().seq(),
            now,
            OWN,
            None,
            InputData(Input::Timer(timer)),
        )
        .unwrap();
        let wrong = Turn::new(MANIFEST, input, vec![], Disposition::Applied).unwrap();
        let mut replay = replay(scripted_node(), Scripted);
        for turn in trace.turns.iter().take(5) {
            replay.turn(turn).unwrap();
        }
        let before = snapshot(replay.node());
        assert_eq!(replay.turn(&wrong).unwrap_err().kind, Mismatch::Output);
        assert_eq!(snapshot(replay.node()), before);
    }
}

#[test]
fn replay_follows_recorded_selection_even_with_an_overdue_timer() {
    let trace = trace(None);
    let mut node = scripted_node();
    node.restore(STREAM, MANIFEST, &trace.middle).unwrap();
    let mut recorder = Recorder::try_new(&node, STREAM, MANIFEST, OWN).unwrap();
    // External selection is recorded, even though a live scheduler would now choose the timer.
    let input = ReceivedInput {
        turn: journal::TurnId::new(trace.middle.at().next().unwrap()).unwrap(),
        now: Timestamp::from_unix_nanos(120),
        source: FEED,
        source_key: None,
        input: execution(1),
    };
    assert!(matches!(node.select(input.now, true), Selection::Timer(_)));
    let candidate = node.step(&input, &mut Scripted);
    let stored = recorder.record(&candidate).unwrap();
    candidate.commit();
    let expected = snapshot(&node);
    let mut restored = scripted_node();
    restored.restore(STREAM, MANIFEST, &trace.middle).unwrap();
    let mut replay = replay(restored, Scripted);
    replay.turn(&stored).unwrap();
    replay.compare_state(&expected).unwrap();
    assert_eq!(expected.state().kernel.timers.len(), 1);
}

#[test]
fn not_applied_fault_turns_replay_without_allocating_or_losing_the_hold() {
    let mut node = scripted_node();
    let mut recorder = Recorder::try_new(&node, STREAM, MANIFEST, OWN).unwrap();
    // An unarmed firing takes the kernel's reserved NotApplied transition.
    let input = ReceivedInput {
        turn: journal::TurnId::new(RecordSeq::FIRST).unwrap(),
        now: Timestamp::from_unix_nanos(100),
        source: OWN,
        source_key: None,
        input: Input::Timer(timers::TimerFired {
            timer_id: strategy_timer(1),
            generation: timers::Generation::new(1),
            scheduled_at: Timestamp::from_unix_nanos(90),
        }),
    };
    let candidate = node.step(&input, &mut Scripted);
    let stored = recorder.record(&candidate).unwrap();
    assert_eq!(stored.footer().disposition, Disposition::NotApplied);
    candidate.commit();
    let expected = snapshot(&node);
    assert!(expected.state().controls.faulted);
    let mut replay = replay(scripted_node(), Scripted);
    let allocated = allocation_counter::measure(|| {
        replay.turn(&stored).unwrap();
        replay.compare_state(&expected).unwrap();
    });
    assert_eq!(allocated.count_total, 0);
}
