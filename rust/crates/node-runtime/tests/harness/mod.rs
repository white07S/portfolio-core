//! A node and its production chain driven by the commit runner over a journal in memory, with
//! fake ports, shared by the tests that run it live and restart it from what it committed.

#![allow(
    dead_code,
    unreachable_pub,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::result_large_err,
    reason = "shared by test files, each using some; tests fail by panicking"
)]

use std::cell::Cell;
use std::collections::VecDeque;
use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use crate::chain::common::{OPERATOR, account, instrument};
use crate::chain::market::{AUCTION, CONTINUOUS, ns};
use crate::chain::{REOPENED, Setup, compose, data, ms, usd};
use cache::{Read, Write};
use clock::{Clock, Timestamp};
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use controls_engine::ControlsState;
use controls_engine::{Reason as HoldReason, TradingState};
use data_engine::DataState;
use data_engine::Value;
use execution_engine::SendState;
use execution_engine::{Command, ExecutionState};
use journal::{
    BuildId, Capacity, Codec, Destination, Disposition, Frame, Journal as _, Limits, Manifest, ManifestData,
    ManifestId, MemoryStore, RecordSeq, StreamId,
};
use market_data::{Header, Quote};
use money::{Price, Quantity, Size};
use node::{
    Books, BreachCause, Cleared, Code, CommandData, ControlsEmitter, ControlsViews, DataEmitter, DataViews,
    DurableTurn, Engine, Engines, Event, ExecutionEmitter, ExecutionViews, FillViews, HoldRequest, Input,
    LifecycleInput, MarketData, Node, OperatorCommand, OperatorInput, OrderChange, OutputData, Passed,
    PortfolioEmitter, PortfolioViews, Production, ProductionChain, ProductionGuard, Reason, ReceivedInput,
    ReconciliationRow, RiskEmitter, RiskViews, Scope, SourceTag, StrategyEmitter, StrategyViews, TurnError,
    VenueFact, Verdict, Views, decode_turn,
};
use node_runtime::{
    Arrivals, CommandIdentity, Config, Dispatch, Dispatched, Dispatcher, External, OrdersPort, Release,
    RestoreFrom, Runner, SendResult, Turned, restore,
};
use orders::{Execution, Fill, Status};
use portfolio::Balance;
use portfolio_engine::PortfolioState;
use risk_engine::RiskScope;
use risk_engine::RiskState;
use rust_decimal::Decimal;
use strategy_engine::{Context as Called, Emitter, Proposal, Strategy, StrategyFault};
use strategy_engine::{Intent, OrderFact, StrategyState};

pub(crate) const STREAM: StreamId = StreamId::new([1; 16]);
pub(crate) const MANIFEST: ManifestId = ManifestId::new([2; 16]);
pub(crate) const OWN: SourceTag = SourceTag::new(0);
pub(crate) const FEED: SourceTag = SourceTag::new(1);
/// The bids of a quote at which [`Quoted`] proposes an order of its instrument: a buy or a sale
/// in continuous trading, a buy in the closing auction and a buy after the weekend.
pub(crate) const BUY_NOW: &str = "9.99";
pub(crate) const SELL_NOW: &str = "9.98";
pub(crate) const AUCTION_NOW: &str = "9.97";
pub(crate) const REOPENED_NOW: &str = "9.96";
/// A buy of [`LARGE`], which costs more than the book's cash.
pub(crate) const LARGE_NOW: &str = "9.95";
const LARGE: i64 = 200;
/// Propose the quoted size, so tests can vary terms through replayable inputs.
pub(crate) const BUY_SIZE: &str = "9.94";
pub(crate) const SELL_SIZE: &str = "9.93";

thread_local! {
    /// The last fact about its orders that the strategy was told, by the test's own thread.
    static TOLD: Cell<Option<OrderFact>> = const { Cell::new(None) };
}

/// The last fact about its orders that the strategy was told.
pub(crate) fn told() -> Option<OrderFact> {
    TOLD.with(Cell::get)
}

/// A strategy that decides from its input and its own saved byte alone, so that a replay
/// proposes what the live run did.
pub(crate) struct Quoted;

