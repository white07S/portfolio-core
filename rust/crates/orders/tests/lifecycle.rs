#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test fails by panicking"
)]

//! The order lifecycle through its public API, with invented instruments and ids.

use std::time::Duration;

use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, Event, ExecutionId, OrderSide};
use ids::InstrumentId;
use ids::{ExecutionPhase, PhaseId, SessionId};
use instruments::{InstrumentSpec, PriceSign};
use money::{Currency, Price, Quantity, Size};
use orders::{
    Admission, Applied, Booking, CancelOrder, Command, EmptyModify, Execution, ExecutionLedger, Fill,
    FillBook, FillRefused, InvalidReason, LocalEvent, MAX_UNRESOLVED, ModifyOrder, Order, OrderEvent,
    PhaseChangeUnsupported, PlaceOrder, RejectCode, Scope, Status, WireError,
};
use rust_decimal::Decimal;

fn spec() -> InstrumentSpec {
    InstrumentSpec::new(
        Decimal::new(1, 2),
        Decimal::ONE,
        Decimal::ZERO,
        Currency::new("USD", 2).unwrap(),
        PriceSign::Positive,
    )
    .unwrap()
}

fn qty(n: i64) -> Quantity {
    spec().quantity(Decimal::new(n, 0)).unwrap()
}

fn px(hundredths: i64) -> Price {
    spec().price(Decimal::new(hundredths, 2)).unwrap()
}

fn oid() -> ClientOrderId {
    ClientOrderId::new("ord-1").unwrap()
}

fn cid(raw: &str) -> CommandId {
    CommandId::new(raw).unwrap()
}

fn place() -> PlaceOrder {
    PlaceOrder::new(
        cid("cmd-p"),
        oid(),
        Scope::new("example-venue", "ACC-0001").unwrap(),
        InstrumentId::new("EXAMPLE").unwrap(),
        OrderSide::Buy,
        qty(10),
        Some(px(2501)),
        auction(),
        1_000,
    )
}

fn auction() -> PhaseId {
    PhaseId {
        session: SessionId::new(1),
        occurrence: 7,
        phase: ExecutionPhase::ClosingAuction,
    }
}

fn the_fill(id: &str, quantity: Quantity) -> Fill {
    Fill {
        execution_id: ExecutionId::new(id).unwrap(),
        quantity,
        price: px(2501),
        executed_at: Timestamp::from_unix_nanos(0),
    }
}

fn scope() -> Scope {
    Scope::new("example-venue", "ACC-0001").unwrap()
}

fn execution(fill: Fill) -> Execution {
    Execution {
        scope: Scope::new("example-venue", "ACC-0001").unwrap(),
        instrument: InstrumentId::new("EXAMPLE").unwrap(),
        client_order_id: oid(),
        side: OrderSide::Buy,
        fill,
        currency: Currency::new("USD", 2).unwrap(),
    }
}

#[derive(Debug, Clone)]
enum Step {
    Event(OrderEvent),
    Local(LocalEvent),
    Fill(Fill),
}

impl From<OrderEvent> for Step {
    fn from(event: OrderEvent) -> Self {
        Self::Event(event)
    }
}

impl From<LocalEvent> for Step {
    fn from(event: LocalEvent) -> Self {
        Self::Local(event)
    }
}

fn fill(id: &str, n: i64) -> Step {
    Step::Fill(the_fill(id, qty(n)))
}

/// A book that takes every fill: these tests are about the order.
struct AnyBook;

