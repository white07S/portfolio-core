//! Rollback and the fault reserve, over bounded partitions that book real fills.

#![allow(
    unreachable_pub,
    dead_code,
    reason = "the test engines are shared with other tests, as separate crates would be"
)]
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

mod engines;

use std::time::Duration;

use cache::{Read, State, Write};
use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use engines::Counter;
use ids::InstrumentId;
use instruments::{InstrumentSpec, PriceSign};
use journal::{Disposition, RecordSeq, TurnId};
use market_data::SourceTag;
use money::Currency;
use node::{
    Chain, Code, CommandResult, ControlsEmitter, ControlsState, ControlsViews, Correlation, DataEmitter,
    DataViews, Engine, Engines, Event, ExecutionEmitter, ExecutionViews, Fact, HoldChange, HoldRequest,
    Input, Node, NodeConfig, Notice, Output, Partitions, Reason, ReceivedInput, Restriction, RiskEmitter,
    RiskViews, Scope, Severity, StateConfig, SubscriptionError, Subscriptions, Tag, TradingState, TurnError,
    VenueFact, Verdict,
};
use orders::{Admission, Execution, ExecutionLedger, Fill, FillRefused, Order, PlaceOrder};
use portfolio::{ApplyError, Book, Limits};
use rust_decimal::Decimal;

/// One entry in the ledger, one position and one lot: all full after one fill.
struct Fills {
    order: Order,
    ledger: ExecutionLedger,
    book: Book,
}

#[derive(Clone, Copy)]
struct FillsConfig {
    ledger: usize,
}

impl State for Fills {
    type Config = FillsConfig;
    type Error = ApplyError;

