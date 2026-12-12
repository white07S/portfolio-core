//! The simulated venue as the orders port of a real runner: a command is committed by a turn,
//! given to `OrdersPort::send` by the dispatcher, and its result comes back from the port.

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
use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use cache::{Read, Write};
use clock::{Clock, Timestamp};
use contracts::OrderSide;
use ids::{ClientOrderId, CommandId, ExecutionPhase, InstrumentId, PhaseId, SessionId};
use instruments::{InstrumentSpec, PriceSign};
use journal::{
    BuildId, Capacity, Codec, Destination, Limits, Manifest, ManifestData, ManifestId, MemoryStore, StreamId,
};
use market_data::{Header, Quote, SourceTag as MarketTag};
use money::{Currency, Price, Quantity};
use node::*;
use node_runtime::*;
use orders::{Command, CommandOutcome, PlaceOrder};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sim_venue::{Config as VenueConfig, FeeSchedule, FeeTiming, SimOrders, SimVenue};
/// A schedule that charges nothing, for tests that are not about fees.
fn no_fees() -> FeeSchedule {
    FeeSchedule::new(Decimal::ZERO, Decimal::ZERO, Decimal::ZERO, FeeTiming::WithFill).unwrap()
}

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
    type Command = Wire;
    fn is_cancel(_: &Wire) -> bool {
        false
    }
    fn command_id(command: &Wire) -> CommandId {
        *Command::from(command.clone()).command_id()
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
    type CommandData = Wire;
    fn command_data(command: &Wire) -> Wire {
        command.clone()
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
                out.command(Wire(state.get_mut().0)).unwrap();
            },
            Input::Lifecycle(LifecycleInput::DeliveryFailed { code: Code::DeliveryUnknown, .. }) => {
                out.command(Wire(state.get_mut().0)).unwrap();
            }
            Input::Market(_) | Input::Venue(_) | Input::Timer(_) | Input::Approval(_)
            | Input::Accounting(_) | Input::Lifecycle(_) => {}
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
    fn permit(&mut self, _: &ReceivedInput, _: &Wire, _: Read<'_, Number>, _: ControlsViews<'_, Test>,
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
impl Release<Wire> for Ignore {
    fn destination(&self, _: &OutputData<Wire>) -> Option<Destination> {
        None
    }
    fn release(&mut self, _: &DurableTurn<Wire>) {}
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
    fn check(&self, command: &Wire, views: Views<'_, Test>, now: Timestamp, stop_latch: bool) -> Eligibility {
        self.asked.set(self.asked.get() + 1);
        self.saw.set(Some((command.0, views.execution.get().0, now)));
        let code = self.deny.or(stop_latch.then_some(Code::IngressGap));
        code.map_or(Eligibility::Eligible, |code| Eligibility::NeedsDisposition {
            code,
            command_id: Test::command_id(command),
        })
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

type Subject = Runner<Test, Commanding, MemoryStore, Manual, Dispatcher<Wire, Ignore, SimOrders, Guard>>;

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
    let port = sim_orders();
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

/// A command as the node records it: plain data that converts to the venue's command.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Wire(u32);

impl From<Wire> for Command {
    fn from(Wire(n): Wire) -> Self {
        Command::Place(PlaceOrder::new(
            CommandId::new(format!("cmd-{n}")).unwrap(),
            ClientOrderId::new(format!("ord-{n}")).unwrap(),
            scope(),
            InstrumentId::new("EXAMPLE").unwrap(),
            OrderSide::Buy,
            Quantity::from_decimal(Decimal::new(5, 0)).unwrap(),
            Some(Price::from_decimal(Decimal::new(2501, 2)).unwrap()),
            phase(),
            start().plus(Duration::from_secs(10)).unix_millis(),
        ))
    }
}

fn phase() -> PhaseId {
    PhaseId {
        session: SessionId::new(1),
        occurrence: 1,
        phase: ExecutionPhase::Continuous,
    }
}

fn start() -> Timestamp {
    Timestamp::from_unix_millis(1_700_000_000_000)
}

fn scope() -> orders::Scope {
    orders::Scope::new("example-venue", "ACC-0001").unwrap()
}

/// A venue with one quote: 5 bid, 3 offered at 25.01.
fn sim_orders() -> SimOrders {
    let instrument = InstrumentId::new("EXAMPLE").unwrap();
    let spec = InstrumentSpec::new(
        Decimal::new(1, 2),
        Decimal::ONE,
        Decimal::ZERO,
        Currency::new("USD", 2).unwrap(),
        PriceSign::Positive,
    )
    .unwrap();
    let config = VenueConfig::new(scope(), instrument, spec, Decimal::ONE, no_fees()).unwrap();
    let mut orders = SimOrders::new(SimVenue::new(config), start());
    let price = |hundredths| Price::from_decimal(Decimal::new(hundredths, 2)).unwrap();
    let size = |n| Quantity::from_decimal(Decimal::new(n, 0)).unwrap();
    let header = Header::new(instrument, MarketTag::new(1), start(), start());
    let quote = Quote::new(header, Some((price(2500), size(5))), Some((price(2501), size(3))));
    orders.set_session(Some(SessionId::new(1)));
    orders.on_quote(start(), &quote).unwrap();
    orders
}

#[test]
fn a_dispatched_command_reaches_the_venue_and_its_result_comes_back_under_its_record() {
    let mut runner = runner_over(node(), memory(), 1, 4);
    turn(&mut runner, &mut Feed::default());
    turn(&mut runner, &mut order());

    let Dispatched::Sent { record } = dispatch(&mut runner) else {
        panic!("the command was not sent");
    };

    // The venue acted on the dispatched command: the first one the engines made, Wire(1).
    let expected = Command::from(Wire(1));
    let port = runner.release_mut().port_mut();
    let mut context = Context::from_waker(Waker::noop());
    let Poll::Ready(result) = OrdersPort::<Wire>::poll_result(port, &mut context) else {
        panic!("a send left no result");
    };
    assert_eq!(result.record, record);
    assert!(matches!(
        result.transport,
        Transport::Called(CommandOutcome::Success)
    ));
    assert!(matches!(
        OrdersPort::<Wire>::poll_result(port, &mut context),
        Poll::Pending
    ));

    let mut orders_seen = Vec::new();
    while let Some((_, fact)) = port.facts().pop_due(start()) {
        if let VenueFact::Order { client_order_id, .. } = fact {
            orders_seen.push(client_order_id);
        }
    }
    assert!(
        !orders_seen.is_empty(),
        "the venue reported nothing for the command"
    );
    assert!(orders_seen.iter().all(|id| id == expected.client_order_id()));
}
