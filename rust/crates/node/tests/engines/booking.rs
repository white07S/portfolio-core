// Test engines that book real fills into bounded partitions. The rollback tests and the
// decision checks share them, so it includes only what both can build.

use std::time::Duration;

use cache::{Read, State, Write};
use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId};
use instruments::{InstrumentSpec, PriceSign};
use journal::{RecordSeq, TurnId};
use market_data::SourceTag;
use money::Currency;
use node::{
    Chain, Code, ControlsEmitter, ControlsState, ControlsViews, Correlation, DataEmitter, DataViews, Engine,
    Engines, Event, ExecutionEmitter, ExecutionViews, HoldChange, HoldRequest, Input, Node, NodeConfig,
    Partitions, Reason, ReceivedInput, Restriction, RiskEmitter, RiskViews, Scope, StateConfig,
    Subscriptions, Tag, TradingState, TurnError, VenueFact, Verdict,
};
use orders::{Admission, Execution, ExecutionLedger, Fill, FillRefused, Order, PlaceOrder};
use portfolio::{ApplyError, Book, Limits};
use rust_decimal::Decimal;

use super::engines::Counter;

/// One position, and as many ledger entries and lots as configured.
pub struct Fills {
    pub order: Order,
    pub ledger: ExecutionLedger,
    pub book: Book,
}

#[derive(Clone, Copy)]
pub struct FillsConfig {
    pub ledger: usize,
    pub lots: usize,
}

impl State for Fills {
    type Config = FillsConfig;
    type Error = ApplyError;

    fn try_new(config: &FillsConfig) -> Result<Self, ApplyError> {
        let limits = Limits {
            positions: 1,
            lots_per_position: config.lots,
            currencies: 1,
            accounting_identities: 4,
            waiting_fees: 2,
        };
        Ok(Self {
            order: order("FIRST", config.lots.max(10)),
            ledger: ExecutionLedger::new(config.ledger, Duration::from_secs(60)).unwrap(),
            book: Book::new(venue_scope(), limits, Vec::new())?,
        })
    }

    fn copy_from(&mut self, source: &Self) {
        self.order.clone_from(&source.order);
        self.ledger.copy_from(&source.ledger);
        self.book.copy_from(&source.book);
    }
}

/// Controls' state: one ordinary hold and, apart from it, the place for the fault hold.
#[derive(Default)]
pub struct Holds {
    pub ordinary: Option<HoldRequest>,
    pub fault: Option<(Code, Timestamp)>,
}

impl Holds {
    pub fn trading_state(&self) -> TradingState {
        match (self.fault, self.ordinary) {
            (Some(_), _) => TradingState::Halted,
            (None, Some(_)) => TradingState::ReduceOnly,
            (None, None) => TradingState::Active,
        }
    }
}

impl State for Holds {
    type Config = ();
    type Error = std::convert::Infallible;

    fn try_new((): &()) -> Result<Self, Self::Error> {
        Ok(Self::default())
    }

    fn copy_from(&mut self, source: &Self) {
        self.ordinary = source.ordinary;
        self.fault = source.fault;
    }
}

impl ControlsState for Holds {
    fn apply_fault_hold(&mut self, code: Code, now: Timestamp) -> HoldChange {
        self.fault = Some((code, now));
        HoldChange {
            hold: HoldRequest::fault(code),
            placed: true,
            state: self.trading_state(),
        }
    }

    fn fault_hold(&self) -> Option<Code> {
        self.fault.map(|(code, _)| code)
    }
}

pub struct Test;

impl Chain for Test {
    type Intent = ();
    type Passed = ();
    type Cleared = ();
    /// Whether the command cancels.
    type Command = bool;

    fn is_cancel(cancel: &bool) -> bool {
        *cancel
    }

    fn command_id(_: &bool) -> CommandId {
        CommandId::new("command-1").unwrap()
    }
}

impl Partitions for Test {
    type Data = Counter;
    type Strategy = Counter;
    type Risk = Counter;
    type Controls = Holds;
    type Execution = Fills;
    type Portfolio = Counter;
}

pub fn spec() -> InstrumentSpec {
    let usd = Currency::new("USD", 2).unwrap();
    InstrumentSpec::new(
        Decimal::ONE,
        Decimal::ONE,
        Decimal::ZERO,
        usd,
        PriceSign::Positive,
    )
    .unwrap()
}

pub fn venue_scope() -> orders::Scope {
    orders::Scope::new("example-venue", "ACC-0001").unwrap()
}

pub fn execution(id: &str, instrument: &str) -> Execution {
    Execution {
        scope: venue_scope(),
        instrument: InstrumentId::new(instrument).unwrap(),
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        side: OrderSide::Buy,
        fill: Fill {
            execution_id: ExecutionId::new(id).unwrap(),
            quantity: spec().quantity(Decimal::ONE).unwrap(),
            price: spec().price(Decimal::TEN).unwrap(),
            executed_at: Timestamp::from_unix_nanos(1),
        },
        currency: Currency::new("USD", 2).unwrap(),
    }
}