    fn try_new(config: &FillsConfig) -> Result<Self, ApplyError> {
        let limits = Limits {
            positions: 1,
            lots_per_position: 1,
            currencies: 1,
        };
        let place = PlaceOrder::new(
            CommandId::new("command-1").unwrap(),
            ClientOrderId::new("order-1").unwrap(),
            OrderSide::Buy,
            spec().quantity(Decimal::TEN).unwrap(),
            None,
            1_000,
        );
        Ok(Self {
            order: Order::new(&place),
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
struct Holds {
    ordinary: Option<HoldRequest>,
    fault: Option<(Code, Timestamp)>,
}

impl Holds {
    fn trading_state(&self) -> TradingState {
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

struct Test;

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

fn spec() -> InstrumentSpec {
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

fn venue_scope() -> orders::Scope {
    orders::Scope::new("example-venue", "ACC-0001").unwrap()
}

fn execution(id: &str, instrument: &str) -> Execution {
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

fn error(code: Code, execution: &Execution) -> TurnError {
    TurnError {
        code,
        scope: Scope::Account(execution.scope),
        correlation: Correlation {
            execution_id: Some(execution.fill.execution_id),
            ..Correlation::default()
        },
    }
}

#[derive(Default)]
struct Booker {
    /// Fail after the fill is booked.
    fail_after_booking: bool,
    /// Also cancel after booking.
    cancel: bool,
    /// Ask controls for a hold after booking.
    request_hold: bool,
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
        new.apply(order, book).map_err(|refused| {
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

fn node(ledger: usize, outputs: usize) -> Node<Test> {
    let mut subscriptions = Subscriptions::new();
    for engine in [Engine::Data, Engine::Execution] {
        subscriptions.subscribe(Tag::VenueInput, engine).unwrap();
    }
    Node::try_new(NodeConfig {
        messages: 8,
        outputs,
        timer_burst_limit: None,
        timer_late_after: std::time::Duration::from_secs(1),
        subscriptions,
        state: StateConfig {
            timers: 1,
            calendars: [].into(),
            data: (),
            strategy: (),
            risk: (),
            controls: (),
            execution: FillsConfig { ledger },
            portfolio: (),
        },
    })
    .unwrap()
}

fn received(execution: Execution) -> ReceivedInput {
    ReceivedInput {
        turn: TurnId::new(RecordSeq::FIRST).unwrap(),
        now: Timestamp::from_unix_nanos(2),
        source: SourceTag::new(1),
        source_key: None,
        input: Input::Venue(VenueFact::Execution(execution)),
    }
}

/// What the committed state holds: data calls, ledger entries, filled quantity, positions,
/// and whether the node is held.
fn committed(node: &Node<Test>) -> (u32, usize, Decimal, usize, bool) {
    node.read(|state| {
        let views = state.get().views();
        let fills = views.execution.get();
        (
            views.data.get().0,
            fills.ledger.len(),
            fills.order.filled().to_decimal(),
            fills.book.positions().len(),
            views.controls.get().trading_state() == TradingState::Halted,
        )
    })
}

/// The three reserved outputs of a turn that failed with `code` on `execution`.
fn assert_faulted(outputs: &[node::OutputEnvelope<bool>], code: Code, execution: &Execution) {
    let cause = error(code, execution);
    let hold = HoldRequest {
        source: Engine::Kernel,
        scope: Scope::Node,
        reason: Reason::Fault(code),
        restriction: Restriction::Halt,
    };
    let [notice, request, change] = outputs else {
        panic!("{outputs:?}");
    };
    assert_eq!([notice.index(), request.index(), change.index()], [0, 1, 2]);
    assert!(matches!(
        notice.output(),
        Output::Notice(sent) if *sent == Notice {
            source: Engine::Kernel,
            severity: Severity::Critical,
            code,
            scope: cause.scope,
            correlation: cause.correlation,
        }
    ));
    assert!(matches!(request.output(), Output::HoldRequest(sent) if *sent == hold));
    assert!(matches!(
        change.output(),
        Output::Fact(Fact::Hold(sent)) if *sent == HoldChange {
            hold,
            placed: true,
            state: TradingState::Halted,
        }
    ));
}

#[test]
fn a_fill_the_book_cannot_take_rolls_the_whole_turn_back() {
    let mut node = node(2, 8);
    node.step(&received(execution("exec-1", "FIRST")), &mut Booker::default())
        .commit();
    let before = committed(&node);
    assert_eq!(before, (1, 1, Decimal::ONE, 1, false));

    // The book has no room for a second position.
    let second = execution("exec-2", "SECOND");
    let candidate = node.step(&received(second.clone()), &mut Booker::default());
    assert_eq!(candidate.disposition(), Disposition::NotApplied);
    assert_eq!(candidate.fault(), Some(error(Code::CapacityReached, &second)));
    assert_faulted(candidate.outputs(), Code::CapacityReached, &second);
    candidate.commit();
    assert_eq!(committed(&node), (1, 1, Decimal::ONE, 1, true));
}

#[test]
fn a_failure_after_booking_undoes_the_ledger_the_order_and_the_book() {
    let mut node = node(1, 8);
    let first = execution("exec-1", "FIRST");
    let mut failing = Booker {
        fail_after_booking: true,
        ..Booker::default()
    };
    let candidate = node.step(&received(first.clone()), &mut failing);
    // The staged command is gone with the other ordinary outputs.
    assert_faulted(candidate.outputs(), Code::ArithmeticOverflow, &first);
    candidate.commit();
    assert_eq!(committed(&node), (0, 0, Decimal::ZERO, 0, true));

    // The id was not recorded, so a later turn books it.
    let mut cancelling = Booker {
        cancel: true,
        ..Booker::default()
    };
    let candidate = node.step(&received(first), &mut cancelling);
    assert_eq!(candidate.disposition(), Disposition::Applied);
    assert_eq!(candidate.fault(), None);
    // Controls would permit both commands, but the node holds all but the cancel.
    let outputs: Vec<_> = candidate
        .outputs()
        .iter()
        .map(node::OutputEnvelope::output)
        .collect();
    assert!(matches!(
        outputs[..],
        [
            Output::Fact(Fact::Command {
                result: CommandResult::Refused(Code::ArithmeticOverflow),
                ..
            }),
            Output::Command(true),
        ]
    ));
    candidate.commit();
    assert_eq!(committed(&node), (1, 1, Decimal::ONE, 1, true));
}

#[test]
fn a_full_ledger_faults_again_into_the_same_hold_without_allocating() {
    // One output, fewer than the reserve.
    let mut node = node(1, 1);
    node.step(&received(execution("exec-1", "FIRST")), &mut Booker::default())
        .commit();
    let second = execution("exec-2", "FIRST");
    let input = received(second.clone());
    let allocated = allocation_counter::measure(|| {
        for _ in 0..100 {
            node.step(&input, &mut Booker::default()).commit();
        }
    });
    assert_eq!(allocated.count_total, 0);
    assert_faulted(
        node.step(&input, &mut Booker::default()).outputs(),
        Code::CapacityReached,
        &second,
    );
    assert_eq!(committed(&node), (1, 1, Decimal::ONE, 1, true));
}

fn reported(node: &Node<Test>) -> (Option<(Code, Timestamp)>, TradingState) {
    node.read(|state| {
        let views = state.get().views();
        let holds = views.controls.get();
        (holds.fault, holds.trading_state())
    })
}

#[test]
fn a_second_fault_updates_the_one_hold_that_controls_reports() {
    let mut node = node(1, 8);
    let first = execution("exec-1", "FIRST");
    let mut failing = Booker {
        fail_after_booking: true,
        ..Booker::default()
    };
    let candidate = node.step(&received(first.clone()), &mut failing);
    assert_faulted(candidate.outputs(), Code::ArithmeticOverflow, &first);
    candidate.commit();
    let at = Timestamp::from_unix_nanos(2);
    assert_eq!(
        reported(&node),
        (Some((Code::ArithmeticOverflow, at)), TradingState::Halted)
    );

    node.step(&received(first), &mut Booker::default()).commit();
    let second = execution("exec-2", "FIRST");
    let mut later = received(second.clone());
    later.now = Timestamp::from_unix_nanos(3);
    let allocated = allocation_counter::measure(|| node.step(&later, &mut Booker::default()).commit());
    assert_eq!(allocated.count_total, 0);
    assert_faulted(
        node.step(&later, &mut Booker::default()).outputs(),
        Code::CapacityReached,
        &second,
    );
    assert_eq!(
        reported(&node),
        (Some((Code::CapacityReached, later.now)), TradingState::Halted)
    );
}

#[test]
fn a_full_controls_partition_still_takes_the_fault_hold() {
    let mut node = node(2, 8);
    let mut requesting = Booker {
        request_hold: true,
        ..Booker::default()
    };
    node.step(&received(execution("exec-1", "FIRST")), &mut requesting)
        .commit();
    assert_eq!(reported(&node), (None, TradingState::ReduceOnly));

    // Controls has no room for a second ordinary hold.
    let candidate = node.step(&received(execution("exec-2", "FIRST")), &mut requesting);
    assert_eq!(candidate.disposition(), Disposition::NotApplied);
    candidate.commit();
    let at = Timestamp::from_unix_nanos(2);
    assert_eq!(
        reported(&node),
        (Some((Code::CapacityReached, at)), TradingState::Halted)
    );
}

#[test]
fn a_dropped_faulted_turn_leaves_no_hold() {
    let mut node = node(1, 8);
    let mut failing = Booker {
        fail_after_booking: true,
        ..Booker::default()
    };
    let _ = node.step(&received(execution("exec-1", "FIRST")), &mut failing);
    assert_eq!(committed(&node), (0, 0, Decimal::ZERO, 0, false));
}

#[test]
fn the_kernel_cannot_subscribe() {
    assert_eq!(
        Subscriptions::new().subscribe(Tag::VenueInput, Engine::Kernel),
        Err(SubscriptionError::UnknownEngine {
            engine: Engine::Kernel
        })
    );
}
