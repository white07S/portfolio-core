//! A node of execution and the portfolio engine, for the booking and accounting tests.

use std::time::Duration;

use crate::engines::Counter;
use crate::wiring::Holds;
use cache::{Read, State, Write};
use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId};
use instruments::{InstrumentSpec, PriceSign};
use journal::{Codec, Disposition, Limits, ManifestId, RecordSeq, StreamId, TurnId};
use market_data::SourceTag;
use money::Currency;
use node::{
    Books, Chain, Code, ControlsEmitter, ControlsViews, Correlation, Durable, Engine, Engines, Event,
    ExecutionEmitter, ExecutionViews, Fact, FillViews, HoldRequest, Input, LifecycleInput, Node, NodeConfig,
    NodeData, OperatorCommand, OperatorInput, OrderChange, Output, Partitions, Persist, PortfolioChange,
    PortfolioEmitter, PortfolioViews, Reason, ReceivedInput, RiskEmitter, RiskViews, Scope, StateConfig,
    StateRefused, Subscriptions, Tag, TurnError, VenueFact, Verdict, account_end, account_row, booking_code,
    portfolio_timer_book, report_timer_book,
};
use orders::{Admission, Execution, ExecutionLedger, Fill, FillRefused, Order, PlaceOrder, Status};
use portfolio_engine::{BookingError, FillError, PortfolioState, Settings};
use rust_decimal::Decimal;

/// Execution's partition: an order for `ACME`, one for `OTHER` and the ledger.
pub(crate) struct Working {
    pub(crate) order: Order,
    pub(crate) other: Order,
    pub(crate) ledger: ExecutionLedger,
}

impl State for Working {
    type Config = ();
    type Error = std::convert::Infallible;

    fn try_new((): &()) -> Result<Self, Self::Error> {
        Ok(Self {
            order: working_order("order-1", "ACME"),
            other: working_order("order-2", "OTHER"),
            ledger: ExecutionLedger::new(8, Duration::from_secs(60)).unwrap(),
        })
    }

    fn copy_from(&mut self, source: &Self) {
        self.order.clone_from(&source.order);
        self.other.clone_from(&source.other);
        self.ledger.copy_from(&source.ledger);
    }
}

pub(crate) fn working_order(id: &str, instrument: &str) -> Order {
    Order::new(&PlaceOrder::new(
        CommandId::new("command-1").unwrap(),
        ClientOrderId::new(id).unwrap(),
        account(),
        InstrumentId::new(instrument).unwrap(),
        OrderSide::Buy,
        spec().quantity(Decimal::from(3)).unwrap(),
        None,
        PhaseId {
            session: SessionId::new(1),
            occurrence: 1,
            phase: ExecutionPhase::Continuous,
        },
        1_000,
    ))
}

pub(crate) struct Test;

impl Durable for Test {
    type CommandData = ();
    fn command_data((): &()) {}
}

/// The other partitions save nothing here: these tests snapshot the books.
macro_rules! unsaved {
    ($($partition:ty),*) => {$(
        impl Persist for $partition {
            type Data = ();
            fn empty_data(&self) {}
            fn save(&self, (): &mut ()) {}
            fn restore(&mut self, (): &()) -> Result<(), StateRefused> {
                Ok(())
            }
        }
    )*};
}

unsaved!(Counter, Holds, Working);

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
    type Data = Counter;
    type Strategy = Counter;
    type Risk = Counter;
    type Controls = Holds;
    type Execution = Working;
    type Portfolio = PortfolioState;
}

#[derive(Default)]
pub(crate) struct Booker {
    /// Fail after the fill is booked.
    pub(crate) fail_after_booking: bool,
    /// The position each subscriber to the execution input saw.
    pub(crate) seen: Option<Decimal>,
    pub(crate) fills: u32,
}

fn refused_turn() -> TurnError {
    TurnError {
        code: Code::CapacityReached,
        scope: Scope::Node,
        correlation: Correlation::default(),
    }
}

