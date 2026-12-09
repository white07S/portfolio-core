#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "tests fail by panicking and use small invented numbers"
)]

//! The venue contract suite against the simulated venue behind its orders-port adapter, and
//! the adapter's own conversion of reports to venue facts.
//!
//! A [`node_runtime::Dispatch`] can only be made by the runtime, so these tests reach the
//! port's `send` through the same private step it uses. `tests/orders_port_send.rs` drives
//! `send` itself, through a runner.

use std::task::{Context, Poll, Waker};
use std::time::Duration;

use clock::Timestamp;
use contracts::{ClientOrderId, CommandId};
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId};
use instruments::{InstrumentSpec, PriceSign};
use journal::RecordSeq;
use market_data::{Header, Quote, SourceTag};
use money::{Currency, Price, Quantity};
use node::VenueFact;
use node_runtime::OrdersPort;
use node_runtime::{SendResult, Transport};
use orders::{Command, CommandOutcome, OrderEvent, PlaceOrder, Scope};
use rust_decimal::Decimal;

use crate::{Config, FeeSchedule, FeeTiming, SimOrders, SimVenue};
/// A schedule that charges nothing, for tests that are not about fees.
fn no_fees() -> FeeSchedule {
    FeeSchedule::new(Decimal::ZERO, Decimal::ZERO, Decimal::ZERO, FeeTiming::WithFill).unwrap()
}

use venue_contract::{Behaviour, DuplicateSend, Fact, Setup, VenueHarness, run_all};

const T0_MS: i64 = 1_700_000_000_000;

fn px(hundredths: i64) -> Price {
    Price::from_decimal(Decimal::new(hundredths, 2)).unwrap()
}
fn qty(n: i64) -> Quantity {
    Quantity::from_decimal(Decimal::new(n, 0)).unwrap()
}
fn instrument() -> InstrumentId {
    InstrumentId::new("EXAMPLE").unwrap()
}
fn scope() -> Scope {
    Scope::new("example-venue", "ACC-0001").unwrap()
}
fn continuous() -> PhaseId {
    PhaseId {
        session: SessionId::new(1),
        occurrence: 1,
        phase: ExecutionPhase::Continuous,
    }
}
fn start() -> Timestamp {
    Timestamp::from_unix_millis(T0_MS)
}

/// A venue over `setup`'s market, shown as one quote at `setup.start`.
fn adapter(setup: &Setup) -> SimOrders {
    let spec = InstrumentSpec::new(
        Decimal::new(1, 2),
        setup.lot.to_decimal(),
        Decimal::ZERO,
        setup.currency,
        PriceSign::Positive,
    )
    .unwrap();
    let config = Config::new(setup.scope, setup.instrument, spec, Decimal::ONE, no_fees()).unwrap();
    let mut orders = SimOrders::new(SimVenue::new(config), setup.start);
    let header = Header::new(setup.instrument, SourceTag::new(1), setup.start, setup.start);
    let quote = Quote::new(
        header,
        Some((setup.bid, setup.bid_size)),
        Some((setup.ask, setup.ask_size)),
    );
    orders.set_session(Some(setup.phase.session));
    orders.on_quote(setup.start, &quote).unwrap();
    orders
}

struct Harness {
    orders: SimOrders,
    now: Timestamp,
}

impl VenueHarness for Harness {
    fn start(setup: &Setup) -> Self {
        Self {
            orders: adapter(setup),
            now: setup.start,
        }
    }

    fn behaviour(&self) -> Behaviour {
        Behaviour::new(DuplicateSend::Refused)
    }

    fn send(&mut self, command: Command) -> CommandOutcome {
        let record = RecordSeq::FIRST;
        self.orders.take(record, command);
        let mut context = Context::from_waker(Waker::noop());
        let Poll::Ready(SendResult {
            record: back,
            transport,
        }) = OrdersPort::<Command>::poll_result(&mut self.orders, &mut context)
        else {
            panic!("a send left no result");
        };
        assert_eq!(back, record);
        match transport {
            Transport::Called(outcome) => outcome,
            Transport::NotSent(code) => panic!("not sent: {code:?}"),
        }
    }

    fn advance(&mut self, to: Timestamp) {
        self.now = to;
        self.orders.advance(to);
    }

    fn drain(&mut self) -> Vec<Fact> {
        let mut out = Vec::new();
        while let Some((_, fact)) = self.orders.facts().pop_due(self.now) {
            out.push(match fact {
                VenueFact::Order {
                    client_order_id,
                    event,
                    ..
                } => Fact::Order {
                    client_order_id,
                    event,
                },
                VenueFact::Execution(execution) => Fact::Execution(execution),
                other => panic!("the venue reported {other:?}"),
            });
        }
        out
    }
}

