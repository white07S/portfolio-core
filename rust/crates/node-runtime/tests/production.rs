//! The production chain driven by the commit runner, and restarted from what it committed.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::result_large_err,
    reason = "tests fail by panicking and use small invented numbers"
)]

#[path = "../../node/tests/chain/mod.rs"]
mod chain;

use std::cell::Cell;
use std::collections::VecDeque;
use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use chain::common::{self, OPERATOR, account, instrument};
use chain::market::{CONTINUOUS, ns};
use chain::{Setup, compose, data, ms, usd};
use clock::{Clock, Timestamp};
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use controls_engine::{Reason as HoldReason, TradingState};
use data_engine::Value;
use execution_engine::SendState;
use journal::{
    BuildId, Capacity, Codec, Destination, Disposition, Limits, Manifest, ManifestData, ManifestId,
    MemoryStore, StreamId,
};
use money::{Price, Quantity, Size};
use node::{
    Code, CommandData, DurableTurn, Engine, Fact, Input, LifecycleInput, MarketData, Node, OperatorCommand,
    OperatorInput, OutputData, Production, ProductionChain, ProductionGuard, Reason, ReconciliationRow,
    Scope, SourceTag, VenueFact,
};
use node_runtime::{
    Arrivals, CommandIdentity, Config, Dispatch, Dispatched, Dispatcher, External, OrdersPort, Query,
    Release, RequestError, RestoreFrom, Runner, SendResult, Transport, Turned, restore,
};
use orders::{CommandOutcome, Execution, Fill, OrderEvent, Status};
use portfolio::Balance;
use risk_engine::RiskScope;
use rust_decimal::Decimal;
use strategy_engine::{Context as Called, Emitter, Proposal, Strategy, StrategyFault};

const STREAM: StreamId = StreamId::new([1; 16]);
const MANIFEST: ManifestId = ManifestId::new([2; 16]);
const OWN: SourceTag = SourceTag::new(0);
const FEED: SourceTag = SourceTag::new(1);
/// The bid of a quote at which [`Quoted`] proposes its next order.
const BUY_NOW: &str = "9.99";

/// A strategy that decides from its input and its own saved byte alone, so that a replay
/// proposes what the live run did.
struct Quoted;

impl Strategy for Quoted {
    fn on_event<O: strategy_engine::Output>(
        &self,
        context: &Called<'_>,
        state: &mut [u8],
        out: &mut Emitter<'_, O>,
    ) -> Result<(), StrategyFault> {
        let strategy_engine::Event::Observation(admitted) = context.event else {
            return Ok(());
        };
        let Value::Quote(quote) = admitted.observation.value else {
            return Ok(());
        };
        let wanted = Price::from_decimal(BUY_NOW.parse().unwrap()).unwrap();
        if quote.bid.map(|(price, _)| price) != Some(wanted) {
            return Ok(());
        }
        let id = ["a", "b", "c", "d", "e"][usize::from(state[0])];
        state[0] += 1;
        out.place(Proposal {
            client_order_id: ClientOrderId::new(id).unwrap(),
            account: account(),
            instrument: instrument("ACME"),
            side: OrderSide::Buy,
            quantity: Quantity::from_decimal(Decimal::ONE).unwrap(),
            limit: Price::from_decimal(Decimal::from(10)).unwrap(),
            phase: CONTINUOUS,
            deadline: ns(9_000_000_000),
        })?;
        Ok(())
    }
}

#[derive(Clone)]
struct Wound(Rc<Cell<i64>>);

impl Clock for Wound {
    fn now(&self) -> Timestamp {
        ms(self.0.get())
    }
}

/// The records of what was committed.
struct Released(Vec<OutputData<CommandData>>);

impl Release<CommandData> for Released {
    fn destination(&self, _: &OutputData<CommandData>) -> Option<Destination> {
        None
    }

    fn release(&mut self, turn: &DurableTurn<CommandData>) {
        self.0
            .extend(turn.outputs().iter().map(|record| record.payload().clone()));
    }
}

