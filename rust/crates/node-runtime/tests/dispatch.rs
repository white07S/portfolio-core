//! The dispatch boundary against a fake orders port, a guard double and the in-memory journal.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers fail the test by panicking"
)]
#![allow(clippy::indexing_slicing, reason = "a test fails by panicking")]
#![allow(clippy::arithmetic_side_effects, reason = "small test counters")]
#![allow(
    clippy::result_large_err,
    reason = "the trait returns a fixed-size turn error"
)]

use std::cell::Cell;
use std::collections::VecDeque;
use std::convert::Infallible;
use std::future::{Future, ready};
use std::num::NonZeroUsize;
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use cache::{Read, Write};
use clock::{Clock, Timestamp};
use ids::{ClientOrderId, CommandId};
use journal::{
    BuildId, Capacity, Codec, Deliveries, Destination, Fault, Limits, Manifest, ManifestData, ManifestId,
    MemoryStore, RecordSeq, StreamId,
};
use node::*;
use node_runtime::*;
use orders::CommandOutcome;

const STREAM: StreamId = StreamId::new([1; 16]);
const MANIFEST: ManifestId = ManifestId::new([2; 16]);
const OWN: SourceTag = SourceTag::new(0);
const FEED: SourceTag = SourceTag::new(7);
const ORDERS: Destination = Destination(9);