impl Engines<Test> for Booker {
    fn fill(
        &mut self,
        received: &ReceivedInput,
        execution: &Execution,
        mut state: Write<'_, Working>,
        books: Books<'_, PortfolioState>,
        _: FillViews<'_, Test>,
        mut out: ExecutionEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        self.fills += 1;
        let failed = |code| TurnError {
            code,
            scope: Scope::Account(execution.scope),
            correlation: Correlation {
                execution_id: Some(execution.fill.execution_id),
                ..Correlation::default()
            },
        };
        let Working { order, other, ledger } = state.get_mut();
        let order = if execution.client_order_id == *other.client_order_id() {
            other
        } else {
            order
        };
        let admitted = ledger
            .admit(execution.clone(), received.now)
            .map_err(|refused| failed(Code::from(&refused)))?;
        let Admission::New(new) = admitted else {
            return Ok(());
        };
        books.apply(new, order).map_err(|refused| match refused {
            FillError::Refused(FillRefused::Book(error)) => failed(booking_code(&error)),
            FillError::Refused(FillRefused::Order(_)) => failed(Code::InvariantViolation),
            FillError::Fee(error) => failed(booking_code(&BookingError::Book(error))),
        })?;
        out.order_changed(OrderChange {
            client_order_id: *order.client_order_id(),
            status: order.status(),
            filled: order.filled(),
        })
        .unwrap();
        if self.fail_after_booking {
            return Err(failed(Code::ArithmeticOverflow));
        }
        Ok(())
    }

    fn execution(
        &mut self,
        _: &ReceivedInput,
        event: Event<'_>,
        mut state: Write<'_, Working>,
        views: ExecutionViews<'_, Test>,
        _: ExecutionEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        if let Event::Input(Input::Venue(VenueFact::Order { event: change, .. })) = event {
            state.get_mut().order.apply(change.clone());
        }
        if let Event::Input(_) = event {
            let book = views.portfolio.get().book(&account()).unwrap();
            self.seen = book
                .position(&InstrumentId::new("ACME").unwrap())
                .map(portfolio::Position::quantity);
        }
        Ok(())
    }