impl Strategy for Quoted {
    fn on_event<O: strategy_engine::Output>(
        &self,
        context: &Called<'_>,
        state: &mut [u8],
        out: &mut Emitter<'_, O>,
    ) -> Result<(), StrategyFault> {
        if let strategy_engine::Event::Order(fact) = context.event {
            TOLD.with(|told| told.set(Some(fact)));
        }
        let strategy_engine::Event::Observation(admitted) = context.event else {
            return Ok(());
        };
        let Value::Quote(quote) = admitted.observation.value else {
            return Ok(());
        };
        let Some((bid, size)) = quote.bid else {
            return Ok(());
        };
        let at = |text: &str| bid == Price::from_decimal(text.parse().unwrap()).unwrap();
        let (side, phase) = if at(BUY_NOW) || at(LARGE_NOW) || at(BUY_SIZE) {
            (OrderSide::Buy, CONTINUOUS)
        } else if at(SELL_NOW) || at(SELL_SIZE) {
            (OrderSide::Sell, CONTINUOUS)
        } else if at(AUCTION_NOW) {
            (OrderSide::Buy, AUCTION)
        } else if at(REOPENED_NOW) {
            (OrderSide::Buy, REOPENED)
        } else {
            return Ok(());
        };
        let id = ["a", "b", "c", "d", "e", "f", "g", "h"][usize::from(state[0])];
        state[0] += 1;
        out.place(Proposal {
            client_order_id: ClientOrderId::new(id).unwrap(),
            account: account(),
            instrument: quote.header.instrument,
            side,
            quantity: if at(BUY_SIZE) || at(SELL_SIZE) {
                size
            } else {
                Quantity::from_decimal(Decimal::from(if at(LARGE_NOW) { LARGE } else { 1 })).unwrap()
            },
            // A sale priced above the reference is not proved to reduce anything.
            limit: Price::from_decimal(Decimal::from(if side == OrderSide::Sell { 9 } else { 10 })).unwrap(),
            phase,
            deadline: ns(9_000_000_000),
        })?;
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Wound(pub(crate) Rc<Cell<i64>>);

impl Clock for Wound {
    fn now(&self) -> Timestamp {
        ms(self.0.get())
    }
}

/// The records of what was committed.
pub(crate) struct Released(pub(crate) Vec<OutputData<CommandData>>);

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
pub(crate) struct Port {
    pub(crate) sent: Vec<CommandData>,
    pub(crate) results: VecDeque<SendResult>,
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

pub(crate) const ORDERS: Destination = Destination(1);

#[derive(Default)]
pub(crate) struct Feed {
    inputs: VecDeque<External>,
    /// A gap still to be reported.
    pub(crate) gap: Option<SourceTag>,
    pub(crate) ended: bool,
}

impl Arrivals for Feed {
    fn poll_input(&mut self, _: &mut Context<'_>) -> Poll<External> {
        self.inputs.pop_front().map_or(Poll::Pending, Poll::Ready)
    }

    fn poll_gap(&mut self, _: &mut Context<'_>) -> Poll<SourceTag> {
        self.gap.take().map_or(Poll::Pending, Poll::Ready)
    }

    fn source_ended(&self) -> bool {
        self.ended
    }
}

pub(crate) fn run<T>(future: impl Future<Output = T>) -> T {
    let mut future = pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}

pub(crate) fn limits() -> Limits {
    Limits::new(64, 4 * 1024, 256 * 1024).unwrap()
}

pub(crate) fn config() -> Config {
    Config {
        stream: STREAM,
        manifest: MANIFEST,
        source: OWN,
        limits: limits(),
        ingress: NonZeroUsize::new(4).unwrap(),
    }
}

pub(crate) fn manifest() -> Manifest<u32, (), (), (), ()> {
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

pub(crate) fn store() -> MemoryStore {
    let capacity = Capacity {
        turns: 512,
        bytes: 4 * 1024 * 1024,
        obligations: 64,
    };
    MemoryStore::new(Codec::new(limits()), &manifest(), capacity).unwrap()
}

pub(crate) type Sending<P> = Dispatcher<CommandData, Released, P, ProductionGuard>;

pub(crate) type Subject<P> = Runner<ProductionChain, Faulty, MemoryStore, Wound, Sending<P>>;

/// The engine whose call [`Faulty`] makes fail.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Failing {
    Data,
    Strategy,
    /// Controls applying a hold request.
    Hold,
    Controls,
}

/// The turns to fail: the time of the turn in milliseconds and the engine that fails it.
pub(crate) type Faults = &'static [(i64, Failing)];

/// The production chain, failing the turns of `faults`. The choice depends on the recorded input
/// alone, so that a replay fails the turns the live run did.
pub(crate) struct Faulty {
    chain: Production<Quoted>,
    faults: Faults,
}

impl Faulty {
    fn fails(&self, at: Failing, received: &ReceivedInput) -> Result<(), TurnError> {
        if !self
            .faults
            .iter()
            .any(|(now, engine)| ms(*now) == received.now && *engine == at)
        {
            return Ok(());
        }
        Err(TurnError {
            code: Code::CapacityReached,
            scope: Scope::Node,
            correlation: node::Correlation::default(),
        })
    }
}

#[rustfmt::skip]
impl Engines<ProductionChain> for Faulty {
    fn data(&mut self, a: &ReceivedInput, b: Event<'_>, c: Write<'_, DataState>,
        d: DataViews<'_, ProductionChain>, e: DataEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.fails(Failing::Data, a)?;
        self.chain.data(a, b, c, d, e)
    }
    fn strategy(&mut self, a: &ReceivedInput, b: Event<'_>, c: Write<'_, StrategyState>,
        d: StrategyViews<'_, ProductionChain>, e: StrategyEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.fails(Failing::Strategy, a)?;
        self.chain.strategy(a, b, c, d, e)
    }
    fn disposition(&mut self, a: &ReceivedInput, b: &OrderChange, c: Write<'_, StrategyState>,
        d: StrategyViews<'_, ProductionChain>, e: StrategyEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.disposition(a, b, c, d, e)
    }
    fn continuation(&self, a: Views<'_, ProductionChain>) -> Option<LifecycleInput> {
        self.chain.continuation(a)
    }
    fn breaches(&mut self, a: &ReceivedInput, b: BreachCause, c: Read<'_, RiskState>,
        d: RiskViews<'_, ProductionChain>, e: RiskEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.breaches(a, b, c, d, e)
    }
    fn risk(&mut self, a: &ReceivedInput, b: Event<'_>, c: Write<'_, RiskState>,
        d: RiskViews<'_, ProductionChain>, e: RiskEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.risk(a, b, c, d, e)
    }
    fn check(&mut self, a: &ReceivedInput, b: Intent, c: Write<'_, RiskState>,
        d: RiskViews<'_, ProductionChain>, e: RiskEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.check(a, b, c, d, e)
    }
    fn controls(&mut self, a: &ReceivedInput, b: Event<'_>, c: Write<'_, ControlsState>,
        d: ControlsViews<'_, ProductionChain>, e: ControlsEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.fails(Failing::Controls, a)?;
        self.chain.controls(a, b, c, d, e)
    }
    fn clear(&mut self, a: &ReceivedInput, b: Passed, c: Write<'_, ControlsState>,
        d: ControlsViews<'_, ProductionChain>, e: ControlsEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.clear(a, b, c, d, e)
    }
    fn apply_hold(&mut self, a: &ReceivedInput, b: HoldRequest, c: Write<'_, ControlsState>,
        d: ControlsViews<'_, ProductionChain>, e: ControlsEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.fails(Failing::Hold, a)?;
        self.chain.apply_hold(a, b, c, d, e)
    }
    fn preventative(&mut self, a: &ReceivedInput, b: Write<'_, ControlsState>,
        c: ControlsViews<'_, ProductionChain>, d: ControlsEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.preventative(a, b, c, d)
    }
    fn permit(&mut self, a: &ReceivedInput, b: &Command, c: Read<'_, ControlsState>,
        d: ControlsViews<'_, ProductionChain>, e: ControlsEmitter<'_, ProductionChain>) -> Result<Verdict, TurnError> {
        self.chain.permit(a, b, c, d, e)
    }
    fn place(&mut self, a: &ReceivedInput, b: Cleared, c: Write<'_, ExecutionState>,
        d: ExecutionViews<'_, ProductionChain>, e: ExecutionEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.place(a, b, c, d, e)
    }
    fn execution(&mut self, a: &ReceivedInput, b: Event<'_>, c: Write<'_, ExecutionState>,
        d: ExecutionViews<'_, ProductionChain>, e: ExecutionEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.execution(a, b, c, d, e)
    }
    fn fill(&mut self, a: &ReceivedInput, b: &Execution, c: Write<'_, ExecutionState>,
        d: Books<'_, PortfolioState>, e: FillViews<'_, ProductionChain>,
        f: ExecutionEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.fill(a, b, c, d, e, f)
    }
    fn portfolio(&mut self, a: &ReceivedInput, b: Event<'_>, c: Write<'_, PortfolioState>,
        d: PortfolioViews<'_, ProductionChain>, e: PortfolioEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.portfolio(a, b, c, d, e)
    }
}

/// A running node, its clock and its feed, sending through `P`.
pub(crate) struct Process<P = Port> {
    pub(crate) runner: Subject<P>,
    pub(crate) clock: Wound,
    pub(crate) feed: Feed,
    pub(crate) quotes: u64,
    pub(crate) setup: Setup,
    faults: Faults,
    /// Turns committed as not applied.
    pub(crate) failed: usize,
    /// Turns committed by this process and those it was restarted from.
    pub(crate) turns: usize,
    /// Store a snapshot once this many turns are committed.
    pub(crate) snapshot_after: Option<usize>,
}

impl Process {
    pub(crate) fn over(
        node: Node<ProductionChain>,
        chain: Production<Quoted>,
        journal: MemoryStore,
        at: i64,
    ) -> Self {
        Self::failing(node, chain, journal, at, &[])
    }

    fn failing(
        node: Node<ProductionChain>,
        chain: Production<Quoted>,
        journal: MemoryStore,
        at: i64,
        faults: Faults,
    ) -> Self {
        Self::wired(node, chain, journal, at, faults, Port::default())
    }

    /// Started, reconciled and released by the operator.
    pub(crate) fn active() -> Self {
        Self::activated(Setup::default())
    }

    pub(crate) fn activated(setup: Setup) -> Self {
        let mut process = Self::new(setup);
        process.activate();
        process
    }

    /// Three working orders and a kill of the node, up to the first cancel of its sweep.
    pub(crate) fn in_a_sweep() -> Self {
        let mut process = Self::active();
        for at in [200, 201, 202] {
            assert_eq!(commands(&process.quote(at, BUY_NOW)), 1);
        }
        let kill = OperatorCommand::Kill { scope: Scope::Node };
        // What is due by then runs first.
        process.clock.0.set(300);
        process.drain();
        process.push(300, <Process>::operator(kill, "kill-1"));
        assert_eq!(commands(&process.turn().unwrap()), 0);
        // The runner asks for the sweep by itself.
        assert_eq!(commands(&process.turn().unwrap()), 1);
        process
    }

    pub(crate) fn operator(command: OperatorCommand, id: &str) -> Input {
        Input::Operator(OperatorInput {
            command_id: CommandId::new(id).unwrap(),
            principal: OPERATOR,
            expires_at: clock::Timestamp::from_unix_nanos(3_000_000_000_000),
            command,
        })
    }

    pub(crate) fn new(setup: Setup) -> Self {
        Self::with_faults(setup, &[])
    }

    pub(crate) fn with_faults(setup: Setup, faults: Faults) -> Self {
        let (node, chain) = compose(setup, None, Quoted);
        let mut process = Self::failing(node, chain, store(), 100, faults);
        process.setup = setup;
        process
    }

    /// A new process over the journal of this one, which is gone.
    pub(crate) fn restart(self, from: RestoreFrom) -> Self {
        self.restart_with(from, Port::default())
    }
}

impl<P: OrdersPort<CommandData>> Process<P> {
    /// As [`Process::restart`], sending through `port`.
    pub(crate) fn restart_with<Q: OrdersPort<CommandData>>(
        mut self,
        from: RestoreFrom,
        port: Q,
    ) -> Process<Q> {
        let mut journal = std::mem::replace(self.runner.journal_mut(), store());
        let (node, chain) = compose(self.setup, None, Quoted);
        let chain = Faulty {
            chain,
            faults: self.faults,
        };
        let (node, chain) = run(restore(node, chain, &mut journal, &manifest(), &config(), from)).unwrap();
        let at = self.clock.0.get() + 10;
        let mut next = Process::wired(node, chain.chain, journal, at, self.faults, port);
        next.failed = self.failed;
        next.turns = self.turns;
        next.quotes = self.quotes;
        next.setup = self.setup;
        next
    }
}

impl<P: OrdersPort<CommandData>> Process<P> {
    fn wired(
        node: Node<ProductionChain>,
        chain: Production<Quoted>,
        journal: MemoryStore,
        at: i64,
        faults: Faults,
        port: P,
    ) -> Self {
        let clock = Wound(Rc::new(Cell::new(at)));
        let released = Released(Vec::with_capacity(4096));
        let capacity = NonZeroUsize::new(8).unwrap();
        let guard = chain.dispatch_guard();
        let released = Dispatcher::try_new(released, port, guard, ORDERS, capacity).unwrap();
        let chain = Faulty { chain, faults };
        let runner = Runner::try_new(node, chain, journal, clock.clone(), released, config()).unwrap();
        Self {
            runner,
            clock,
            feed: Feed::default(),
            quotes: 0,
            setup: Setup::default(),
            faults,
            failed: 0,
            turns: 0,
            snapshot_after: None,
        }
    }

    /// A new node on `port`, not yet started.
    pub(crate) fn with_port(setup: Setup, port: P) -> Self {
        let (node, chain) = compose(setup, None, Quoted);
        let mut process = Self::wired(node, chain, store(), 100, &[], port);
        process.setup = setup;
        process
    }

    /// One turn, which must be applied if there is one and no turn is to be failed. What it
    /// released.
    pub(crate) fn turn(&mut self) -> Option<Vec<OutputData<CommandData>>> {
        let before = self.runner.release_mut().inner_mut().0.len();
        let mut turned = None;
        let allocated = allocation_counter::measure(|| {
            turned = Some(run(self.runner.turn(&mut self.feed)));
        });
        // Every turn of every test that uses this harness, restored or not.
        assert_eq!(allocated.count_total, 0);
        match turned.unwrap().unwrap() {
            Turned::Idle => None,
            Turned::Committed { disposition, .. } => {
                if disposition != Disposition::Applied {
                    assert!(!self.faults.is_empty(), "{disposition:?}");
                    self.failed += 1;
                }
                self.turns += 1;
                if self.snapshot_after == Some(self.turns) {
                    run(self.runner.store_snapshot()).unwrap();
                }
                Some(self.runner.release_mut().inner_mut().0[before..].to_vec())
            }
            other @ (Turned::ShutDown | Turned::AlreadyRecorded { .. }) => panic!("{other:?}"),
        }
    }

    /// Every turn there is to run. What they released.
    pub(crate) fn drain(&mut self) -> Vec<OutputData<CommandData>> {
        let mut released = Vec::new();
        while let Some(outputs) = self.turn() {
            released.extend(outputs);
        }
        released
    }

    pub(crate) fn push(&mut self, at: i64, input: Input) {
        self.push_from(FEED, at, input);
    }

    pub(crate) fn push_from(&mut self, source: SourceTag, at: i64, input: Input) {
        self.clock.0.set(at);
        self.feed
            .inputs
            .push_back(External::new(source, None, input).unwrap());
    }

    pub(crate) fn step(&mut self, at: i64, input: Input) -> Vec<OutputData<CommandData>> {
        self.push(at, input);
        self.drain()
    }

    pub(crate) fn quote_input(&mut self, at: i64, bid: &str) -> Input {
        self.quotes += 1;
        let quote = data::quote(self.quotes, at * 1_000_000, bid, "10");
        Input::Market(MarketData::Observation(quote))
    }

    pub(crate) fn quote(&mut self, at: i64, bid: &str) -> Vec<OutputData<CommandData>> {
        let input = self.quote_input(at, bid);
        self.step(at, input)
    }

    pub(crate) fn report(&mut self, scope: orders::Scope, id: &str, at: i64) {
        self.report_with(scope, id, at, None);
    }

    pub(crate) fn report_with(
        &mut self,
        scope: orders::Scope,
        id: &str,
        at: i64,
        open: Option<ReconciliationRow>,
    ) {
        let request_id = CommandId::new(id).unwrap();
        self.step(at, <Process>::operator(OperatorCommand::Reconcile { scope }, id));
        let cash = ReconciliationRow::Cash(Balance::new(Decimal::from(1_000), usd()));
        // The venue holds the opening euros too, when the book does.
        let euros = self.setup.euro_cash.then(|| {
            ReconciliationRow::Cash(Balance::new(
                Decimal::from(500),
                money::Currency::new("EUR", 2).unwrap(),
            ))
        });
        let left_out = self
            .setup
            .left_out
            .filter(|_| scope == account())
            .map(ReconciliationRow::LeftOut);
        let rows: Vec<_> = left_out
            .into_iter()
            .chain(open)
            .chain([cash])
            .chain(euros)
            .collect();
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
            complete: node::Completeness::ALL,
        };
        self.step(at, Input::Venue(end));
    }

    /// Start, reconcile and release the start-up hold of a new process.
    pub(crate) fn activate(&mut self) {
        let setup = self.setup;
        let process = self;
        process.drain();
        let venue = ids::VenueId::new("V1").unwrap();
        let session = VenueFact::SessionStatus {
            venue,
            connected: true,
        };
        process.step(100, Input::Venue(session));
        process.quote(100, "10");
        if setup.second {
            // Every stream needs a record before start-up can be released.
            let at = 100_000_000;
            let header = Header::new(instrument("OTHER"), FEED, data::at(at), data::at(at));
            let quote = Quote::new(header, data::level("10"), data::level("10"));
            let observation = data::record(Value::Quote(quote), 7, 1);
            process.step(100, Input::Market(MarketData::Observation(observation)));
        }
        process.report(account(), "report-1", 110);
        process.report(orders::Scope::new("V1", "A2").unwrap(), "report-2", 111);
        let release = OperatorCommand::ReleaseHold {
            source: Engine::Kernel,
            scope: Scope::Node,
            reason: Reason::Startup,
        };
        process.step(112, <Process>::operator(release, "release-1"));
        assert_eq!(process.trading(), TradingState::Active);
    }

    pub(crate) fn trading(&self) -> TradingState {
        self.trading_in(RiskScope::Node)
    }

    /// The state of one scope: a halt of the node is not a halt of an account.
    pub(crate) fn trading_in(&self, scope: RiskScope) -> TradingState {
        self.runner
            .node()
            .read(|state| state.get().views().controls.get().state_at(scope))
    }

    pub(crate) fn holds(&self) -> Vec<HoldReason> {
        self.runner.node().read(|state| {
            let controls = state.get().views().controls;
            controls.get().holds().map(|hold| hold.key.reason()).collect()
        })
    }

    /// The committed state as the bytes of its snapshot.
    pub(crate) fn document(&self) -> Vec<u8> {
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

/// The turns of the journal, each decoded from its stored bytes.
pub(crate) fn journalled(journal: &mut MemoryStore) -> Vec<DurableTurn<CommandData>> {
    let codec = Codec::new(limits());
    let mut bytes = vec![0; 1024 * 1024];
    let mut frames = vec![Frame::default(); 256];
    let page = run(journal.read(RecordSeq::BEFORE_FIRST, &mut bytes, &mut frames)).unwrap();
    let mut scratch = vec![0; limits().turn_bytes()];
    let mut rest = bytes.as_slice();
    let turns: Vec<DurableTurn<CommandData>> = frames[..page.turns]
        .iter()
        .map(|frame| {
            let (document, after) = rest.split_at(frame.len);
            rest = after;
            decode_turn(codec, document, &mut scratch).unwrap()
        })
        .collect();
    assert_eq!(
        turns.last().map(|turn| turn.footer().end),
        Some(page.committed_end),
        "one page holds the whole journal"
    );
    turns
}

pub(crate) fn commands(outputs: &[OutputData<CommandData>]) -> usize {
    outputs
        .iter()
        .filter(|output| matches!(output, OutputData::Command(_)))
        .count()
}

pub(crate) fn filled(order: &str, execution: &str, at: i64) -> Input {
    filled_of("ACME", order, execution, at)
}

pub(crate) fn filled_of(name: &str, order: &str, execution: &str, at: i64) -> Input {
    Input::Venue(VenueFact::Execution(Execution {
        scope: account(),
        instrument: instrument(name),
        client_order_id: ClientOrderId::new(order).unwrap(),
        side: OrderSide::Buy,
        fill: Fill {
            execution_id: ExecutionId::new(execution).unwrap(),
            quantity: Quantity::from_decimal(Decimal::ONE).unwrap(),
            price: Price::from_decimal(Decimal::from(10)).unwrap(),
            executed_at: ms(at),
        },
        currency: usd(),
    }))
}

impl Process {
    pub(crate) fn sent(&mut self) -> usize {
        self.runner.release_mut().port_mut().sent.len()
    }
}

impl<P: OrdersPort<CommandData>> Process<P> {
    pub(crate) fn dispatch(&mut self) -> Dispatched {
        run(self.runner.dispatch()).unwrap()
    }

    pub(crate) fn status(&self, id: &str) -> Option<Status> {
        let id = ClientOrderId::new(id).unwrap();
        self.runner.node().read(|state| {
            let execution = state.get().views().execution;
            execution.get().order(&id).map(|tracked| tracked.order().status())
        })
    }

    pub(crate) fn place_send(&self, id: &str) -> Option<SendState> {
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
    pub(crate) fn release_startup(&mut self, working: Option<&str>) {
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
        self.step(at + 3, <Process>::operator(release, "release-2"));
    }

    pub(crate) fn reservations(&self) -> usize {
        self.runner
            .node()
            .read(|state| state.get().views().risk.get().reservations().len())
    }
}