/// The fake orders port.
#[derive(Default)]
struct Port {
    sent: Vec<CommandData>,
    results: VecDeque<SendResult>,
}

impl OrdersPort<CommandData> for Port {
    fn identity(&self, command: &CommandData) -> CommandIdentity {
        let (command_id, client_order_id) = match command {
            CommandData::Place {
                command_id,
                client_order_id,
                ..
            }
            | CommandData::Cancel {
                command_id,
                client_order_id,
                ..
            } => (*command_id, *client_order_id),
        };
        CommandIdentity {
            command_id,
            client_order_id,
        }
    }

    fn send(&mut self, dispatch: Dispatch<CommandData>) {
        self.sent.push(dispatch.command().clone());
    }

    fn poll_result(&mut self, _: &mut Context<'_>) -> Poll<SendResult> {
        self.results.pop_front().map_or(Poll::Pending, Poll::Ready)
    }
}

const ORDERS: Destination = Destination(1);

#[derive(Default)]
struct Feed(VecDeque<External>);

impl Arrivals for Feed {
    fn poll_input(&mut self, _: &mut Context<'_>) -> Poll<External> {
        self.0.pop_front().map_or(Poll::Pending, Poll::Ready)
    }

    fn poll_gap(&mut self, _: &mut Context<'_>) -> Poll<SourceTag> {
        Poll::Pending
    }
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

fn limits() -> Limits {
    Limits::new(64, 4 * 1024, 256 * 1024).unwrap()
}

fn config() -> Config {
    Config {
        stream: STREAM,
        manifest: MANIFEST,
        source: OWN,
        limits: limits(),
        ingress: NonZeroUsize::new(4).unwrap(),
    }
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

fn store() -> MemoryStore {
    let capacity = Capacity {
        turns: 128,
        bytes: 1024 * 1024,
        obligations: 64,
    };
    MemoryStore::new(Codec::new(limits()), &manifest(), capacity).unwrap()
}

type Sending = Dispatcher<CommandData, Released, Port, ProductionGuard>;

type Subject = Runner<ProductionChain, Production<Quoted>, MemoryStore, Wound, Sending>;

/// A running node, its clock and its feed.
struct Process {
    runner: Subject,
    clock: Wound,
    feed: Feed,
    quotes: u64,
    setup: Setup,
}

impl Process {
    fn over(node: Node<ProductionChain>, chain: Production<Quoted>, journal: MemoryStore, at: i64) -> Self {
        let clock = Wound(Rc::new(Cell::new(at)));
        let released = Released(Vec::with_capacity(512));
        let capacity = NonZeroUsize::new(8).unwrap();
        let guard = chain.dispatch_guard();
        let released = Dispatcher::try_new(released, Port::default(), guard, ORDERS, capacity).unwrap();
        let runner = Runner::try_new(node, chain, journal, clock.clone(), released, config()).unwrap();
        Self {
            runner,
            clock,
            feed: Feed::default(),
            quotes: 0,
            setup: Setup::default(),
        }
    }

    fn new(setup: Setup) -> Self {
        let (node, chain) = compose(setup, None, Quoted);
        let mut process = Self::over(node, chain, store(), 100);
        process.setup = setup;
        process
    }

    /// A new process over the journal of this one, which is gone.
    fn restart(mut self, from: RestoreFrom) -> Self {
        let mut journal = std::mem::replace(self.runner.journal_mut(), store());
        let (node, chain) = compose(self.setup, None, Quoted);
        let (node, chain) = run(restore(node, chain, &mut journal, &manifest(), &config(), from)).unwrap();
        let mut next = Self::over(node, chain, journal, self.clock.0.get() + 10);
        next.quotes = self.quotes;
        next.setup = self.setup;
        next
    }

    /// One turn, which must be applied if there is one. What it released.
    fn turn(&mut self) -> Option<Vec<OutputData<CommandData>>> {
        let before = self.runner.release_mut().inner_mut().0.len();
        match run(self.runner.turn(&mut self.feed)).unwrap() {
            Turned::Idle => None,
            Turned::Committed { disposition, .. } => {
                assert_eq!(disposition, Disposition::Applied);
                Some(self.runner.release_mut().inner_mut().0[before..].to_vec())
            }
            other @ (Turned::ShutDown | Turned::AlreadyRecorded { .. }) => panic!("{other:?}"),
        }
    }

    /// Every turn there is to run. What they released.
    fn drain(&mut self) -> Vec<OutputData<CommandData>> {
        let mut released = Vec::new();
        while let Some(outputs) = self.turn() {
            released.extend(outputs);
        }
        released
    }

    fn push(&mut self, at: i64, input: Input) {
        self.clock.0.set(at);
        self.feed.0.push_back(External::new(FEED, None, input).unwrap());
    }

    fn step(&mut self, at: i64, input: Input) -> Vec<OutputData<CommandData>> {
        self.push(at, input);
        self.drain()
    }

    fn quote_input(&mut self, at: i64, bid: &str) -> Input {
        self.quotes += 1;
        let quote = data::quote(self.quotes, at * 1_000_000, bid, "10");
        Input::Market(MarketData::Observation(quote))
    }

    fn quote(&mut self, at: i64, bid: &str) -> Vec<OutputData<CommandData>> {
        let input = self.quote_input(at, bid);
        self.step(at, input)
    }

    fn operator(command: OperatorCommand, id: &str) -> Input {
        Input::Operator(OperatorInput {
            command_id: CommandId::new(id).unwrap(),
            principal: OPERATOR,
            command,
        })
    }

    fn report(&mut self, scope: orders::Scope, id: &str, at: i64) {
        self.report_with(scope, id, at, None);
    }

    fn report_with(&mut self, scope: orders::Scope, id: &str, at: i64, open: Option<ReconciliationRow>) {
        let request_id = CommandId::new(id).unwrap();
        self.step(at, Self::operator(OperatorCommand::Reconcile { scope }, id));
        let cash = ReconciliationRow::Cash(Balance::new(Decimal::from(1_000), usd()));
        let rows: Vec<_> = open.into_iter().chain([cash]).collect();
        let count = rows.len() as u64;
        for row in rows {
            let fact = VenueFact::ReconciliationRow {
                request_id,
                scope,
                row,
            };
            self.step(at, Input::Venue(fact));
        }
        let end = VenueFact::ReconciliationEnd {
            request_id,
            scope,
            rows: count,
            cutoff: ms(at),
            complete: true,
        };
        self.step(at, Input::Venue(end));
    }

    /// Started, reconciled and released by the operator.
    fn active() -> Self {
        Self::activated(Setup::default())
    }

    fn activated(setup: Setup) -> Self {
        let mut process = Self::new(setup);
        process.drain();
        let venue = ids::VenueId::new("V1").unwrap();
        let session = VenueFact::SessionStatus {
            venue,
            connected: true,
        };
        process.step(100, Input::Venue(session));
        process.quote(100, "10");
        process.report(account(), "report-1", 110);
        process.report(orders::Scope::new("V1", "A2").unwrap(), "report-2", 111);
        let release = OperatorCommand::ReleaseHold {
            source: Engine::Kernel,
            scope: Scope::Node,
            reason: Reason::Startup,
        };
        process.step(112, Self::operator(release, "release-1"));
        assert_eq!(process.trading(), TradingState::Active);
        process
    }

    /// Three working orders and a kill of the node, up to the first cancel of its sweep.
    fn in_a_sweep() -> Self {
        let mut process = Self::active();
        for at in [200, 201, 202] {
            assert_eq!(commands(&process.quote(at, BUY_NOW)), 1);
        }
        let kill = OperatorCommand::Kill { scope: Scope::Node };
        // What is due by then runs first.
        process.clock.0.set(300);
        process.drain();
        process.push(300, Self::operator(kill, "kill-1"));
        assert_eq!(commands(&process.turn().unwrap()), 0);
        // The runner asks for the sweep by itself.
        assert_eq!(commands(&process.turn().unwrap()), 1);
        process
    }

    fn trading(&self) -> TradingState {
        self.runner
            .node()
            .read(|state| state.get().views().controls.get().state_at(RiskScope::Node))
    }

    fn holds(&self) -> Vec<HoldReason> {
        self.runner.node().read(|state| {
            let controls = state.get().views().controls;
            controls.get().holds().map(|hold| hold.key.reason()).collect()
        })
    }

    /// The committed state as the bytes of its snapshot.
    fn document(&self) -> Vec<u8> {
        let node = self.runner.node();
        let mut data = node.empty_data();
        let snapshot = node.snapshot(STREAM, MANIFEST, &mut data).unwrap();
        let mut bytes = vec![0; limits().snapshot_bytes()];
        let len = Codec::new(limits())
            .encode_snapshot(&snapshot, &mut bytes)
            .unwrap();
        bytes.truncate(len);
        bytes
    }
}

fn commands(outputs: &[OutputData<CommandData>]) -> usize {
    outputs
        .iter()
        .filter(|output| matches!(output, OutputData::Command(_)))
        .count()
}

fn filled(order: &str, at: i64) -> Input {
    Input::Venue(VenueFact::Execution(Execution {
        scope: account(),
        instrument: instrument("ACME"),
        client_order_id: ClientOrderId::new(order).unwrap(),
        side: OrderSide::Buy,
        fill: Fill {
            execution_id: ExecutionId::new("exec-1").unwrap(),
            quantity: Quantity::from_decimal(Decimal::ONE).unwrap(),
            price: Price::from_decimal(Decimal::from(10)).unwrap(),
            executed_at: ms(at),
        },
        currency: usd(),
    }))
}

/// A history with a snapshot in its middle: orders before and after it, and a fill.
fn lived() -> Process {
    let mut process = Process::active();
    process.quote(200, BUY_NOW);
    process.quote(201, BUY_NOW);
    run(process.runner.store_snapshot()).unwrap();
    process.step(202, filled("a", 202));
    process.quote(203, BUY_NOW);
    process
}

#[test]
fn a_restart_from_a_snapshot_and_one_from_the_journal_alone_go_on_alike() {
    let went_on = [RestoreFrom::LatestSnapshot, RestoreFrom::Genesis].map(|from| {
        let live = lived();
        let state = live.document();
        let mut process = live.restart(from);
        assert_eq!(process.document(), state, "{from:?}");

        let mut released = process.drain();
        released.extend(process.quote(400, BUY_NOW));
        let kill = OperatorCommand::Kill { scope: Scope::Node };
        released.extend(process.step(401, Process::operator(kill, "kill-1")));
        (released, process.document())
    });
    let [(snapshot, snapshot_state), (journal, journal_state)] = went_on;
    assert!(commands(&snapshot) >= 2, "{snapshot:?}");
    assert_eq!(snapshot, journal);
    assert_eq!(snapshot_state, journal_state);
}

#[test]
fn a_restart_in_a_kills_sweep_lets_the_remaining_cancels_leave_by_themselves() {
    for from in [RestoreFrom::LatestSnapshot, RestoreFrom::Genesis] {
        let mut process = Process::in_a_sweep();
        run(process.runner.store_snapshot()).unwrap();
        let mut process = process.restart(from);
        // Nothing is queued.
        assert_eq!(commands(&process.drain()), 2, "{from:?}");
    }
}

#[test]
fn a_start_after_a_restore_is_halted_and_asks_for_waiting_work_itself() {
    let mut process = Process::in_a_sweep();
    run(process.runner.store_snapshot()).unwrap();
    let mut process = process.restart(RestoreFrom::LatestSnapshot);
    // The first turn is `Start`.
    assert_eq!(commands(&process.turn().unwrap()), 0);
    assert_eq!(process.trading(), TradingState::Halted);
    assert!(process.holds().contains(&HoldReason::Startup));
    assert_eq!(commands(&process.turn().unwrap()), 1);

    // An active node without waiting work is halted too, and has nothing to ask for.
    let mut process = Process::active().restart(RestoreFrom::Genesis);
    process.drain();
    assert_eq!(process.trading(), TradingState::Halted);
    assert!(process.holds().contains(&HoldReason::Startup));
}

#[test]
fn no_turn_of_the_runner_allocates_after_a_restore() {
    let mut process = Process::in_a_sweep();
    run(process.runner.store_snapshot()).unwrap();
    let mut process = process.restart(RestoreFrom::LatestSnapshot);
    // `Start`, then the two remaining cancels.
    for expected in [0, 1, 1] {
        let before = process.runner.release_mut().inner_mut().0.len();
        let allocated = allocation_counter::measure(|| {
            let turned = run(process.runner.turn(&mut process.feed)).unwrap();
            assert!(matches!(turned, Turned::Committed { .. }));
        });
        assert_eq!(
            commands(&process.runner.release_mut().inner_mut().0[before..]),
            expected
        );
        assert_eq!(allocated.count_total, 0);
    }
}

impl Process {
    fn dispatch(&mut self) -> Dispatched {
        run(self.runner.dispatch()).unwrap()
    }

    fn sent(&mut self) -> usize {
        self.runner.release_mut().port_mut().sent.len()
    }

    fn status(&self, id: &str) -> Option<Status> {
        let id = ClientOrderId::new(id).unwrap();
        self.runner.node().read(|state| {
            let execution = state.get().views().execution;
            execution.get().order(&id).map(|tracked| tracked.order().status())
        })
    }

    fn place_send(&self, id: &str) -> Option<SendState> {
        let id = ClientOrderId::new(id).unwrap();
        self.runner.node().read(|state| {
            let execution = state.get().views().execution;
            execution
                .get()
                .order(&id)
                .and_then(|tracked| tracked.place())
                .map(|place| place.send)
        })
    }

    /// Reconcile both accounts, with `working` as the first one's open order, and release the
    /// start-up hold.
    fn release_startup(&mut self, working: Option<&str>) {
        let at = self.clock.0.get() + 10;
        let venue = ids::VenueId::new("V1").unwrap();
        let session = VenueFact::SessionStatus {
            venue,
            connected: true,
        };
        self.step(at, Input::Venue(session));
        self.quote(at, "10");
        let open = working.map(|id| ReconciliationRow::Order {
            client_order_id: ClientOrderId::new(id).unwrap(),
            venue_order_id: ids::VenueOrderId::new("venue-1").unwrap(),
            quantity: Quantity::from_decimal(Decimal::ONE).unwrap(),
            filled: Size::ZERO,
            phase: CONTINUOUS,
        });
        self.report_with(account(), "report-3", at + 1, open);
        let other = orders::Scope::new("V1", "A2").unwrap();
        self.report_with(other, "report-4", at + 2, None);
        let release = OperatorCommand::ReleaseHold {
            source: Engine::Kernel,
            scope: Scope::Node,
            reason: Reason::Startup,
        };
        self.step(at + 3, Self::operator(release, "release-2"));
    }

    fn reservations(&self) -> usize {
        self.runner
            .node()
            .read(|state| state.get().views().risk.get().reservations().len())
    }
}

#[test]
fn a_place_the_guard_holds_is_closed_as_never_sent() {
    let mut process = Process::active();
    assert_eq!(commands(&process.quote(200, BUY_NOW)), 1);
    // Past the command's deadline when it comes to be sent.
    process.clock.0.set(6_000);
    let held = process.dispatch();
    assert!(
        matches!(
            held,
            Dispatched::Held {
                code: Code::CommandExpired,
                ..
            }
        ),
        "{held:?}"
    );
    process.drain();
    assert_eq!(process.status("a"), Some(Status::NeverSent));
    assert_eq!(process.reservations(), 0);
    assert_eq!(process.dispatch(), Dispatched::Idle);
    assert_eq!(process.sent(), 0);

    // The check is replayed from the journal like any other input.
    let state = process.document();
    let process = process.restart(RestoreFrom::Genesis);
    assert_eq!(process.document(), state);
}

#[test]
fn an_eligible_place_is_sent_once_and_what_the_port_answers_never_refuses_it() {
    let unsent = Transport::NotSent(Code::VenueUnreachable);
    let unknown = Transport::Called(CommandOutcome::Unknown);
    for transport in [unsent, unknown] {
        let mut process = Process::active();
        process.quote(200, BUY_NOW);
        let Dispatched::Sent { record } = process.dispatch() else {
            panic!("eligible")
        };
        assert_eq!(process.sent(), 1);
        let result = SendResult {
            record,
            transport: transport.clone(),
        };
        process.runner.release_mut().port_mut().results.push_back(result);
        process.dispatch();
        process.drain();
        assert_eq!(process.status("a"), Some(Status::PendingNew), "{transport:?}");
        assert_eq!(process.reservations(), 1);
        assert_eq!(process.dispatch(), Dispatched::Idle);
        assert_eq!(process.sent(), 1);
    }
}

#[test]
fn a_command_left_by_an_earlier_process_is_never_sent_again_nor_refused() {
    let mut process = Process::active();
    process.quote(200, BUY_NOW);
    let mut process = process.restart(RestoreFrom::Genesis);
    // The Start turn hands the dispatcher what is owed.
    process.drain();
    assert!(matches!(process.dispatch(), Dispatched::Returned { .. }));
    process.drain();
    assert_eq!(process.status("a"), Some(Status::PendingNew));
    assert_eq!(process.sent(), 0);
}

#[test]
fn an_application_cannot_claim_that_a_command_was_not_sent() {
    let mut process = Process::active();
    let check = LifecycleInput::DeliveryCheck {
        record: journal::RecordSeq::FIRST,
        command_id: CommandId::new("node-a-1").unwrap(),
        client_order_id: ClientOrderId::new("a").unwrap(),
        code: Code::StaleClearance,
    };
    assert_eq!(process.runner.request(check), Err(RequestError::RunnersOwn));
}

/// A venue whose "not found" is final.
fn final_absence() -> Setup {
    Setup {
        final_absence: true,
        ..Setup::default()
    }
}

/// How a place that nothing reported as sent came to be given back.
#[derive(Debug, Clone, Copy)]
enum Lost {
    /// Committed, and the process ended before it was sent.
    Restart,
    /// The port answers that it did not send it.
    NotSent,
}

/// The venue's answer to the question about it.
#[derive(Debug, Clone, Copy)]
enum Answer {
    NotFound,
    Acknowledged,
}

/// A place given back to the node: its outcome is unknown and the venue is asked about it.
fn given_back(lost: Lost) -> (Process, CommandId) {
    let mut process = Process::activated(final_absence());
    process.quote(200, BUY_NOW);
    let released = match lost {
        Lost::Restart => {
            process = process.restart(RestoreFrom::Genesis);
            // The Start turn hands the dispatcher what is owed.
            process.drain();
            assert!(matches!(process.dispatch(), Dispatched::Returned { .. }));
            process.drain()
        }
        Lost::NotSent => {
            let Dispatched::Sent { record } = process.dispatch() else {
                panic!("eligible")
            };
            let transport = Transport::NotSent(Code::VenueUnreachable);
            let result = SendResult { record, transport };
            process.runner.release_mut().port_mut().results.push_back(result);
            process.dispatch();
            process.drain()
        }
    };
    let asked = released.iter().find_map(|output| match output {
        OutputData::Fact(Fact::VenueQuery(Query::Command {
            command_id,
            client_order_id,
            ..
        })) if client_order_id.as_str() == "a" => Some(*command_id),
        OutputData::Command(_) | OutputData::Fact(_) | OutputData::Notice(_) | OutputData::HoldRequest(_) => {
            None
        }
    });
    let command_id = asked.unwrap_or_else(|| panic!("{lost:?}: no question in {released:?}"));
    assert_eq!(commands(&released), 0);
    assert!(matches!(process.place_send("a"), Some(SendState::Unknown { .. })));
    assert_eq!(process.status("a"), Some(Status::PendingNew));
    assert_eq!(process.reservations(), 1);
    (process, command_id)
}

#[test]
fn a_place_given_back_is_unknown_until_the_venue_answers_and_then_start_up_can_be_released() {
    for lost in [Lost::Restart, Lost::NotSent] {
        for answer in [Answer::NotFound, Answer::Acknowledged] {
            let (mut process, command_id) = given_back(lost);
            let client_order_id = ClientOrderId::new("a").unwrap();
            let at = process.clock.0.get() + 10;
            let fact = match answer {
                Answer::NotFound => VenueFact::CommandNotFound {
                    scope: account(),
                    command_id,
                    client_order_id,
                    observed_at: ms(at),
                },
                Answer::Acknowledged => VenueFact::Order {
                    scope: account(),
                    client_order_id,
                    event: OrderEvent::Acknowledged,
                },
            };
            process.step(at, Input::Venue(fact));
            let (status, reserved, working) = match answer {
                Answer::NotFound => (Status::NeverSent, 0, None),
                Answer::Acknowledged => (Status::Working, 1, Some("a")),
            };
            assert_eq!(process.status("a"), Some(status), "{lost:?} {answer:?}");
            assert_eq!(process.reservations(), reserved, "{lost:?} {answer:?}");

            // A restart holds the node again, and what it recorded replays.
            let state = process.document();
            let mut process = process.restart(RestoreFrom::Genesis);
            assert_eq!(process.document(), state);
            process.drain();
            // The process ended before the give-back was settled, so it returns once more.
            assert!(matches!(process.dispatch(), Dispatched::Returned { .. }));
            process.drain();
            assert_eq!(process.dispatch(), Dispatched::Idle);
            assert_eq!(process.status("a"), Some(status), "{lost:?} {answer:?}");
            assert_eq!(process.sent(), 0);
            process.release_startup(working);
            assert!(
                !process.holds().contains(&HoldReason::Startup),
                "{lost:?} {answer:?}"
            );
        }
    }
}

#[test]
fn without_final_absence_a_command_given_back_stays_unknown_when_not_found() {
    let mut process = Process::active();
    process.quote(200, BUY_NOW);
    let mut process = process.restart(RestoreFrom::Genesis);
    process.drain();
    process.dispatch();
    process.drain();
    let fact = VenueFact::CommandNotFound {
        scope: account(),
        command_id: CommandId::new("node-a-1").unwrap(),
        client_order_id: ClientOrderId::new("a").unwrap(),
        observed_at: ms(process.clock.0.get() + 10),
    };
    process.step(process.clock.0.get() + 10, Input::Venue(fact));
    assert_eq!(process.status("a"), Some(Status::PendingNew));
    assert_eq!(process.reservations(), 1);
}

#[test]
fn an_operators_cancel_held_past_its_deadline_is_reported_and_the_order_still_works() {
    let mut process = Process::active();
    process.quote(200, BUY_NOW);
    assert!(matches!(process.dispatch(), Dispatched::Sent { .. }));
    let client_order_id = ClientOrderId::new("a").unwrap();
    let acknowledged = VenueFact::Order {
        scope: account(),
        client_order_id,
        event: OrderEvent::Acknowledged,
    };
    process.step(201, Input::Venue(acknowledged));
    let cancel = OperatorCommand::Cancel { client_order_id };
    assert_eq!(
        commands(&process.step(202, Process::operator(cancel, "cancel-1"))),
        1
    );

    process.clock.0.set(60_000);
    let Dispatched::Held { code, command_id, .. } = process.dispatch() else {
        panic!("past its deadline")
    };
    assert_eq!(code, Code::CommandExpired);
    let released = process.drain();
    let reported = released.iter().any(|output| {
        matches!(output, OutputData::Fact(Fact::Rejected(error))
            if error.code == code
                && error.correlation.command_id == Some(command_id)
                && error.correlation.client_order_id == Some(client_order_id))
    });
    assert!(reported, "{released:?}");
    assert_eq!(process.status("a"), Some(Status::Working));
    assert_eq!(process.sent(), 1);
}