    fn portfolio(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        mut state: Write<'_, PortfolioState>,
        views: PortfolioViews<'_, Test>,
        mut out: PortfolioEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        let result = match event {
            Event::Input(Input::Accounting(input)) => portfolio_engine::accounting(
                state.get_mut(),
                input,
                received.source,
                received.now,
                &views.execution.get().ledger,
                portfolio_engine::AdoptionTerms::default(),
                &mut out,
            ),
            Event::Input(Input::Timer(fired)) => match portfolio_timer_book(fired.timer_id) {
                Some(book) => portfolio_engine::fee_timer(state.get_mut(), book, received.now, &mut out),
                None => Ok(()),
            },
            Event::Input(_) | Event::Fact(_) => Ok(()),
        };
        result.map_err(|_| refused_turn())?;
        let now = received.now;
        let state = state.get_mut();
        let ledger = &views.execution.get().ledger;
        let reported = match event {
            // The operator input stands in for execution's question for the venue.
            Event::Input(Input::Operator(OperatorInput {
                command_id,
                command: OperatorCommand::Reconcile { scope },
                ..
            })) => portfolio_engine::report_begin(state, *command_id, *scope, now, &mut out),
            Event::Input(Input::Venue(VenueFact::ReconciliationRow {
                request_id,
                scope,
                row,
            })) => portfolio_engine::report_row(state, *request_id, *scope, account_row(row), &mut out),
            Event::Input(Input::Venue(VenueFact::ReconciliationEnd {
                request_id,
                scope,
                rows,
                cutoff,
                complete,
            })) => {
                let end = account_end(*rows, *cutoff, *complete);
                portfolio_engine::report_end(state, *request_id, *scope, end, now, ledger, &mut out)
            }
            Event::Input(Input::Lifecycle(LifecycleInput::ReportContinue { request_id, scope })) => {
                portfolio_engine::report_continue(state, *request_id, *scope, now, ledger, &mut out)
            }
            Event::Input(Input::Timer(fired)) => match report_timer_book(fired.timer_id) {
                Some(book) => portfolio_engine::report_timer(state, book, now, &mut out),
                None => Ok(()),
            },
            Event::Input(_) | Event::Fact(_) => Ok(()),
        };
        reported.map_err(|_| refused_turn())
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
        _: Write<'_, Working>,
        _: ExecutionViews<'_, Test>,
        _: ExecutionEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn apply_hold(
        &mut self,
        _: &ReceivedInput,
        request: HoldRequest,
        mut holds: Write<'_, Holds>,
        _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        // Kept and never released: these engines have no release.
        if let Reason::Fault(code) = request.reason {
            holds.get_mut().1 = Some(code);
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
        (): &(),
        _: Read<'_, Holds>,
        _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>,
    ) -> Result<Verdict, TurnError> {
        Ok(Verdict::Permit)
    }
}

/// The fee grace, in nanoseconds.
pub(crate) const GRACE: u64 = 100;

pub(crate) fn spec() -> InstrumentSpec {
    InstrumentSpec::new(
        Decimal::ONE,
        Decimal::ONE,
        Decimal::ZERO,
        Currency::new("USD", 2).unwrap(),
        PriceSign::Positive,
    )
    .unwrap()
}

pub(crate) fn account() -> orders::Scope {
    orders::Scope::new("XNAS", "ACC-0001").unwrap()
}

pub(crate) fn node(positions: usize, outputs: usize) -> Node<Test> {
    configured(positions, outputs, &[], 8)
}

/// [`node`] whose portfolio engine also hears reports, comparing one step a turn.
pub(crate) fn reporting_node() -> Node<Test> {
    let tags = [Tag::OperatorInput, Tag::VenueInput, Tag::LifecycleInput];
    configured(1, 16, &tags, 1)
}

fn configured(positions: usize, outputs: usize, heard: &[Tag], comparison_step: usize) -> Node<Test> {
    let settings: Settings = serde_json::from_value(serde_json::json!({
        "books": [{
            "venue": "XNAS", "account": "ACC-0001",
            "opening_cash": [
                {"currency": "USD", "scale": 2, "amount": "1000"},
                {"currency": "EUR", "scale": 2, "amount": "0"}
            ],
            "limits": {"positions": positions, "lots_per_position": 4, "currencies": 2},
            "accounting_sources": [{
                "source": 1,
                "kinds": ["fee", "deposit", "withdrawal", "interest", "dividend", "charge",
                    "conversion", "foreign_evidence"]
            }, {"source": 2, "kinds": ["confirmation"]}]
        }, {
            "venue": "XNAS", "account": "ACC-0002",
            "opening_cash": [{"currency": "USD", "scale": 2, "amount": "1000"}],
            "limits": {"positions": 1, "lots_per_position": 4, "currencies": 1},
            "accounting_sources": [{"source": 1, "kinds": ["fee"]}]
        }],
        "accounting_capacity": 4,
        "waiting_fee_capacity": 2,
        "fee_execution_grace": GRACE,
        "report_max_age": 1000000000,
        "capacity": {"report_rows": 8, "comparison_step": comparison_step, "foreign_evidence": 4}
    }))
    .unwrap();
    let mut subscriptions = Subscriptions::new();
    subscriptions
        .subscribe(Tag::VenueInput, Engine::Execution)
        .unwrap();
    for tag in [Tag::AccountingInput, Tag::TimerInput].iter().chain(heard) {
        subscriptions.subscribe(*tag, Engine::Portfolio).unwrap();
    }
    Node::try_new(NodeConfig {
        messages: 16,
        outputs,
        timer_burst_limit: None,
        timer_late_after: Duration::from_secs(1),
        subscriptions,
        state: StateConfig {
            timers: 2 + heard.len(),
            calendars: Vec::new().into(),
            data: (),
            strategy: (),
            risk: (),
            controls: (),
            execution: (),
            portfolio: settings,
        },
    })
    .unwrap()
}

pub(crate) fn execution(id: &str, instrument: &str, quantity: i64, price: i64) -> Execution {
    Execution {
        scope: account(),
        instrument: InstrumentId::new(instrument).unwrap(),
        client_order_id: ClientOrderId::new(if instrument == "OTHER" {
            "order-2"
        } else {
            "order-1"
        })
        .unwrap(),
        side: OrderSide::Buy,
        fill: Fill {
            execution_id: ExecutionId::new(id).unwrap(),
            quantity: spec().quantity(Decimal::from(quantity)).unwrap(),
            price: spec().price(Decimal::from(price)).unwrap(),
            executed_at: Timestamp::from_unix_nanos(1),
        },
        currency: Currency::new("USD", 2).unwrap(),
    }
}

pub(crate) fn received(input: VenueFact) -> ReceivedInput {
    ReceivedInput {
        turn: TurnId::new(RecordSeq::FIRST).unwrap(),
        now: Timestamp::from_unix_nanos(2),
        source: SourceTag::new(1),
        source_key: None,
        input: Input::Venue(input),
    }
}

pub(crate) fn filled(execution: &Execution) -> ReceivedInput {
    received(VenueFact::Execution(execution.clone()))
}

/// Step and commit one turn: its disposition, and its order and accounting facts in order.
pub(crate) fn turn(
    node: &mut Node<Test>,
    input: &ReceivedInput,
    engines: &mut Booker,
) -> (Disposition, Vec<Fact>) {
    let candidate = node.step(input, engines);
    let disposition = candidate.disposition();
    let facts = candidate
        .outputs()
        .iter()
        .filter_map(|envelope| match envelope.output() {
            Output::Fact(fact @ (Fact::Order(_) | Fact::Portfolio(_))) => Some(*fact),
            Output::Fact(_)
            | Output::Command(())
            | Output::Notice(_)
            | Output::StrategyRecord(_)
            | Output::HoldRequest(_) => None,
        })
        .collect();
    candidate.commit();
    (disposition, facts)
}

pub(crate) fn accounting(facts: &[Fact]) -> PortfolioChange {
    let [Fact::Order(_), Fact::Portfolio(change)] = facts else {
        unreachable!("{facts:?}")
    };
    *change
}

/// The committed order, ledger length, position in `ACME`, cash and book revision.
pub(crate) fn committed(node: &Node<Test>) -> (Status, usize, Decimal, Decimal, u64) {
    node.read(|state| {
        let views = state.get().views();
        let working = views.execution.get();
        let books = views.portfolio.get();
        let book = books.book(&account()).unwrap();
        (
            working.order.status(),
            working.ledger.len(),
            book.position(&InstrumentId::new("ACME").unwrap())
                .map_or(Decimal::ZERO, portfolio::Position::quantity),
            book.cash().iter().map(|cash| cash.amount()).sum(),
            books.revision(&account()).unwrap(),
        )
    })
}

pub(crate) const STREAM: StreamId = StreamId::new([1; 16]);
pub(crate) const MANIFEST: ManifestId = ManifestId::new([2; 16]);

pub(crate) fn codec() -> Codec {
    Codec::new(Limits::new(8, 65_536, 65_536).unwrap())
}

/// A node that holds two lots of one instrument and one of another.
pub(crate) fn traded() -> Node<Test> {
    let (mut node, mut engines) = (node(2, 8), Booker::default());
    for fill in [
        execution("exec-1", "ACME", 2, 10),
        execution("exec-2", "ACME", 1, 12),
        execution("exec-3", "OTHER", 2, 7),
    ] {
        let (disposition, _) = turn(&mut node, &filled(&fill), &mut engines);
        assert_eq!(disposition, Disposition::Applied);
    }
    node
}

pub(crate) fn encoded(node: &Node<Test>, data: &mut NodeData<Test>, bytes: &mut [u8]) -> usize {
    let snapshot = node.snapshot(STREAM, MANIFEST, data).unwrap();
    codec().encode_snapshot(&snapshot, bytes).unwrap()
}

pub(crate) fn books_equal(left: &Node<Test>, right: &Node<Test>) -> bool {
    left.read(|left| {
        right.read(|right| left.get().views().portfolio.get() == right.get().views().portfolio.get())
    })
}
