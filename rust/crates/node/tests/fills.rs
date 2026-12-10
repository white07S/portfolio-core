//! The booking bridge: execution books a fill into the portfolio engine's books through a whole
//! node turn.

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

use std::time::Duration;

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
    ExecutionEmitter, ExecutionViews, Fact, FillViews, HoldRequest, Input, Node, NodeConfig, NodeData,
    OrderChange, Output, Partitions, Persist, PortfolioChange, ReceivedInput, RestoreError, RiskEmitter,
    RiskViews, Scope, StateConfig, StateRefused, Subscriptions, Tag, TurnError, VenueFact, Verdict,
    booking_code, decode_snapshot,
};
use orders::{
    Admission, Execution, ExecutionLedger, Fill, FillRefused, Order, OrderEvent, PlaceOrder, Status,
};
use portfolio_engine::{FillError, PortfolioState, Settings};
use rust_decimal::Decimal;
use wiring::Holds;

use engines::Counter;

/// Execution's partition: an order for `ACME`, one for `OTHER` and the ledger.
struct Working {
    order: Order,
    other: Order,
    ledger: ExecutionLedger,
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

fn working_order(id: &str, instrument: &str) -> Order {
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

struct Test;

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
struct Booker {
    /// Fail after the fill is booked.
    fail_after_booking: bool,
    /// The position each subscriber to the execution input saw.
    seen: Option<Decimal>,
    fills: u32,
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
        _: HoldRequest,
        _: Write<'_, Holds>,
        _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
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

fn spec() -> InstrumentSpec {
    InstrumentSpec::new(
        Decimal::ONE,
        Decimal::ONE,
        Decimal::ZERO,
        Currency::new("USD", 2).unwrap(),
        PriceSign::Positive,
    )
    .unwrap()
}

fn account() -> orders::Scope {
    orders::Scope::new("XNAS", "ACC-0001").unwrap()
}

fn node(positions: usize, outputs: usize) -> Node<Test> {
    let settings: Settings = serde_json::from_value(serde_json::json!({
        "books": [{
            "venue": "XNAS", "account": "ACC-0001",
            "opening_cash": [{"currency": "USD", "scale": 2, "amount": "1000"}],
            "limits": {"positions": positions, "lots_per_position": 4, "currencies": 1}
        }],
        "accounting_capacity": 4,
        "waiting_fee_capacity": 2
    }))
    .unwrap();
    let mut subscriptions = Subscriptions::new();
    subscriptions
        .subscribe(Tag::VenueInput, Engine::Execution)
        .unwrap();
    Node::try_new(NodeConfig {
        messages: 8,
        outputs,
        timer_burst_limit: None,
        timer_late_after: Duration::from_secs(1),
        subscriptions,
        state: StateConfig {
            timers: 1,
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

fn execution(id: &str, instrument: &str, quantity: i64, price: i64) -> Execution {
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

fn received(input: VenueFact) -> ReceivedInput {
    ReceivedInput {
        turn: TurnId::new(RecordSeq::FIRST).unwrap(),
        now: Timestamp::from_unix_nanos(2),
        source: SourceTag::new(1),
        source_key: None,
        input: Input::Venue(input),
    }
}

fn filled(execution: &Execution) -> ReceivedInput {
    received(VenueFact::Execution(execution.clone()))
}

/// Step and commit one turn: its disposition, and its order and accounting facts in order.
fn turn(node: &mut Node<Test>, input: &ReceivedInput, engines: &mut Booker) -> (Disposition, Vec<Fact>) {
    let candidate = node.step(input, engines);
    let disposition = candidate.disposition();
    let facts = candidate
        .outputs()
        .iter()
        .filter_map(|envelope| match envelope.output() {
            Output::Fact(fact @ (Fact::Order(_) | Fact::Portfolio(_))) => Some(*fact),
            Output::Fact(_) | Output::Command(()) | Output::Notice(_) | Output::HoldRequest(_) => None,
        })
        .collect();
    candidate.commit();
    (disposition, facts)
}

fn accounting(facts: &[Fact]) -> PortfolioChange {
    let [Fact::Order(_), Fact::Portfolio(change)] = facts else {
        unreachable!("{facts:?}")
    };
    *change
}

/// The committed order, ledger length, position in `ACME`, cash and book revision.
fn committed(node: &Node<Test>) -> (Status, usize, Decimal, Decimal, u64) {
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

#[test]
fn a_fill_is_booked_before_anyone_hears_of_it_and_then_published() {
    let (mut node, mut engines) = (node(1, 8), Booker::default());
    let first = execution("exec-1", "ACME", 1, 10);
    let (disposition, facts) = turn(&mut node, &filled(&first), &mut engines);
    assert_eq!(disposition, Disposition::Applied);
    assert_eq!(engines.seen, Some(Decimal::ONE));
    let change = accounting(&facts);
    assert_eq!(change.scope, account());
    assert_eq!(change.execution_id, first.fill.execution_id);
    assert_eq!(change.client_order_id, first.client_order_id);
    assert_eq!(
        (change.quantity, change.cash.amount(), change.revision),
        (Decimal::ONE, Decimal::from(990), 1)
    );
    assert_eq!(
        committed(&node),
        (Status::PartiallyFilled, 1, Decimal::ONE, Decimal::from(990), 1)
    );

    // A duplicate changes nothing and publishes nothing.
    let (disposition, facts) = turn(&mut node, &filled(&first), &mut engines);
    assert_eq!((disposition, facts.len()), (Disposition::Applied, 0));
    assert_eq!(committed(&node).4, 1);

    // An overfill is accounted in full.
    let over = execution("exec-2", "ACME", 4, 11);
    let (_, facts) = turn(&mut node, &filled(&over), &mut engines);
    assert_eq!(accounting(&facts).quantity, Decimal::from(5));
    assert_eq!(
        committed(&node),
        (Status::Filled, 2, Decimal::from(5), Decimal::from(946), 2)
    );
}

#[test]
fn a_late_fill_after_a_cancel_is_booked() {
    let (mut node, mut engines) = (node(1, 8), Booker::default());
    let cancelled = VenueFact::Order {
        scope: account(),
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        event: OrderEvent::Cancelled,
    };
    node.step(&received(cancelled), &mut engines).commit();
    assert_eq!(committed(&node).0, Status::Cancelled);
    let (_, facts) = turn(
        &mut node,
        &filled(&execution("exec-1", "ACME", 1, 10)),
        &mut engines,
    );
    assert_eq!(accounting(&facts).quantity, Decimal::ONE);
}

#[test]
fn a_refused_booking_or_a_later_failure_rolls_the_order_ledger_and_book_back() {
    let (mut node, mut engines) = (node(1, 8), Booker::default());
    turn(
        &mut node,
        &filled(&execution("exec-1", "ACME", 1, 10)),
        &mut engines,
    );
    let before = committed(&node);

    // The book has no room for a second instrument.
    let second = execution("exec-2", "OTHER", 1, 10);
    let candidate = node.step(&filled(&second), &mut engines);
    assert_eq!(candidate.disposition(), Disposition::NotApplied);
    assert_eq!(
        candidate.fault().map(|error| error.code),
        Some(Code::CapacityReached)
    );
    assert!(candidate.outputs().iter().all(|envelope| !matches!(
        envelope.output(),
        Output::Fact(Fact::Order(_) | Fact::Portfolio(_))
    )));
    candidate.commit();
    assert_eq!(committed(&node), before);

    let mut failing = Booker {
        fail_after_booking: true,
        ..Booker::default()
    };
    let third = execution("exec-3", "ACME", 1, 10);
    let (disposition, facts) = turn(&mut node, &filled(&third), &mut failing);
    assert_eq!((disposition, facts.len()), (Disposition::NotApplied, 0));
    assert_eq!(committed(&node), before);

    // The id was not recorded, so a later turn books it.
    let (_, facts) = turn(&mut node, &filled(&third), &mut engines);
    assert_eq!(accounting(&facts).quantity, Decimal::TWO);
}

#[test]
fn an_accounting_fact_with_no_room_faults_the_turn() {
    let (mut node, mut engines) = (node(1, 1), Booker::default());
    let first = execution("exec-1", "ACME", 1, 10);
    let candidate = node.step(&filled(&first), &mut engines);
    assert_eq!(candidate.disposition(), Disposition::NotApplied);
    candidate.commit();
    assert_eq!(committed(&node).1, 0);
    assert_eq!(committed(&node).4, 0);
}

#[test]
fn only_an_execution_input_is_a_fill() {
    let (mut node, mut engines) = (node(1, 8), Booker::default());
    let acknowledged = VenueFact::Order {
        scope: account(),
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        event: OrderEvent::Acknowledged,
    };
    turn(&mut node, &received(acknowledged), &mut engines);
    assert_eq!(engines.fills, 0);
}

#[test]
fn a_turn_with_a_fill_does_not_allocate() {
    let (mut node, mut engines) = (node(2, 8), Booker::default());
    let inputs = [
        filled(&execution("exec-1", "ACME", 1, 10)),
        filled(&execution("exec-2", "OTHER", 1, 10)),
    ];
    let counted = allocation_counter::measure(|| {
        for input in &inputs {
            node.step(input, &mut engines).commit();
        }
    });
    assert_eq!(counted.count_total, 0);
    assert_eq!(committed(&node).4, 2);
}

const STREAM: StreamId = StreamId::new([1; 16]);
const MANIFEST: ManifestId = ManifestId::new([2; 16]);

fn codec() -> Codec {
    Codec::new(Limits::new(8, 65_536, 65_536).unwrap())
}

/// A node that holds two lots of one instrument and one of another.
fn traded() -> Node<Test> {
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

fn encoded(node: &Node<Test>, data: &mut NodeData<Test>, bytes: &mut [u8]) -> usize {
    let snapshot = node.snapshot(STREAM, MANIFEST, data).unwrap();
    codec().encode_snapshot(&snapshot, bytes).unwrap()
}

fn books_equal(left: &Node<Test>, right: &Node<Test>) -> bool {
    left.read(|left| {
        right.read(|right| left.get().views().portfolio.get() == right.get().views().portfolio.get())
    })
}

#[test]
fn a_snapshot_restores_the_books_and_revisions() {
    let source = traded();
    let (mut data, mut bytes) = (source.empty_data(), vec![0; 65_536]);
    let mut len = 0;
    let counted = allocation_counter::measure(|| len = encoded(&source, &mut data, &mut bytes));
    assert_eq!(counted.count_total, 0);

    let mut scratch = vec![0; bytes.len()];
    let snapshot = decode_snapshot(codec(), &bytes[..len], &mut scratch).unwrap();
    let mut restored = node(2, 8);
    let counted = allocation_counter::measure(|| {
        restored.restore(STREAM, MANIFEST, &snapshot).unwrap();
    });
    assert_eq!(counted.count_total, 0);
    assert!(books_equal(&source, &restored));
    assert_eq!(committed(&restored).4, 3);

    // A node restored from the books books the next fill alike. Its order and ledger were
    // not saved here, so it takes a new instrument's.
    let next = execution("exec-4", "OTHER", 1, 15);
    let mut source = source;
    let expected = accounting(&turn(&mut source, &filled(&next), &mut Booker::default()).1);
    let actual = accounting(&turn(&mut restored, &filled(&next), &mut Booker::default()).1);
    assert_eq!(
        (actual.quantity, actual.cash, actual.realized, actual.revision),
        (
            expected.quantity,
            expected.cash,
            expected.realized,
            expected.revision
        )
    );
}

#[test]
fn saved_books_that_break_a_rule_or_capacity_are_refused() {
    let source = traded();
    let (mut data, mut bytes) = (source.empty_data(), vec![0; 65_536]);
    let len = encoded(&source, &mut data, &mut bytes);
    let good: serde_json::Value =
        serde_json::from_slice(&serde_json::to_vec(&data.portfolio).unwrap()).unwrap();
    let book = &good["books"][0];
    let changed = |path: &str, value: serde_json::Value| {
        let mut bad = good.clone();
        *bad.pointer_mut(path).unwrap() = value;
        bad
    };
    let mut swapped = book["positions"].clone();
    swapped.as_array_mut().unwrap().reverse();
    let cases = [
        changed("/books/0/scope/account", "ACC-0002".into()),
        changed("/books", serde_json::json!([])),
        changed("/books/0/revision", 1.into()),
        changed("/books/0/cash", serde_json::json!([])),
        changed(
            "/books/0/cash",
            serde_json::json!([book["cash"][0], book["cash"][0]]),
        ),
        changed("/books/0/positions", swapped),
        changed("/books/0/positions/0/quantity", "5".into()),
        changed("/books/0/positions/0/lots", 9.into()),
        changed("/books/0/lots/0/quantity", "0".into()),
    ];
    let mut target = node(2, 8);
    for (index, bad) in cases.into_iter().enumerate() {
        let mut other = source.empty_data();
        let snapshot = source.snapshot(STREAM, MANIFEST, &mut other).unwrap();
        let mut document = serde_json::to_value(snapshot).unwrap();
        document["state"]["portfolio"] = bad;
        let snapshot = serde_json::from_str(&document.to_string()).unwrap();
        assert!(
            matches!(
                target.restore(STREAM, MANIFEST, &snapshot),
                Err(RestoreError::Partition {
                    engine: Engine::Portfolio
                })
            ),
            "case {index}"
        );
        assert_eq!(committed(&target).4, 0, "case {index}");
    }
    // A book with less room refuses what a larger one saved.
    let mut scratch = vec![0; bytes.len()];
    let snapshot = decode_snapshot(codec(), &bytes[..len], &mut scratch).unwrap();
    assert!(node(1, 8).restore(STREAM, MANIFEST, &snapshot).is_err());
}