struct Number(u32);
impl cache::State for Number {
    type Config = ();
    type Error = Infallible;
    fn try_new((): &()) -> Result<Self, Infallible> {
        Ok(Self(0))
    }
    fn copy_from(&mut self, source: &Self) {
        self.0 = source.0;
    }
}
impl ControlsState for Number {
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
impl Persist for Number {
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

/// A command is a number, from which its ids are made.
struct Test;
impl Chain for Test {
    type Intent = ();
    type Passed = ();
    type Cleared = ();
    type Command = u32;
    fn is_cancel(_: &u32) -> bool {
        false
    }
    fn command_id(command: &u32) -> CommandId {
        identity(*command).command_id
    }
}
impl Partitions for Test {
    type Data = Number;
    type Strategy = Number;
    type Risk = Number;
    type Controls = Number;
    type Execution = Number;
    type Portfolio = Number;
}
impl Durable for Test {
    type CommandData = u32;
    fn command_data(command: &u32) -> u32 {
        *command
    }
}

/// An operator input emits `per_input` commands. Told that a delivery's outcome is unknown,
/// execution commits the last command again, under the same number.
struct Commanding {
    per_input: u32,
}
#[rustfmt::skip]
impl Engines<Test> for Commanding {
    fn execution(&mut self, received: &ReceivedInput, _: Event<'_>, mut state: Write<'_, Number>,
        _: ExecutionViews<'_, Test>, mut out: ExecutionEmitter<'_, Test>) -> Result<(), TurnError> {
        match received.input {
            Input::Operator(_) => for _ in 0..self.per_input {
                state.get_mut().0 += 1;
                out.command(state.get_mut().0).unwrap();
            },
            Input::Lifecycle(LifecycleInput::DeliveryFailed { code: Code::DeliveryUnknown, .. }) => {
                out.command(state.get_mut().0).unwrap();
            }
            Input::Market(_) | Input::Venue(_) | Input::Timer(_) | Input::Approval(_)
            | Input::Accounting(_)
            | Input::Lifecycle(_) => {}
        }
        Ok(())
    }
    fn check(&mut self, _: &ReceivedInput, (): (), _: Write<'_, Number>, _: RiskViews<'_, Test>,
        _: RiskEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn clear(&mut self, _: &ReceivedInput, (): (), _: Write<'_, Number>, _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn place(&mut self, _: &ReceivedInput, (): (), _: Write<'_, Number>, _: ExecutionViews<'_, Test>,
        _: ExecutionEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn apply_hold(&mut self, _: &ReceivedInput, _: HoldRequest, _: Write<'_, Number>,
        _: ControlsViews<'_, Test>, _: ControlsEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn preventative(&mut self, _: &ReceivedInput, _: Write<'_, Number>, _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn permit(&mut self, _: &ReceivedInput, _: &u32, _: Read<'_, Number>, _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>) -> Result<Verdict, TurnError> {
        Ok(Verdict::Permit)
    }
}

/// A clock that moves only when a test moves it.
#[derive(Clone)]
struct Manual(Rc<Cell<i64>>);
impl Manual {
    fn new() -> Self {
        Self(Rc::new(Cell::new(100)))
    }
}
impl Clock for Manual {
    fn now(&self) -> Timestamp {
        Timestamp::from_unix_nanos(self.0.get())
    }
}

struct Ignore;
impl Release<u32> for Ignore {
    fn destination(&self, _: &OutputData<u32>) -> Option<Destination> {
        None
    }
    fn release(&mut self, _: &DurableTurn<u32>) {}
}

/// The guard double: eligible unless told to deny, or the latch is set.
#[derive(Default)]
struct Guard {
    deny: Option<Code>,
    asked: Cell<u32>,
    /// What the last check was given: the command, execution's state and the send time.
    saw: Cell<Option<(u32, u32, Timestamp)>>,
}
impl DispatchGuard<Test> for Guard {
    fn check(&self, command: &u32, views: Views<'_, Test>, now: Timestamp, stop_latch: bool) -> Eligibility {
        self.asked.set(self.asked.get() + 1);
        self.saw.set(Some((*command, views.execution.get().0, now)));
        let code = self.deny.or(stop_latch.then_some(Code::IngressGap));
        code.map_or(Eligibility::Eligible, |code| Eligibility::NeedsDisposition {
            code,
            command_id: Test::command_id(command),
        })
    }
}

/// The fake orders port.
struct Port {
    sent: Vec<(RecordSeq, u32)>,
    results: VecDeque<SendResult>,
}
impl OrdersPort<u32> for Port {
    fn identity(&self, command: &u32) -> CommandIdentity {
        identity(*command)
    }
    fn send(&mut self, dispatch: Dispatch<u32>) {
        self.sent.push((dispatch.record(), *dispatch.command()));
    }
    fn poll_result(&mut self, _: &mut Context<'_>) -> Poll<SendResult> {
        self.results.pop_front().map_or(Poll::Pending, Poll::Ready)
    }
}

/// No heap: the port is asked for ids while allocations are counted.
fn identity(command: u32) -> CommandIdentity {
    let (command_id, client_order_id) = match command {
        1 => ("command-1", "order-1"),
        2 => ("command-2", "order-2"),
        3 => ("command-3", "order-3"),
        _ => ("command-n", "order-n"),
    };
    CommandIdentity {
        command_id: CommandId::new(command_id).unwrap(),
        client_order_id: ClientOrderId::new(client_order_id).unwrap(),
    }
}

#[derive(Default)]
struct Feed {
    inputs: VecDeque<External>,
    gaps: VecDeque<SourceTag>,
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
}

/// One operator input, which makes the node emit its commands.
fn order() -> Feed {
    order_named("operator-1")
}

fn order_named(command_id: &str) -> Feed {
    let input = Input::Operator(OperatorInput {
        command_id: CommandId::new(command_id).unwrap(),
        principal: PrincipalTag(1),
        expires_at: clock::Timestamp::from_unix_nanos(3_000_000_000_000),
        command: OperatorCommand::Halt { scope: Scope::Node },
    });
    Feed {
        inputs: [External::new(FEED, None, input).unwrap()].into(),
        ..Feed::default()
    }
}

type Subject = Runner<Test, Commanding, MemoryStore, Manual, Dispatcher<u32, Ignore, Port, Guard>>;

fn limits() -> Limits {
    Limits::new(4, 1024, 4096).unwrap()
}

fn manifest() -> Manifest<u32, (), (), (), ()> {
    let id = BuildId::new("example").unwrap();
    let data = ManifestData {
        configuration: 1,
        definitions: (),
        calendar: (),
        initial_balances: (),
        strategy_id: id,
        build_id: id,
        initial_counters: (),
    };
    Manifest::new(STREAM, MANIFEST, data)
}

fn memory() -> MemoryStore {
    let capacity = Capacity {
        turns: 16,
        bytes: 64 * 1024,
        obligations: 64,
    };
    MemoryStore::new(Codec::new(limits()), &manifest(), capacity).unwrap()
}

fn node() -> Node<Test> {
    let mut subscriptions = Subscriptions::new();
    for tag in [Tag::OperatorInput, Tag::LifecycleInput] {
        subscriptions.subscribe(tag, Engine::Execution).unwrap();
    }
    Node::try_new(NodeConfig {
        messages: 8,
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
    .unwrap()
}

fn config() -> Config {
    Config {
        stream: STREAM,
        manifest: MANIFEST,
        source: OWN,
        limits: limits(),
        ingress: NonZeroUsize::new(2).unwrap(),
    }
}

fn runner_over(node: Node<Test>, store: MemoryStore, per_input: u32, capacity: usize) -> Subject {
    let port = Port {
        sent: Vec::with_capacity(8),
        results: VecDeque::with_capacity(8),
    };
    let capacity = NonZeroUsize::new(capacity).unwrap();
    let dispatcher = Dispatcher::try_new(Ignore, port, Guard::default(), ORDERS, capacity).unwrap();
    let engines = Commanding { per_input };
    Runner::try_new(node, engines, store, Manual::new(), dispatcher, config()).unwrap()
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

fn turn(runner: &mut Subject, feed: &mut Feed) {
    let turned = run(runner.turn(feed));
    assert!(matches!(turned, Ok(Turned::Committed { .. })), "{turned:?}");
}

fn dispatch(runner: &mut Subject) -> Dispatched {
    run(runner.dispatch()).unwrap()
}

/// A started runner with one committed command, not sent yet.
fn ordered(per_input: u32, capacity: usize) -> Subject {
    let mut runner = runner_over(node(), memory(), per_input, capacity);
    turn(&mut runner, &mut Feed::default());
    turn(&mut runner, &mut order());
    runner
}

fn sent(runner: &mut Subject) -> Vec<u32> {
    let port = runner.release_mut().port_mut();
    port.sent.iter().map(|(_, command)| *command).collect()
}

fn answer(runner: &mut Subject, record: RecordSeq, transport: Transport) {
    let port = runner.release_mut().port_mut();
    port.results.push_back(SendResult { record, transport });
}

fn owed(store: &mut MemoryStore) -> usize {
    let mut out = [RecordSeq::BEFORE_FIRST; 8];
    run(store.pending(ORDERS, RecordSeq::BEFORE_FIRST, &mut out)).unwrap()
}

/// The inputs of the stored turns.
fn inputs(store: &mut MemoryStore) -> Vec<Input> {
    use journal::{Frame, Journal};
    let codec = Codec::new(limits());
    let (mut bytes, mut scratch) = (vec![0; 64 * 1024], vec![0; limits().turn_bytes()]);
    let mut frames = [Frame::default(); 16];
    let page = run(store.read(RecordSeq::BEFORE_FIRST, &mut bytes, &mut frames)).unwrap();
    let mut rest = bytes.as_slice();
    let decode = |frame: &Frame| {
        let (document, next) = rest.split_at(frame.len);
        rest = next;
        let turn = decode_turn::<u32>(codec, document, &mut scratch).unwrap();
        turn.input().payload().0.clone()
    };
    frames.iter().take(page.turns).map(decode).collect()
}

fn last_input(runner: &mut Subject) -> Input {
    inputs(runner.journal_mut()).pop().unwrap()
}

fn delivery(command: u32, outcome: CommandOutcome) -> Input {
    let CommandIdentity {
        command_id,
        client_order_id,
    } = identity(command);
    Input::Venue(VenueFact::CommandDelivery {
        command_id,
        client_order_id,
        outcome,
    })
}

/// What the dispatcher gives back for the command `number`.
fn undelivered(record: RecordSeq, number: u32, code: Code) -> Input {
    let CommandIdentity {
        command_id,
        client_order_id,
    } = identity(number);
    Input::Lifecycle(LifecycleInput::DeliveryFailed {
        record,
        command_id,
        client_order_id,
        code,
    })
}

fn record_of(dispatched: Dispatched) -> RecordSeq {
    match dispatched {
        Dispatched::Sent { record } | Dispatched::Returned { record } | Dispatched::Held { record, .. } => {
            record
        }
        Dispatched::Idle | Dispatched::Blocked => panic!("no record: {dispatched:?}"),
    }
}

#[test]
fn an_eligible_command_is_sent_once_and_its_result_becomes_an_input() {
    for outcome in [CommandOutcome::Success, CommandOutcome::Unknown] {
        let mut runner = ordered(1, 4);
        let first = dispatch(&mut runner);
        assert!(matches!(first, Dispatched::Sent { .. }));
        assert_eq!(dispatch(&mut runner), Dispatched::Idle);
        answer(&mut runner, record_of(first), Transport::Called(outcome.clone()));
        // The result wakes the runner and is the next turn.
        run(runner.wait(&mut Feed::default()));
        turn(&mut runner, &mut Feed::default());
        assert_eq!(last_input(&mut runner), delivery(1, outcome));
        assert_eq!(owed(runner.journal_mut()), 1);
        assert_eq!(dispatch(&mut runner), Dispatched::Idle);
        assert_eq!(owed(runner.journal_mut()), 0);
        assert_eq!(sent(&mut runner), [1]);
    }
}

#[test]
fn a_command_the_guard_holds_back_returns_for_a_disposition() {
    let mut runner = ordered(1, 4);
    runner.release_mut().guard_mut().deny = Some(Code::StaleData);
    let held = dispatch(&mut runner);
    assert!(matches!(
        held,
        Dispatched::Held {
            code: Code::StaleData,
            ..
        }
    ));
    assert_eq!(dispatch(&mut runner), Dispatched::Blocked);
    turn(&mut runner, &mut Feed::default());
    let record = record_of(held);
    let check = Input::Lifecycle(LifecycleInput::DeliveryCheck {
        record,
        command_id: identity(1).command_id,
        client_order_id: identity(1).client_order_id,
        code: Code::StaleData,
    });
    assert_eq!(last_input(&mut runner), check);
    assert_eq!(dispatch(&mut runner), Dispatched::Idle);
    assert_eq!(owed(runner.journal_mut()), 0);
    assert_eq!(sent(&mut runner), [0_u32; 0]);
}

#[test]
fn a_send_that_never_left_is_a_delivery_failure() {
    let mut runner = ordered(1, 4);
    let record = record_of(dispatch(&mut runner));
    let code = Code::CapacityReached;
    answer(&mut runner, record, Transport::NotSent(code));
    turn(&mut runner, &mut Feed::default());
    assert_eq!(last_input(&mut runner), undelivered(record, 1, code));
    assert_eq!(dispatch(&mut runner), Dispatched::Idle);
    assert_eq!(owed(runner.journal_mut()), 0);
}

#[test]
fn the_guard_is_asked_with_the_state_and_time_of_the_send() {
    let clock = Manual::new();
    let port = Port {
        sent: Vec::new(),
        results: VecDeque::new(),
    };
    let capacity = NonZeroUsize::new(4).unwrap();
    let dispatcher = Dispatcher::try_new(Ignore, port, Guard::default(), ORDERS, capacity).unwrap();
    let engines = Commanding { per_input: 1 };
    let mut runner = Runner::try_new(node(), engines, memory(), clock.clone(), dispatcher, config()).unwrap();
    turn(&mut runner, &mut Feed::default());
    turn(&mut runner, &mut order());
    // A later turn changes the state before the first command is sent.
    clock.0.set(200);
    turn(&mut runner, &mut order_named("operator-2"));
    clock.0.set(300);
    for command in [1, 2] {
        assert!(matches!(dispatch(&mut runner), Dispatched::Sent { .. }));
        let saw = runner.release_mut().guard_mut().saw.get();
        assert_eq!(saw, Some((command, 2, Timestamp::from_unix_nanos(clock.0.get()))));
        clock.0.set(400);
    }
}

#[test]
fn a_waiting_gap_latches_the_guard() {
    let mut runner = runner_over(node(), memory(), 1, 4);
    turn(&mut runner, &mut Feed::default());
    // Reported while the order's turn is appended, so it still waits for its own.
    let mut feed = Feed {
        gaps: [FEED].into(),
        gap_delay: 1,
        ..order()
    };
    turn(&mut runner, &mut feed);
    assert!(matches!(
        dispatch(&mut runner),
        Dispatched::Held {
            code: Code::IngressGap,
            ..
        }
    ));
    assert_eq!(sent(&mut runner), [0_u32; 0]);
}

#[test]
fn nothing_is_sent_while_a_turn_is_unresolved_or_once_stopping() {
    let mut runner = ordered(1, 4);
    runner.journal_mut().inject(Fault::Unavailable);
    assert!(run(runner.turn(&mut order())).is_err());
    assert_eq!(dispatch(&mut runner), Dispatched::Blocked);
    assert_eq!(runner.release_mut().guard_mut().asked.get(), 0);
    run(runner.shutdown(ready(()), async |_| {})).unwrap_err();
    assert_eq!(dispatch(&mut runner), Dispatched::Blocked);
    assert_eq!(sent(&mut runner), [0_u32; 0]);
}

#[test]
fn a_restored_command_is_not_resent_and_a_retry_keeps_its_ids() {
    let mut runner = ordered(1, 4);
    let first = record_of(dispatch(&mut runner));
    // The process ends before the result.
    let mut store = std::mem::replace(runner.journal_mut(), memory());
    drop(runner);
    let (node, _) = run(restore(
        node(),
        Commanding { per_input: 1 },
        &mut store,
        &manifest(),
        &config(),
        RestoreFrom::Genesis,
    ))
    .unwrap();
    let mut runner = runner_over(node, store, 1, 4);
    assert_eq!(dispatch(&mut runner), Dispatched::Blocked);
    turn(&mut runner, &mut Feed::default());
    assert_eq!(dispatch(&mut runner), Dispatched::Returned { record: first });
    turn(&mut runner, &mut Feed::default());
    let unknown = undelivered(first, 1, Code::DeliveryUnknown);
    assert_eq!(last_input(&mut runner), unknown);
    // The engine's new commit is sent: the same command, under a new record.
    let retry = dispatch(&mut runner);
    assert!(matches!(retry, Dispatched::Sent { record } if record > first));
    assert_eq!(sent(&mut runner), [1]);
    assert_eq!(owed(runner.journal_mut()), 1);
    // Its result returns under the ids of the command that was lost.
    answer(
        &mut runner,
        record_of(retry),
        Transport::Called(CommandOutcome::Success),
    );
    turn(&mut runner, &mut Feed::default());
    assert_eq!(last_input(&mut runner), delivery(1, CommandOutcome::Success));
}

#[test]
fn commands_beyond_the_capacity_return_unsent_in_journal_order() {
    let mut runner = ordered(3, 1);
    assert!(matches!(dispatch(&mut runner), Dispatched::Sent { .. }));
    for number in [2, 3] {
        let returned = dispatch(&mut runner);
        assert!(matches!(returned, Dispatched::Returned { .. }));
        turn(&mut runner, &mut Feed::default());
        let record = record_of(returned);
        let code = Code::DeliveryUnknown;
        // Each is named by its own ids, read back from the journal.
        assert_eq!(last_input(&mut runner), undelivered(record, number, code));
        // The test engines commit the command again, which takes the free place in the queue.
    }
    assert_eq!(dispatch(&mut runner), Dispatched::Blocked);
    assert_eq!(sent(&mut runner), [1]);
    // The one in flight and the two committed again, which wait.
    assert_eq!(owed(runner.journal_mut()), 3);
    // Its result frees the place; the queued one goes before the later one is returned.
    let first = runner.release_mut().port_mut().sent[0].0;
    answer(&mut runner, first, Transport::Called(CommandOutcome::Success));
    turn(&mut runner, &mut Feed::default());
    assert!(matches!(dispatch(&mut runner), Dispatched::Sent { .. }));
    assert_eq!(sent(&mut runner), [1, 3]);
    assert!(matches!(dispatch(&mut runner), Dispatched::Returned { .. }));
}

#[test]
fn nothing_allocates_after_construction() {
    let mut runner = runner_over(node(), memory(), 2, 4);
    turn(&mut runner, &mut Feed::default());
    let mut feed = order();
    let allocated = allocation_counter::measure(|| {
        turn(&mut runner, &mut feed);
        let first = record_of(dispatch(&mut runner));
        answer(&mut runner, first, Transport::Called(CommandOutcome::Success));
        turn(&mut runner, &mut feed);
        runner.release_mut().guard_mut().deny = Some(Code::StaleData);
        assert!(matches!(dispatch(&mut runner), Dispatched::Held { .. }));
        turn(&mut runner, &mut feed);
        assert_eq!(dispatch(&mut runner), Dispatched::Idle);
    });
    assert_eq!(allocated.count_total, 0);
    assert_eq!(owed(runner.journal_mut()), 0);
}