pub fn error(code: Code, execution: &Execution) -> TurnError {
    TurnError {
        code,
        scope: Scope::Account(execution.scope),
        correlation: Correlation {
            execution_id: Some(execution.fill.execution_id),
            ..Correlation::default()
        },
    }
}

/// A buy order for `quantity` of `instrument`, under the one client order id.
pub fn order(instrument: &str, quantity: usize) -> Order {
    Order::new(&PlaceOrder::new(
        CommandId::new("command-1").unwrap(),
        ClientOrderId::new("order-1").unwrap(),
        venue_scope(),
        InstrumentId::new(instrument).unwrap(),
        OrderSide::Buy,
        spec().quantity(Decimal::from(quantity)).unwrap(),
        None,
        PhaseId {
            session: SessionId::new(1),
            occurrence: 1,
            phase: ExecutionPhase::Continuous,
        },
        1_000,
    ))
}

#[derive(Default)]
pub struct Booker {
    /// Book against this order and not the state's, which takes fills of its instrument only.
    pub order: Option<Order>,
    /// Fail after the fill is booked.
    pub fail_after_booking: bool,
    /// Also cancel after booking.
    pub cancel: bool,
    /// Ask controls for a hold after booking.
    pub request_hold: bool,
}

impl Engines<Test> for Booker {
    /// Changes state before the fill is tried, so that a failed fill has something to undo.
    fn data(
        &mut self,
        _: &ReceivedInput,
        _: Event<'_>,
        mut state: Write<'_, Counter>,
        _: DataViews<'_, Test>,
        _: DataEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        state.get_mut().0 += 1;
        Ok(())
    }

    fn execution(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        mut state: Write<'_, Fills>,
        _: ExecutionViews<'_, Test>,
        mut out: ExecutionEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        let Event::Input(Input::Venue(VenueFact::Execution(execution))) = event else {
            return Ok(());
        };
        let Fills { order, ledger, book } = state.get_mut();
        let admitted = ledger
            .admit(execution.clone(), received.now)
            .map_err(|refused| error(Code::from(&refused), execution))?;
        let Admission::New(new) = admitted else {
            return Ok(());
        };
        new.apply(self.order.as_mut().unwrap_or(order), book)
            .map_err(|refused| {
                let code = match refused {
                    FillRefused::Book(ApplyError::CapacityReached(_)) => Code::CapacityReached,
                    FillRefused::Order(_) | FillRefused::Book(_) => Code::InvariantViolation,
                };
                error(code, execution)
            })?;
        out.command(false).unwrap();
        if self.cancel {
            out.command(true).unwrap();
        }
        if self.request_hold {
            out.request_hold(
                Scope::Node,
                Reason::Fault(Code::StaleData),
                Restriction::ReduceOnly,
            )
            .unwrap();
        }
        if self.fail_after_booking {
            return Err(error(Code::ArithmeticOverflow, execution));
        }
        Ok(())
    }

    fn check(
        &mut self,
        _: &ReceivedInput,
        (): (),
        _: Write<'_, Counter>,
        _: RiskViews<'_, Test>,
        _: RiskEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn clear(
        &mut self,
        _: &ReceivedInput,
        (): (),
        _: Write<'_, Holds>,
        _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn place(
        &mut self,
        _: &ReceivedInput,
        (): (),
        _: Write<'_, Fills>,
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
        if state.get_mut().ordinary.replace(request).is_some() {
            return Err(TurnError {
                code: Code::CapacityReached,
                scope: Scope::Node,
                correlation: Correlation::default(),
            });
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
        _: &bool,
        _: Read<'_, Holds>,
        _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>,
    ) -> Result<Verdict, TurnError> {
        Ok(Verdict::Permit)
    }
}

pub fn node(
    config: FillsConfig,
    outputs: usize,
    timers: usize,
    calendars: Vec<timers::Calendar>,
) -> Node<Test> {
    let mut subscriptions = Subscriptions::new();
    for engine in [Engine::Data, Engine::Execution] {
        subscriptions.subscribe(Tag::VenueInput, engine).unwrap();
    }
    Node::try_new(NodeConfig {
        messages: 8,
        outputs,
        timer_burst_limit: None,
        timer_late_after: Duration::from_secs(1),
        subscriptions,
        state: state_config(config, timers, calendars),
    })
    .unwrap()
}

pub fn state_config(
    execution: FillsConfig,
    timers: usize,
    calendars: Vec<timers::Calendar>,
) -> StateConfig<Test> {
    StateConfig {
        timers,
        calendars: calendars.into(),
        data: (),
        strategy: (),
        risk: (),
        controls: (),
        execution,
        portfolio: (),
    }
}

pub fn received(execution: Execution) -> ReceivedInput {
    ReceivedInput {
        turn: TurnId::new(RecordSeq::FIRST).unwrap(),
        now: Timestamp::from_unix_nanos(2),
        source: SourceTag::new(1),
        source_key: None,
        input: Input::Venue(VenueFact::Execution(execution)),
    }
}