fn setup(lot: Decimal) -> Setup {
    Setup::new(
        scope(),
        instrument(),
        Currency::new("USD", 2).unwrap(),
        continuous(),
        start(),
        (px(2500), qty(5)),
        (px(2501), qty(3)),
        Quantity::from_decimal(lot).unwrap(),
    )
    .unwrap()
}

#[test]
fn the_venue_passes_the_contract_suite() {
    let violations = run_all::<Harness>(&setup(Decimal::ONE));
    assert!(violations.is_empty(), "{violations:#?}");
}

#[test]
fn the_venue_passes_the_suite_with_the_smallest_lot() {
    let violations = run_all::<Harness>(&setup(Decimal::new(1, 9)));
    assert!(violations.is_empty(), "{violations:#?}");
}

fn buy(n: u32, limit: i64, deadline: Timestamp) -> Command {
    Command::Place(PlaceOrder::new(
        CommandId::new(format!("cmd-{n}")).unwrap(),
        ClientOrderId::new(format!("ord-{n}")).unwrap(),
        contracts::OrderSide::Buy,
        qty(5),
        Some(px(limit)),
        continuous(),
        deadline.unix_millis(),
    ))
}

#[test]
fn reports_wait_in_the_queue_for_their_time_and_carry_the_scope() {
    let mut orders = adapter(&setup(Decimal::ONE));
    let deadline = start().plus(Duration::from_secs(10));
    // Marketable for 3 at the ask, 2 resting until the deadline.
    orders.submit(buy(1, 2501, deadline)).unwrap();
    assert_eq!(orders.facts().next_at(), Some(start()));

    orders.advance(deadline);
    let mut seen = Vec::new();
    while let Some((at, fact)) = orders.facts().pop_due(deadline) {
        seen.push((at, fact));
    }
    assert!(seen.windows(2).all(|pair| pair[0].0 <= pair[1].0));
    let (at, last) = seen.last().unwrap();
    assert_eq!(*at, deadline);
    assert_eq!(
        last,
        &VenueFact::Order {
            scope: scope(),
            client_order_id: ClientOrderId::new("ord-1").unwrap(),
            event: OrderEvent::Cancelled,
        }
    );
    assert!(orders.facts().is_empty());
}

#[test]
fn a_fact_is_not_released_before_its_time() {
    let mut orders = adapter(&setup(Decimal::ONE));
    orders
        .submit(buy(1, 2501, start().plus(Duration::from_secs(10))))
        .unwrap();
    let before = Timestamp::from_unix_millis(T0_MS - 1);
    assert!(orders.facts().pop_due(before).is_none());
    assert!(orders.facts().pop_due(start()).is_some());
}

#[test]
fn the_port_names_the_ids_and_has_no_result_before_a_send() {
    let mut orders = adapter(&setup(Decimal::ONE));
    let command = buy(7, 2501, start().plus(Duration::from_secs(10)));
    let identity = orders.identity(&command);
    assert_eq!(identity.command_id, CommandId::new("cmd-7").unwrap());
    assert_eq!(identity.client_order_id, ClientOrderId::new("ord-7").unwrap());
    let mut context = Context::from_waker(Waker::noop());
    assert!(matches!(
        OrdersPort::<Command>::poll_result(&mut orders, &mut context),
        Poll::Pending
    ));
}

#[test]
fn a_send_queues_its_result_under_its_record_and_a_stopped_venue_answers_not_sent() {
    let mut orders = adapter(&setup(Decimal::ONE));
    let mut context = Context::from_waker(Waker::noop());
    let deadline = start().plus(Duration::from_secs(10));
    orders.take(RecordSeq::FIRST, buy(1, 2501, deadline));
    let Poll::Ready(result) = OrdersPort::<Command>::poll_result(&mut orders, &mut context) else {
        panic!("no result");
    };
    assert_eq!(result.record, RecordSeq::FIRST);
    assert!(matches!(
        result.transport,
        Transport::Called(CommandOutcome::Success)
    ));
    assert!(matches!(
        OrdersPort::<Command>::poll_result(&mut orders, &mut context),
        Poll::Pending
    ));
    assert!(orders.facts().next_at().is_some());

    // The same command id again, after the venue stopped, is not sent.
    orders.broken = Some(crate::SimError::ExecutionCounter);
    orders.take(RecordSeq::FIRST, buy(2, 2501, deadline));
    let Poll::Ready(result) = OrdersPort::<Command>::poll_result(&mut orders, &mut context) else {
        panic!("no result");
    };
    assert!(matches!(result.transport, Transport::NotSent(_)));
}
