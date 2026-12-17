//! The commit runner against fake ports and the in-memory journal.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers fail the test by panicking"
)]
#![allow(clippy::arithmetic_side_effects, reason = "small test counters")]
#![allow(
    clippy::result_large_err,
    reason = "the trait returns a fixed-size turn error"
)]

use std::cell::Cell;
use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::num::NonZeroUsize;
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use cache::{Read, Write};
use clock::{Clock, Timestamp};
use ids::{ClientOrderId, CommandId, VenueId};
use journal::{
    Append, Appended, BuildId, Capacity, Codec, Deliveries, Destination, Disposition, Fault, Frame, Journal,
    Limits, Manifest, ManifestData, ManifestId, MemoryStore, Page, Record, RecordSeq, Snapshot, Snapshots,
    SourceKey, StoreError, StoredSnapshot, StreamId, Turn,
};
use node::*;
use node_runtime::*;
use serde::Serialize;

mod bridge;
mod lifecycle;
mod replay;

const STREAM: StreamId = StreamId::new([1; 16]);
const MANIFEST: ManifestId = ManifestId::new([2; 16]);
const OWN: SourceTag = SourceTag::new(0);
const FEED: SourceTag = SourceTag::new(7);
const PUBLISH: Destination = Destination(1);
const OUTPUTS: usize = 4;
/// At this time the controls engine fails to apply a hold.
const REFUSES_HOLDS: i64 = 666;