impl FillBook for AnyBook {
    type Error = std::convert::Infallible;
    fn book(&mut self, _: Booking<'_>) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// An order with the ledger its fills pass through.
#[derive(Debug, Clone)]
struct Tracked {
    order: Order,
    ledger: ExecutionLedger,
}

impl std::ops::Deref for Tracked {
    type Target = Order;
    fn deref(&self) -> &Order {
        &self.order
    }
}

impl Tracked {
    fn new() -> Self {
        Self {
            order: Order::new(&place()),
            ledger: ExecutionLedger::new(100, Duration::from_secs(60)).unwrap(),
        }
    }

    fn apply(&mut self, step: impl Into<Step>) -> Applied {
        match step.into() {
            Step::Event(event) => self.order.apply(event),
            Step::Local(event) => self.order.apply_local(event),
            Step::Fill(fill) => {
                let now = Timestamp::from_unix_nanos(0);
                match self.ledger.admit(execution(fill), now).unwrap() {
                    Admission::Duplicate => Applied::Duplicate,
                    Admission::New(new) => match new.apply(&mut self.order, &mut AnyBook) {
                        Ok(applied) => applied,
                        Err(FillRefused::Order(reason)) => Applied::Invalid(reason),
                        Err(FillRefused::Book(never)) => match never {},
                    },
                }
            }
        }
    }
}

fn replay(steps: impl IntoIterator<Item = Step>) -> Tracked {
    let mut order = Tracked::new();
    for step in steps {
        order.apply(step);
    }
    order
}

fn modified(n: i64) -> OrderEvent {
    OrderEvent::Modified {
        quantity: qty(n),
        limit_price: Some(px(2501)),
    }
}

fn rejected() -> OrderEvent {
    OrderEvent::Rejected {
        code: RejectCode::Other,
    }
}

/// An order brought to `status` by legal events only.
fn order_in(status: Status) -> Tracked {
    let events = match status {
        Status::WaitingForApproval => {
            let mut order = Tracked::new();
            order.order = Order::awaiting_approval(&place());
            return order;
        }
        Status::NeverSent => vec![LocalEvent::NeverSent.into()],
        Status::PendingNew => vec![],
        Status::Working => vec![OrderEvent::Acknowledged.into()],
        Status::PartiallyFilled => vec![OrderEvent::Acknowledged.into(), fill("e0", 3)],
        Status::Filled => vec![OrderEvent::Acknowledged.into(), fill("e0", 10)],
        Status::Cancelled => vec![OrderEvent::Acknowledged.into(), OrderEvent::Cancelled.into()],
        Status::Rejected => vec![rejected().into()],
    };
    let order = replay(events);
    assert_eq!(order.status(), status);
    order
}

#[derive(Debug, PartialEq)]
enum Expect {
    To(Status),
    Dup,
    Invalid,
}

#[test]
fn transition_matrix() {
    use Expect::{Dup, Invalid, To};
    use Status::{
        Cancelled, Filled, NeverSent, PartiallyFilled, PendingNew, Rejected, WaitingForApproval, Working,
    };
    // Columns as in `statuses` below.
    let rows: Vec<(&str, Step, [Expect; 8])> = vec![
        (
            "ack",
            OrderEvent::Acknowledged.into(),
            [To(Working), Dup, Dup, Dup, Dup, Invalid, Invalid, Invalid],
        ),
        (
            "reject",
            rejected().into(),
            [
                To(Rejected),
                Invalid,
                Invalid,
                Invalid,
                Invalid,
                Dup,
                Invalid,
                Invalid,
            ],
        ),
        (
            "fill 2",
            fill("new", 2),
            [
                To(PartiallyFilled),
                To(PartiallyFilled),
                To(PartiallyFilled),
                To(Filled),
                To(Cancelled),
                Invalid,
                Invalid,
                Invalid,
            ],
        ),
        (
            "cancel",
            OrderEvent::Cancelled.into(),
            [
                To(Cancelled),
                To(Cancelled),
                To(Cancelled),
                Invalid,
                Dup,
                Invalid,
                Invalid,
                Invalid,
            ],
        ),
        (
            "modify",
            modified(12).into(),
            [
                Invalid,
                To(Working),
                To(PartiallyFilled),
                Invalid,
                Invalid,
                Invalid,
                Invalid,
                Invalid,
            ],
        ),
        (
            "unknown command",
            OrderEvent::CommandUnknown {
                command_id: cid("cmd-c"),
            }
            .into(),
            [
                To(PendingNew),
                To(Working),
                To(PartiallyFilled),
                To(Filled),
                To(Cancelled),
                To(Rejected),
                Invalid,
                Invalid,
            ],
        ),
        (
            "approve",
            LocalEvent::Approved.into(),
            [Dup, Dup, Dup, Dup, Dup, Dup, To(PendingNew), Invalid],
        ),
        (
            "never sent",
            LocalEvent::NeverSent.into(),
            [
                To(NeverSent),
                Invalid,
                Invalid,
                Invalid,
                Invalid,
                Invalid,
                To(NeverSent),
                Dup,
            ],
        ),
    ];
    let statuses = [
        PendingNew,
        Working,
        PartiallyFilled,
        Filled,
        Cancelled,
        Rejected,
        WaitingForApproval,
        NeverSent,
    ];
    for (name, event, expected) in rows {
        for (status, expect) in statuses.into_iter().zip(expected) {
            let mut order = order_in(status);
            let before = order.clone();
            let applied = order.apply(event.clone());
            let got = match (&applied, order.status()) {
                (Applied::Duplicate, _) => Dup,
                (Applied::HoldRequired, _) => panic!("no command here"),
                (Applied::Invalid(_), _) => Invalid,
                (Applied::Changed | Applied::Overfilled { .. }, s) => To(s),
            };
            assert_eq!(got, expect, "{name} on {status:?}");
            if matches!(applied, Applied::Duplicate | Applied::Invalid(_)) {
                assert_eq!(
                    order.status(),
                    before.status(),
                    "{name} on {status:?} kept the status"
                );
                assert_eq!(order.filled(), before.filled());
            }
        }
    }
}

#[test]
fn invalid_events_are_counted() {
    let mut order = order_in(Status::Filled);
    let applied = order.apply(OrderEvent::Cancelled);
    assert_eq!(
        applied,
        Applied::Invalid(InvalidReason::NotAllowedInStatus {
            status: Status::Filled,
            event: "cancelled"
        })
    );
    assert_eq!(order.status(), Status::Filled);
    assert_eq!(order.contradictions(), 1);
    order.apply(OrderEvent::Cancelled);
    assert_eq!(order.contradictions(), 2);
}

#[test]
fn a_repeated_execution_changes_nothing() {
    let mut order = order_in(Status::Working);
    assert_eq!(order.apply(fill("e1", 4)), Applied::Changed);
    let after_first = order.clone();
    assert_eq!(order.apply(fill("e1", 4)), Applied::Duplicate);
    assert_eq!(order.order, after_first.order);
    assert_eq!(order.ledger, after_first.ledger);
    assert_eq!(order.filled().to_decimal(), Decimal::new(4, 0));
}

#[test]
fn a_fill_before_the_acknowledgement_applies_and_the_late_ack_is_a_duplicate() {
    let mut order = order_in(Status::PendingNew);
    assert_eq!(order.apply(fill("e1", 10)), Applied::Changed);
    assert_eq!(order.status(), Status::Filled);
    assert_eq!(order.apply(OrderEvent::Acknowledged), Applied::Duplicate);
    assert_eq!(order.status(), Status::Filled);
}

#[test]
fn reordered_fills_reach_the_same_totals() {
    let a = replay([OrderEvent::Acknowledged.into(), fill("e1", 3), fill("e2", 7)]);
    let b = replay([fill("e2", 7), fill("e1", 3), OrderEvent::Acknowledged.into()]);
    assert_eq!((a.status(), a.filled()), (b.status(), b.filled()));
    assert_eq!(a.status(), Status::Filled);
}

#[test]
fn a_fill_after_a_cancel_applies() {
    let mut order = order_in(Status::Cancelled);
    assert_eq!(order.apply(fill("e1", 4)), Applied::Changed);
    assert_eq!(order.status(), Status::Cancelled);
    assert_eq!(order.filled().to_decimal(), Decimal::new(4, 0));
    assert_eq!(order.contradictions(), 0);
}

#[test]
fn an_overfill_is_recorded_and_flagged_not_clamped() {
    let mut order = order_in(Status::Working);
    assert_eq!(order.apply(fill("e1", 8)), Applied::Changed);
    assert_eq!(
        order.apply(fill("e2", 5)),
        Applied::Overfilled {
            excess: Size::from(qty(3))
        }
    );
    assert_eq!(order.filled().to_decimal(), Decimal::new(13, 0));
    assert_eq!(order.overfill(), Some(Size::from(qty(3))));
    assert_eq!(order.status(), Status::Filled);
    assert_eq!(order.fill_count(), 2);
    assert_eq!(
        order.filled_notional().to_decimal().unwrap(),
        Decimal::new(32_513, 2)
    );

    // A fill on an order that is already filled is an overfill too.
    assert!(matches!(order.apply(fill("e3", 1)), Applied::Overfilled { .. }));
    assert_eq!(order.overfill(), Some(Size::from(qty(4))));
}

#[test]
fn a_modify_changes_the_quantity_and_the_status_follows() {
    let mut order = order_in(Status::PartiallyFilled);
    assert_eq!(order.apply(modified(3)), Applied::Changed);
    assert_eq!(order.status(), Status::Filled);
    assert_eq!(order.quantity(), qty(3));
}

#[test]
fn unknown_and_refused_commands_leave_the_status_alone() {
    let mut order = order_in(Status::Working);
    let unknown = OrderEvent::CommandUnknown {
        command_id: cid("cmd-c"),
    };
    assert_eq!(order.apply(unknown.clone()), Applied::Changed);
    assert_eq!(order.apply(unknown), Applied::Duplicate);
    assert_eq!(order.unresolved().collect::<Vec<_>>(), [cid("cmd-c")]);
    assert_eq!(order.status(), Status::Working);

    let refused = OrderEvent::CommandRefused {
        command_id: cid("cmd-c"),
        code: RejectCode::TooLate,
    };
    assert_eq!(order.apply(refused), Applied::Changed);
    assert_eq!(order.unresolved().next(), None);
    assert_eq!(order.status(), Status::Working);
}

#[test]
fn a_fifth_unknown_command_is_refused_and_asks_for_a_hold() {
    let unknown = |id: &str| OrderEvent::CommandUnknown { command_id: cid(id) };
    let mut order = order_in(Status::Working);
    for id in ["c1", "c2", "c3", "c4"] {
        assert_eq!(order.apply(unknown(id)), Applied::Changed);
    }
    let full = order.order.clone();
    assert_eq!(order.apply(unknown("c5")), Applied::HoldRequired);
    assert_eq!(order.apply(unknown("c1")), Applied::Duplicate);
    assert_eq!(order.order, full);
    assert_eq!(order.unresolved().count(), MAX_UNRESOLVED);

    // Settling one in the middle keeps the others in order and frees a place.
    order.apply(OrderEvent::CommandConfirmed {
        command_id: cid("c2"),
    });
    assert_eq!(order.apply(unknown("c5")), Applied::Changed);
    assert_eq!(
        order.unresolved().collect::<Vec<_>>(),
        [cid("c1"), cid("c3"), cid("c4"), cid("c5")]
    );
}

#[test]
fn a_rejected_order_keeps_the_code() {
    let mut order = order_in(Status::PendingNew);
    assert_eq!(order.reject_code(), None);
    order.apply(OrderEvent::Rejected {
        code: RejectCode::MarketClosed,
    });
    order.apply(rejected());
    assert_eq!(order.reject_code(), Some(RejectCode::MarketClosed));
}

#[test]
fn an_order_owns_no_heap_memory() {
    assert!(!std::mem::needs_drop::<Order>());
}

#[test]
fn a_confirmation_settles_only_its_own_command() {
    let mut order = order_in(Status::Working);
    for id in ["cmd-m", "cmd-c"] {
        order.apply(OrderEvent::CommandUnknown { command_id: cid(id) });
    }
    // A cancel or modify confirmation names no command, so it settles none.
    order.apply(modified(5));
    order.apply(OrderEvent::Cancelled);
    assert_eq!(
        order.unresolved().collect::<Vec<_>>(),
        [cid("cmd-m"), cid("cmd-c")]
    );

    let confirm = OrderEvent::CommandConfirmed {
        command_id: cid("cmd-m"),
    };
    assert_eq!(order.apply(confirm.clone()), Applied::Changed);
    assert_eq!(order.apply(confirm), Applied::Duplicate);
    assert_eq!(order.unresolved().collect::<Vec<_>>(), [cid("cmd-c")]);
}

#[test]
fn the_same_updates_give_the_same_order() {
    let steps: Vec<Step> = vec![
        OrderEvent::Acknowledged.into(),
        fill("e1", 3),
        fill("e1", 3),
        OrderEvent::Cancelled.into(),
        fill("e2", 2),
        OrderEvent::Acknowledged.into(),
        OrderEvent::Cancelled.into(),
        modified(5).into(),
    ];
    let first = replay(steps.clone());
    assert_eq!(replay(steps).order, first.order);
    assert_eq!(first.status(), Status::Cancelled);
    assert_eq!(first.filled().to_decimal(), Decimal::new(5, 0));
    assert_eq!(first.contradictions(), 1);
}

#[test]
fn commands_share_the_order_and_keep_their_own_ids() {
    let p = Command::Place(place());
    let m =
        Command::Modify(ModifyOrder::new(cid("cmd-m"), oid(), Some(qty(5)), None, auction(), 2_000).unwrap());
    let c = Command::Cancel(CancelOrder::new(cid("cmd-c"), oid(), 3_000));
    assert!(p.client_order_id() == m.client_order_id() && m.client_order_id() == c.client_order_id());
    assert!(p.command_id() != m.command_id() && m.command_id() != c.command_id());
    assert!(!p.is_expired(999));
    assert!(p.is_expired(1_000));
    assert_eq!(c.deadline_ms(), 3_000);
    assert_eq!(
        ModifyOrder::new(cid("cmd-m"), oid(), None, None, auction(), 2_000),
        Err(EmptyModify)
    );
}

#[test]
fn commands_round_trip_through_their_wire_records() {
    let commands = [
        Command::Place(place()),
        Command::Modify(
            ModifyOrder::new(cid("cmd-m"), oid(), None, Some(px(2502)), auction(), 2_000).unwrap(),
        ),
        Command::Cancel(CancelOrder::new(cid("cmd-c"), oid(), 3_000)),
    ];
    for command in commands {
        assert_eq!(
            Command::from_event(&command.to_event(), &spec()).unwrap(),
            command
        );
    }
}

#[test]
fn events_round_trip_through_their_wire_records() {
    let events = [
        OrderEvent::Acknowledged,
        rejected(),
        OrderEvent::Cancelled,
        modified(8),
    ];
    for event in events {
        let wire = event.to_event(&scope(), &oid()).unwrap();
        assert_eq!(
            OrderEvent::from_event(&wire, None).unwrap(),
            (oid(), event.clone())
        );
        assert_eq!(
            OrderEvent::from_event(&wire, Some(&spec())).unwrap(),
            (oid(), event)
        );
    }
    let filled = the_fill("e1", qty(4));
    let wire = execution(filled.clone()).to_event();
    assert_eq!(Fill::from_event(&wire, &spec()).unwrap(), (oid(), filled));
    let unknown = OrderEvent::CommandUnknown {
        command_id: cid("cmd-c"),
    };
    assert_eq!(unknown.to_event(&scope(), &oid()), None);
}

#[test]
fn invalid_quantities_and_prices_are_rejected_at_the_boundary() {
    let wire = |quantity: &str, limit_price: Option<&str>| {
        Event::OrderPlace(contracts::OrderPlace {
            command_id: cid("cmd-p"),
            client_order_id: oid(),
            venue: contracts::VenueId::new("example-venue").unwrap(),
            account: contracts::AccountId::new("ACC-0001").unwrap(),
            instrument: InstrumentId::new("EXAMPLE").unwrap(),
            side: OrderSide::Buy,
            quantity: quantity.into(),
            limit_price: limit_price.map(Into::into),
            phase: ExecutionPhase::Continuous,
            session: 1,
            occurrence: 7,
            deadline_ms: 1_000,
        })
    };
    let err = |e: &Event| Command::from_event(e, &spec()).unwrap_err();
    assert!(matches!(
        err(&wire("0", Some("1.00"))),
        WireError::Amount {
            field: "quantity",
            ..
        }
    ));
    assert!(matches!(
        err(&wire("-3", Some("1.00"))),
        WireError::Amount {
            field: "quantity",
            ..
        }
    ));
    assert!(matches!(
        err(&wire("1.5", Some("1.00"))),
        WireError::Amount {
            field: "quantity",
            ..
        }
    ));
    assert!(matches!(
        err(&wire("1", Some("1.005"))),
        WireError::Amount {
            field: "limit_price",
            ..
        }
    ));
    assert!(matches!(
        err(&wire("1", Some("0"))),
        WireError::Amount {
            field: "limit_price",
            ..
        }
    ));
    assert!(matches!(err(&wire("ten", None)), WireError::NotDecimal { .. }));
    assert!(Command::from_event(&wire("1", None), &spec()).is_ok());

    let fill_wire = Event::OrderFilled(contracts::OrderFilled {
        venue: scope().venue(),
        account: scope().account(),
        instrument: InstrumentId::new("EXAMPLE").unwrap(),
        side: OrderSide::Buy,
        currency: "USD".into(),
        client_order_id: oid(),
        execution_id: ExecutionId::new("e1").unwrap(),
        quantity: "0".into(),
        price: "25.01".into(),
        executed_at_ns: 0,
    });
    assert!(Fill::from_event(&fill_wire, &spec()).is_err());
    assert!(matches!(
        OrderEvent::from_event(&Command::Place(place()).to_event(), Some(&spec())),
        Err(WireError::WrongKind("order.place"))
    ));
}

#[test]
fn fill_total_overflow_changes_nothing() {
    let mut order = Tracked::new();
    let max = Quantity::from_decimal(Decimal::new(i64::MAX, 9)).unwrap();
    let full = Step::Fill(the_fill("full", max));
    assert!(matches!(order.apply(full), Applied::Overfilled { .. }));
    let before = order.clone();
    let extra = the_fill("extra", qty(1));
    assert_eq!(
        order.apply(Step::Fill(extra)),
        Applied::Invalid(InvalidReason::Overflow)
    );
    assert_eq!(order.filled(), before.filled());
    assert_eq!(order.fill_count(), before.fill_count());
    assert_eq!(order.filled_notional(), before.filled_notional());
    assert_eq!(order.status(), before.status());
    assert_eq!(order.order, before.order);
    assert_eq!(order.ledger.len(), 1);
}

#[test]
fn wire_amounts_are_exact_and_written_without_trailing_zeros() {
    let wire = Event::OrderPlace(contracts::OrderPlace {
        command_id: cid("cmd-p"),
        client_order_id: oid(),
        venue: contracts::VenueId::new("example-venue").unwrap(),
        account: contracts::AccountId::new("ACC-0001").unwrap(),
        instrument: InstrumentId::new("EXAMPLE").unwrap(),
        side: OrderSide::Buy,
        quantity: "2.00000000000000".into(),
        limit_price: Some("25.00000000000000".into()),
        phase: ExecutionPhase::Continuous,
        session: 1,
        occurrence: 7,
        deadline_ms: 1_000,
    });
    let command = Command::from_event(&wire, &spec()).unwrap();
    let Event::OrderPlace(canonical) = command.to_event() else {
        panic!("place")
    };
    assert_eq!(canonical.quantity, "2");
    assert_eq!(canonical.limit_price.as_deref(), Some("25"));
    let modify = Command::Modify(
        ModifyOrder::new(
            cid("cmd-m"),
            oid(),
            Some(qty(2)),
            Some(px(2500)),
            auction(),
            1_000,
        )
        .unwrap(),
    );
    let Event::OrderModify(canonical) = modify.to_event() else {
        panic!("modify")
    };
    assert_eq!(canonical.quantity.as_deref(), Some("2"));
    assert_eq!(canonical.limit_price.as_deref(), Some("25"));
    let filled = Fill {
        price: px(2500),
        ..the_fill("e1", qty(2))
    };
    let Event::OrderFilled(e) = execution(filled).to_event() else {
        panic!("fill")
    };
    assert_eq!(e.quantity, "2");
    assert_eq!(e.price, "25");
    let modified = OrderEvent::Modified {
        quantity: qty(2),
        limit_price: Some(px(2500)),
    };
    let Some(Event::OrderModified(e)) = modified.to_event(&scope(), &oid()) else {
        panic!("modified")
    };
    assert_eq!(e.quantity, "2");
    assert_eq!(e.limit_price.as_deref(), Some("25"));
    for (text, expected) in [
        ("1.0000000001", Some(money::MoneyError::TooPrecise)),
        ("9223372036.854775808", Some(money::MoneyError::OutOfRange)),
        ("1.00000000000000000000000000001", None),
    ] {
        for field in ["quantity", "limit_price"] {
            let Event::OrderPlace(mut record) = wire.clone() else {
                panic!("place")
            };
            if field == "quantity" {
                record.quantity = text.into();
            } else {
                record.limit_price = Some(text.into());
            }
            let error = Command::from_event(&Event::OrderPlace(record), &spec()).unwrap_err();
            match &expected {
                Some(source) => assert_eq!(
                    error,
                    WireError::Amount {
                        field,
                        source: instruments::InstrumentError::Value(source.clone())
                    }
                ),
                None => assert_eq!(
                    error,
                    WireError::NotDecimal {
                        field,
                        text: text.into()
                    }
                ),
            }
        }
    }
}

#[test]
fn an_order_keeps_its_phase_and_refuses_a_modify_that_moves_it() {
    let mut order = Order::new(&place());
    assert_eq!(order.phase(), auction());
    let modify = |phase| ModifyOrder::new(cid("cmd-m"), oid(), Some(qty(5)), None, phase, 2_000).unwrap();
    assert_eq!(order.check_modify_phase(&modify(auction())), Ok(()));
    for other in [
        PhaseId {
            phase: ExecutionPhase::Continuous,
            ..auction()
        },
        PhaseId {
            occurrence: 8,
            ..auction()
        },
        PhaseId {
            session: SessionId::new(2),
            ..auction()
        },
    ] {
        assert_eq!(
            order.check_modify_phase(&modify(other)),
            Err(PhaseChangeUnsupported)
        );
    }
    order.apply(OrderEvent::Acknowledged);
    order.apply(OrderEvent::Modified {
        quantity: qty(5),
        limit_price: Some(px(2502)),
    });
    order.apply(OrderEvent::Cancelled);
    assert_eq!(order.phase(), auction());
}

#[test]
fn an_approved_order_goes_on_as_the_same_order() {
    let mut order = order_in(Status::WaitingForApproval);
    assert_eq!(order.apply(LocalEvent::Approved), Applied::Changed);
    assert_eq!(order.order, Order::new(&place()));
    assert_eq!(order.apply(OrderEvent::Acknowledged), Applied::Changed);
}

#[test]
fn an_unknown_command_keeps_a_pending_order_possibly_sent() {
    let mut order = order_in(Status::PendingNew);
    order.apply(OrderEvent::CommandUnknown {
        command_id: cid("cmd-c"),
    });
    assert!(matches!(order.apply(LocalEvent::NeverSent), Applied::Invalid(_)));
    assert_eq!(order.status(), Status::PendingNew);
}

#[test]
fn a_local_disposition_leaves_a_working_modification_alone() {
    for status in [Status::Working, Status::PartiallyFilled] {
        let mut order = order_in(status);
        let before = order.order.clone();
        assert_eq!(order.apply(LocalEvent::Approved), Applied::Duplicate);
        assert_eq!(order.order, before);
        assert!(matches!(order.apply(LocalEvent::NeverSent), Applied::Invalid(_)));
        assert_eq!(
            (
                order.status(),
                order.quantity(),
                order.limit_price(),
                order.filled()
            ),
            (status, before.quantity(), before.limit_price(), before.filled())
        );
        assert_eq!(order.contradictions(), 1);
    }
}

#[test]
fn a_fill_for_an_order_that_was_not_sent_is_refused_and_stays_new() {
    for status in [Status::WaitingForApproval, Status::NeverSent] {
        let mut order = order_in(status);
        let before = order.order.clone();
        assert_eq!(
            order.apply(fill("e1", 4)),
            Applied::Invalid(InvalidReason::NotAllowedInStatus {
                status,
                event: "filled"
            })
        );
        assert_eq!(order.order, before);
        assert!(order.ledger.is_empty());
    }
}

#[test]
fn an_order_keeps_the_scope_and_instrument_of_its_place() {
    let place = place();
    for order in [Order::new(&place), Order::awaiting_approval(&place)] {
        assert_eq!(order.scope(), place.scope);
        assert_eq!(order.instrument(), place.instrument);
    }
}