struct Count(u32);
impl cache::State for Count {
    type Config = ();
    type Error = std::convert::Infallible;
    fn try_new((): &()) -> Result<Self, Self::Error> {
        Ok(Self(0))
    }
    fn copy_from(&mut self, source: &Self) {
        self.0 = source.0;
    }
}
impl ControlsState for Count {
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
impl Persist for Count {
    type Data = u32;
    fn empty_data(&self) -> u32 {
        0
    }
    fn save(&self, data: &mut u32) {
        *data = self.0;
    }
    fn restore(&mut self, data: &u32) -> Result<(), StateRefused> {
        self.0 = *data;
        Ok(())
    }
}

struct Test;
impl Chain for Test {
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
impl Partitions for Test {
    type Data = Count;
    type Strategy = Count;
    type Risk = Count;
    type Controls = Count;
    type Execution = Count;
    type Portfolio = Count;
}
impl Durable for Test {
    type CommandData = u32;
    fn command_data((): &()) -> u32 {
        0
    }
}

/// Data counts each input and says so. A venue input also arms a timer ten nanoseconds on.
struct Counting;
thread_local! {
    /// Whether the engines have a sweep to continue.
    static SWEEPING: Cell<bool> = const { Cell::new(false) };
    /// Whether every turn of that sweep fails.
    static SWEEP_FAILS: Cell<bool> = const { Cell::new(false) };
}
#[rustfmt::skip]
impl Engines<Test> for Counting {
    fn continuation(&self, _: Views<'_, Test>) -> Option<LifecycleInput> {
        SWEEPING.get().then_some(LifecycleInput::SweepContinue)
    }
    fn data(&mut self, received: &ReceivedInput, _: Event<'_>, mut state: Write<'_, Count>, _: DataViews<'_, Test>,
        mut out: DataEmitter<'_, Test>) -> Result<(), TurnError> {
        if (SWEEP_FAILS.get() && received.input == Input::Lifecycle(LifecycleInput::SweepContinue))
            || matches!(&received.input, Input::Operator(op) if op.command_id.as_str() == "refuse")
        {
            return Err(TurnError {
                code: Code::CapacityReached,
                scope: Scope::Node,
                correlation: Correlation::default(),
            });
        }
        state.get_mut().0 += 1;
        out.notice(Severity::Info, Code::StaleData, Scope::Node, Correlation::default()).unwrap();
        Ok(())
    }
    fn controls(&mut self, received: &ReceivedInput, _: Event<'_>, _: Write<'_, Count>,
        _: ControlsViews<'_, Test>, mut out: ControlsEmitter<'_, Test>) -> Result<(), TurnError> {
        out.schedule_timer(1, Timestamp::from_unix_nanos(received.now.unix_nanos() + 10)).unwrap();
        Ok(())
    }
    fn check(&mut self, _: &ReceivedInput, (): (), _: Write<'_, Count>, _: RiskViews<'_, Test>,
        _: RiskEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn clear(&mut self, _: &ReceivedInput, (): (), _: Write<'_, Count>, _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn place(&mut self, _: &ReceivedInput, (): (), _: Write<'_, Count>, _: ExecutionViews<'_, Test>,
        _: ExecutionEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn apply_hold(&mut self, received: &ReceivedInput, _: HoldRequest, _: Write<'_, Count>,
        _: ControlsViews<'_, Test>, _: ControlsEmitter<'_, Test>) -> Result<(), TurnError> {
        if received.now.unix_nanos() == REFUSES_HOLDS {
            return Err(TurnError {
                code: Code::CapacityReached,
                scope: Scope::Node,
                correlation: Correlation::default(),
            });
        }
        Ok(())
    }
    fn preventative(&mut self, _: &ReceivedInput, _: Write<'_, Count>, _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn permit(&mut self, _: &ReceivedInput, (): &(), _: Read<'_, Count>, _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>) -> Result<Verdict, TurnError> {
        Ok(Verdict::Permit)
    }
}

/// A clock the test moves.
#[derive(Clone)]
struct Wound(Rc<Cell<i64>>);
impl Clock for Wound {
    fn now(&self) -> Timestamp {
        Timestamp::from_unix_nanos(self.0.get())
    }
}

/// The in-memory store, which can answer late, never, or fail to read.
struct Store {
    inner: MemoryStore,
    /// The polls an append waits before it reaches the store.
    delay: u32,
    unreadable: bool,
    /// Simulate a process stopping after the durable write but before the runner sees it.
    pause_after_commit: bool,
    inbox: bridge::Shelf,
}

impl Journal for Store {
    async fn manifest(&mut self, out: &mut [u8]) -> Result<usize, StoreError> {
        self.inner.manifest(out).await
    }
    async fn append<I, O>(&mut self, append: Append<'_, I, O>) -> Result<Appended, StoreError>
    where
        I: Serialize + Sync,
        O: Serialize + Sync,
    {
        let mut left = self.delay;
        poll_fn(|context| {
            if left == 0 {
                return Poll::Ready(());
            }
            left -= 1;
            context.waker().wake_by_ref();
            Poll::Pending
        })
        .await;
        let result = self.inner.append(append).await;
        if self.pause_after_commit {
            std::future::pending::<()>().await;
        }
        result
    }
    async fn read(
        &mut self,
        after: RecordSeq,
        bytes: &mut [u8],
        frames: &mut [Frame],
    ) -> Result<Page, StoreError> {
        if self.unreadable {
            return Err(StoreError::Unavailable);
        }
        self.inner.read(after, bytes, frames).await
    }
}

impl Snapshots for Store {
    async fn store_snapshot<S: Serialize + Sync>(
        &mut self,
        snapshot: &Snapshot<S>,
    ) -> Result<(), StoreError> {
        self.inner.store_snapshot(snapshot).await
    }
    async fn latest_snapshot(&mut self, out: &mut [u8]) -> Result<Option<StoredSnapshot>, StoreError> {
        self.inner.latest_snapshot(out).await
    }
}

/// The released turns, as the positions of their first and last records.
struct Released(Vec<(u64, u64)>);
impl Release<u32> for Released {
    fn destination(&self, _: &OutputData<u32>) -> Option<Destination> {
        Some(PUBLISH)
    }
    fn release(&mut self, turn: &DurableTurn<u32>) {
        self.0.push((turn.input().seq().get(), turn.footer().end.get()));
    }
}

#[derive(Default)]
struct Feed {
    inputs: VecDeque<External>,
    gaps: VecDeque<SourceTag>,
    ended: bool,
    /// The polls before a gap is reported.
    gap_delay: u32,
}
impl Arrivals for Feed {
    fn poll_input(&mut self, _: &mut Context<'_>) -> Poll<External> {
        self.inputs.pop_front().map_or(Poll::Pending, Poll::Ready)
    }
    fn poll_gap(&mut self, _: &mut Context<'_>) -> Poll<SourceTag> {
        if self.gap_delay > 0 {
            self.gap_delay -= 1;
            return Poll::Pending;
        }
        self.gaps.pop_front().map_or(Poll::Pending, Poll::Ready)
    }
    fn source_ended(&self) -> bool {
        self.ended
    }
}

type Subject<R = Released> = Runner<Test, Counting, Store, Wound, R>;

fn limits(outputs: usize) -> Limits {
    Limits::new(outputs, 1024, 4096).unwrap()
}

fn manifest() -> Manifest<u32, (), (), (), ()> {
    let id = BuildId::new("example").unwrap();
    Manifest::new(
        STREAM,
        MANIFEST,
        ManifestData {
            configuration: 1,
            definitions: (),
            calendar: (),
            initial_balances: (),
            strategy_id: id,
            build_id: id,
            initial_counters: (),
        },
    )
}

fn memory() -> MemoryStore {
    let capacity = Capacity {
        turns: 16,
        bytes: 64 * 1024,
        obligations: 64,
    };
    MemoryStore::new(Codec::new(limits(OUTPUTS)), &manifest(), capacity).unwrap()
}

fn node() -> Node<Test> {
    let mut subscriptions = Subscriptions::new();
    for tag in [
        Tag::OperatorInput,
        Tag::VenueInput,
        Tag::TimerInput,
        Tag::LifecycleInput,
    ] {
        subscriptions.subscribe(tag, Engine::Data).unwrap();
    }
    subscriptions
        .subscribe(Tag::VenueInput, Engine::Controls)
        .unwrap();
    Node::try_new(NodeConfig {
        messages: 8,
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

fn config(outputs: usize) -> Config {
    Config {
        stream: STREAM,
        manifest: MANIFEST,
        source: OWN,
        limits: limits(outputs),
        ingress: NonZeroUsize::new(2).unwrap(),
    }
}

/// A live runner: its start is turn 1, with records 1 to 3, and the data engine counted it.
fn runner() -> Subject {
    wound().0
}

fn wound() -> (Subject, Wound) {
    let (mut runner, clock) = unstarted();
    committed(turn(&mut runner, &mut Feed::default()));
    runner.release_mut().0.clear();
    (runner, clock)
}

fn unstarted() -> (Subject, Wound) {
    unstarted_with(Released(Vec::with_capacity(16)), config(OUTPUTS))
}

fn unstarted_with<R: Release<u32>>(release: R, settings: Config) -> (Subject<R>, Wound) {
    let clock = Wound(Rc::new(Cell::new(100)));
    let store = Store {
        inner: memory(),
        delay: 0,
        unreadable: false,
        pause_after_commit: false,
        inbox: Default::default(),
    };
    let runner = Runner::try_new(node(), Counting, store, clock.clone(), release, settings).unwrap();
    (runner, clock)
}

fn operator(id: &str) -> Input {
    Input::Operator(OperatorInput {
        command_id: CommandId::new(id).unwrap(),
        principal: PrincipalTag(1),
        expires_at: clock::Timestamp::from_unix_nanos(3_000_000_000_000),
        command: OperatorCommand::Halt { scope: Scope::Node },
    })
}

fn arrival(key: &str, input: Input) -> External {
    External::new(FEED, Some(SourceKey::new(key).unwrap()), input).unwrap()
}

fn queued(inputs: impl IntoIterator<Item = External>) -> Feed {
    Feed {
        inputs: inputs.into_iter().collect(),
        ..Feed::default()
    }
}

fn feed(keys: &[&str]) -> Feed {
    queued(keys.iter().map(|key| arrival(key, operator(key))))
}

fn run<T>(future: impl Future<Output = T>) -> T {
    let mut future = pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}

fn turn(runner: &mut Subject, feed: &mut Feed) -> Result<Turned, RunError> {
    run(runner.turn(feed))
}

/// How many inputs the committed state has seen, and its position.
fn installed(runner: &Subject) -> (u32, u64) {
    runner.node().read(|state| {
        let views = state.get().views();
        (views.data.get().0, views.kernel.get().position.get())
    })
}

fn committed(result: Result<Turned, RunError>) -> (u64, u64, Option<SourceKey>) {
    match result {
        Ok(Turned::Committed {
            turn,
            end,
            disposition: Disposition::Applied,
            source_key,
            ..
        }) => (turn.seq().get(), end.get(), source_key),
        other => panic!("not committed: {other:?}"),
    }
}

fn stopped(result: Result<Turned, RunError>) -> Stop {
    match result {
        Err(RunError::Stopped { reason, .. }) => reason,
        other => panic!("not stopped: {other:?}"),
    }
}

/// The input of each stored turn.
fn history(runner: &mut Subject<impl Release<u32>>) -> Vec<Record<InputData>> {
    history_turns(runner.journal_mut())
        .into_iter()
        .map(|turn| turn.input().clone())
        .collect()
}

fn history_turns(store: &mut impl Journal) -> Vec<DurableTurn<u32>> {
    let codec = Codec::new(limits(OUTPUTS));
    let mut bytes = vec![0; 64 * 1024];
    let mut frames = [Frame::default(); 16];
    let page = run(store.read(RecordSeq::BEFORE_FIRST, &mut bytes, &mut frames)).unwrap();
    let mut used = 0;
    let mut scratch = vec![0; codec.limits().turn_bytes()];
    frames
        .iter()
        .take(page.turns)
        .map(|frame| {
            let document = bytes.get(used..used + frame.len).unwrap();
            used += frame.len;
            decode_turn(codec, document, &mut scratch).unwrap()
        })
        .collect()
}

#[test]
fn waiting_work_is_admitted_by_itself_and_takes_turns_with_arrivals() {
    let mut runner = runner();
    SWEEPING.set(true);
    let mut feed = feed(&["a"]);
    let keys: Vec<_> = (0..3)
        .map(|_| committed(turn(&mut runner, &mut feed)).2)
        .collect();
    // The sweep, the arrival, then the sweep again with nothing else queued.
    assert_eq!(keys, [None, Some(SourceKey::new("a").unwrap()), None]);
    assert_eq!(committed(turn(&mut runner, &mut feed)).2, None);
    SWEEPING.set(false);
    assert_eq!(turn(&mut runner, &mut feed).unwrap(), Turned::Idle);
}

#[test]
fn waiting_work_that_fails_waits_for_an_applied_turn() {
    let mut runner = runner();
    SWEEPING.set(true);
    SWEEP_FAILS.set(true);
    let failed = |result: Result<Turned, RunError>| {
        assert!(
            matches!(
                result,
                Ok(Turned::Committed {
                    disposition: Disposition::NotApplied,
                    ..
                })
            ),
            "{result:?}"
        );
    };
    let mut quiet = Feed::default();
    failed(turn(&mut runner, &mut quiet));
    assert_eq!(turn(&mut runner, &mut quiet).unwrap(), Turned::Idle);
    {
        let mut waiting = pin!(runner.wait(&mut quiet));
        let mut context = Context::from_waker(Waker::noop());
        assert!(waiting.as_mut().poll(&mut context).is_pending());
    }
    // An applied turn, and the sweep is tried again.
    let mut feed = feed(&["a"]);
    assert_eq!(
        committed(turn(&mut runner, &mut feed)).2,
        Some(SourceKey::new("a").unwrap())
    );
    failed(turn(&mut runner, &mut feed));
    assert_eq!(turn(&mut runner, &mut feed).unwrap(), Turned::Idle);
}

#[test]
fn a_committed_turn_is_installed_and_released_with_its_obligations() {
    let mut runner = runner();
    let mut feed = feed(&["a"]);
    assert_eq!(
        committed(turn(&mut runner, &mut feed)),
        (4, 5, Some(SourceKey::new("a").unwrap()))
    );
    assert_eq!(installed(&runner), (2, 5));
    assert_eq!(runner.release_mut().0, [(4, 5)]);
    let mut pending = [RecordSeq::BEFORE_FIRST; 4];
    let owed = run(runner
        .journal_mut()
        .inner
        .pending(PUBLISH, RecordSeq::BEFORE_FIRST, &mut pending))
    .unwrap();
    // The first two are the start's.
    assert_eq!((owed, pending[2].get()), (3, 5));
    assert_eq!(turn(&mut runner, &mut feed).unwrap(), Turned::Idle);
}

#[test]
fn arrivals_during_an_append_wait_in_the_bounded_queue_in_order() {
    let mut runner = runner();
    runner.journal_mut().delay = 3;
    let mut feed = feed(&["a", "b", "c", "d", "e"]);
    committed(turn(&mut runner, &mut feed));
    // "a" ran, "b" and "c" wait, and the rest stay with the adapter.
    assert_eq!(feed.inputs.len(), 2);
    assert_eq!(installed(&runner), (2, 5));
    for key in ["b", "c", "d", "e"] {
        let (_, _, source_key) = committed(turn(&mut runner, &mut feed));
        assert_eq!(source_key, Some(SourceKey::new(key).unwrap()));
    }
}

fn failed_delivery(record: RecordSeq, code: Code) -> LifecycleInput {
    LifecycleInput::DeliveryFailed {
        record,
        command_id: CommandId::new("command-1").unwrap(),
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        code,
    }
}

#[test]
fn a_gap_and_then_lifecycle_go_before_queued_input_even_when_the_queue_is_full() {
    let mut runner = runner();
    runner.journal_mut().delay = 3;
    let mut feed = feed(&["a", "b", "c"]);
    // "a" runs while "b" and "c" fill the queue. Two gaps reported then become one.
    feed.gaps.extend([FEED, FEED]);
    feed.gap_delay = 1;
    committed(turn(&mut runner, &mut feed));
    assert!(feed.inputs.is_empty() && feed.gaps.is_empty());
    let record = RecordSeq::FIRST;
    let code = Code::DeliveryUnknown;
    let failed = failed_delivery(record, code);
    // Only the dispatcher may say that a command was held back unsent.
    let held = LifecycleInput::DeliveryCheck {
        record,
        command_id: CommandId::new("command-1").unwrap(),
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        code,
    };
    for own in [
        LifecycleInput::Start,
        LifecycleInput::Stop,
        LifecycleInput::IngressGap { source: FEED },
        held,
    ] {
        assert_eq!(runner.request(own), Err(RequestError::RunnersOwn));
    }
    runner.request(failed).unwrap();
    assert_eq!(runner.request(failed), Err(RequestError::SlotTaken));
    for _ in 0..4 {
        committed(turn(&mut runner, &mut feed));
    }
    assert_eq!(turn(&mut runner, &mut feed).unwrap(), Turned::Idle);
    let inputs: Vec<Input> = history(&mut runner)
        .iter()
        .map(|record| record.payload().0.clone())
        .collect();
    assert_eq!(
        inputs,
        [
            Input::Lifecycle(LifecycleInput::Start),
            operator("a"),
            Input::Lifecycle(LifecycleInput::IngressGap { source: FEED }),
            Input::Lifecycle(failed),
            operator("b"),
            operator("c"),
        ]
    );
}

#[test]
fn only_external_inputs_arrive_from_outside() {
    assert!(External::new(FEED, None, Input::Lifecycle(LifecycleInput::Start)).is_none());
}

#[test]
fn a_due_timer_runs_before_a_queued_input() {
    let (mut runner, clock) = wound();
    let venue = Input::Venue(VenueFact::SessionStatus {
        venue: VenueId::new("example-venue").unwrap(),
        connected: true,
    });
    let mut feed = queued([arrival("v", venue)]);
    committed(turn(&mut runner, &mut feed));
    assert_eq!(turn(&mut runner, &mut feed).unwrap(), Turned::Idle);
    clock.0.set(200);
    feed.inputs.push_back(arrival("a", operator("a")));
    let (_, _, source_key) = committed(turn(&mut runner, &mut feed));
    assert_eq!(source_key, None);
    let last = history(&mut runner).pop().unwrap();
    assert!(matches!(last.payload().0, Input::Timer(_)));
    assert_eq!((last.source(), last.now().unix_nanos()), (OWN, 200));
}

#[test]
fn a_failed_append_installs_nothing_and_retries_the_same_turn() {
    for fault in [Fault::Unavailable, Fault::LostBeforeCommit] {
        let mut runner = runner();
        let mut feed = feed(&["a", "b"]);
        runner.journal_mut().inner.inject(fault);
        assert!(matches!(
            turn(&mut runner, &mut feed),
            Err(RunError::NotCommitted(_))
        ));
        assert_eq!(installed(&runner), (1, 3));
        assert!(runner.release_mut().0.is_empty());
        let (at, _, key) = committed(turn(&mut runner, &mut feed));
        assert_eq!((at, key), (4, Some(SourceKey::new("a").unwrap())));
        assert_eq!(installed(&runner), (2, 5));
    }
}

#[test]
fn a_lost_reply_after_commit_installs_the_turn_once() {
    let mut runner = runner();
    let mut feed = feed(&["a"]);
    runner.journal_mut().inner.inject(Fault::LostAfterCommit);
    committed(turn(&mut runner, &mut feed));
    assert_eq!(installed(&runner), (2, 5));
    assert_eq!(runner.release_mut().0, [(4, 5)]);
    assert_eq!(history(&mut runner).len(), 2);
}

#[test]
fn a_dropped_call_appends_the_same_turn_again() {
    let mut runner = runner();
    let mut feed = feed(&["a"]);
    runner.journal_mut().delay = 1;
    {
        let mut call = pin!(runner.turn(&mut feed));
        let mut context = Context::from_waker(Waker::noop());
        assert!(call.as_mut().poll(&mut context).is_pending());
    }
    assert_eq!(installed(&runner), (1, 3));
    assert_eq!(committed(turn(&mut runner, &mut feed)).0, 4);
    assert_eq!(runner.release_mut().0, [(4, 5)]);
}

#[test]
fn an_already_recorded_receipt_installs_and_releases_nothing() {
    let mut runner = runner();
    let mut feed = feed(&["a", "a", "b"]);
    committed(turn(&mut runner, &mut feed));
    let Ok(Turned::AlreadyRecorded {
        original,
        end,
        source_key,
        ..
    }) = turn(&mut runner, &mut feed)
    else {
        panic!("the redelivery was not recognised");
    };
    assert_eq!((original.seq().get(), end.get()), (4, 5));
    assert_eq!(source_key, Some(SourceKey::new("a").unwrap()));
    assert_eq!(installed(&runner), (2, 5));
    assert_eq!(runner.release_mut().0, [(4, 5)]);
    assert_eq!(committed(turn(&mut runner, &mut feed)).0, 6);
}

/// Put another writer's turn at the first position.
fn intrude(runner: &mut Subject) {
    let input = Record::input(
        STREAM,
        RecordSeq::FIRST,
        Timestamp::from_unix_nanos(1),
        OWN,
        None,
        0_u32,
    )
    .unwrap();
    let other: Turn<u32, u32> = Turn::new(MANIFEST, input, Vec::new(), Disposition::Applied).unwrap();
    run(runner.journal_mut().inner.append(Append {
        expected_end: RecordSeq::BEFORE_FIRST,
        turns: &[other],
        obligations: &[],
    }))
    .unwrap();
}

type Arrange<'a> = &'a dyn Fn(&mut Subject);

#[test]
fn other_contents_or_an_unreadable_journal_stop_the_runner_for_good() {
    let conflicting = |runner: &mut Subject| intrude(runner);
    let lost_and_different = |runner: &mut Subject| {
        intrude(runner);
        runner.journal_mut().inner.inject(Fault::LostBeforeCommit);
    };
    let lost_and_unreadable = |runner: &mut Subject| {
        runner.journal_mut().inner.inject(Fault::LostAfterCommit);
        runner.journal_mut().unreadable = true;
    };
    let cases: [(Arrange, Stop); 3] = [
        (&conflicting, Stop::Diverged),
        (&lost_and_different, Stop::Diverged),
        (&lost_and_unreadable, Stop::Unreadable),
    ];
    for (arrange, reason) in cases {
        let mut runner = unstarted().0;
        let mut feed = feed(&["a", "b"]);
        arrange(&mut runner);
        assert_eq!(stopped(turn(&mut runner, &mut feed)), reason);
        assert_eq!(stopped(turn(&mut runner, &mut feed)), reason);
        assert_eq!(runner.stopped(), Some(reason));
        assert_eq!(installed(&runner), (0, 0));
        assert!(runner.release_mut().0.is_empty());
    }
}

#[test]
fn a_reused_receipt_with_other_contents_stops_the_runner() {
    let mut runner = runner();
    let mut feed = queued([arrival("a", operator("a")), arrival("a", operator("other"))]);
    committed(turn(&mut runner, &mut feed));
    assert_eq!(stopped(turn(&mut runner, &mut feed)), Stop::ReceiptConflict);
    assert_eq!(installed(&runner), (2, 5));
}

#[test]
fn the_journal_limits_must_cover_a_turn_of_the_node() {
    let store = Store {
        inner: memory(),
        delay: 0,
        unreadable: false,
        pause_after_commit: false,
        inbox: Default::default(),
    };
    let result = Runner::try_new(
        node(),
        Counting,
        store,
        Wound(Rc::new(Cell::new(0))),
        Released(Vec::new()),
        config(OUTPUTS - 1),
    );
    assert_eq!(result.err(), Some(SetupError::Outputs));
}

#[test]
fn nothing_allocates_after_construction() {
    let mut runner = runner();
    runner.journal_mut().delay = 2;
    let mut feed = feed(&["a", "b", "b", "c", "d"]);
    feed.gaps.push_back(FEED);
    let allocated = allocation_counter::measure(|| {
        let record = RecordSeq::FIRST;
        let code = Code::DeliveryUnknown;
        runner.request(failed_delivery(record, code)).unwrap();
        run(runner.wait(&mut feed));
        // The gap, the lifecycle input, then "a".
        committed(turn(&mut runner, &mut feed));
        committed(turn(&mut runner, &mut feed));
        committed(turn(&mut runner, &mut feed));
        runner.journal_mut().inner.inject(Fault::Unavailable);
        assert!(turn(&mut runner, &mut feed).is_err());
        committed(turn(&mut runner, &mut feed));
        assert!(matches!(
            turn(&mut runner, &mut feed),
            Ok(Turned::AlreadyRecorded { .. })
        ));
        runner.journal_mut().inner.inject(Fault::LostBeforeCommit);
        assert!(turn(&mut runner, &mut feed).is_err());
        committed(turn(&mut runner, &mut feed));
        runner.journal_mut().inner.inject(Fault::LostAfterCommit);
        while !matches!(turn(&mut runner, &mut feed), Ok(Turned::Idle)) {}
    });
    assert_eq!(allocated.count_total, 0);
    assert_eq!(runner.release_mut().0.len(), 6);
    assert_eq!(installed(&runner).0, 7);
}

#[test]
#[cfg(target_pointer_width = "64")]
fn a_queued_input_stays_within_the_envelope_budget() {
    assert_eq!(size_of::<External>(), 480);
    assert!(size_of::<External>() <= MAX_ENVELOPE_BYTES);
}
