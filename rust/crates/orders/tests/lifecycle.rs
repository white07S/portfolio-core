#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test fails by panicking"
)]

//! The order lifecycle through its public API, with invented instruments and ids.

use contracts::{ClientOrderId, CommandId, Event, ExecutionId, OrderSide};
use instruments::{InstrumentSpec, PriceSign};
use money::{Currency, Price, Quantity, Size};
use orders::{
    Applied, CancelOrder, Command, EmptyModify, Fill, InvalidReason, ModifyOrder, Order, OrderEvent,
    PlaceOrder, Status, WireError, replay,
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
        OrderSide::Buy,
        qty(10),
        Some(px(2501)),
        1_000,
    )
}

fn fill(id: &str, n: i64) -> OrderEvent {
    OrderEvent::Filled(Fill {
        execution_id: ExecutionId::new(id).unwrap(),
        quantity: qty(n),
        price: px(2501),
    })
}

fn modified(n: i64) -> OrderEvent {
    OrderEvent::Modified {
        quantity: qty(n),
        limit_price: Some(px(2501)),
    }
}

fn rejected() -> OrderEvent {
    OrderEvent::Rejected { reason: "no".into() }
}

/// An order brought to `status` by legal events only.
fn order_in(status: Status) -> Order {
    let events = match status {
        Status::PendingNew => vec![],
        Status::Working => vec![OrderEvent::Acknowledged],
        Status::PartiallyFilled => vec![OrderEvent::Acknowledged, fill("e0", 3)],
        Status::Filled => vec![OrderEvent::Acknowledged, fill("e0", 10)],
        Status::Cancelled => vec![OrderEvent::Acknowledged, OrderEvent::Cancelled],
        Status::Rejected => vec![rejected()],
    };
    let order = replay(&place(), events);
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
    use Status::{Cancelled, Filled, PartiallyFilled, PendingNew, Rejected, Working};
    let rows: Vec<(&str, OrderEvent, [Expect; 6])> = vec![
        (
            "ack",
            OrderEvent::Acknowledged,
            [To(Working), Dup, Dup, Dup, Dup, Invalid],
        ),
        (
            "reject",
            rejected(),
            [To(Rejected), Invalid, Invalid, Invalid, Invalid, Dup],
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
            ],
        ),
        (
            "cancel",
            OrderEvent::Cancelled,
            [To(Cancelled), To(Cancelled), To(Cancelled), Invalid, Dup, Invalid],
        ),
        (
            "modify",
            modified(12),
            [
                Invalid,
                To(Working),
                To(PartiallyFilled),
                Invalid,
                Invalid,
                Invalid,
            ],
        ),
    ];
    let statuses = [PendingNew, Working, PartiallyFilled, Filled, Cancelled, Rejected];
    for (name, event, expected) in rows {
        for (status, expect) in statuses.into_iter().zip(expected) {
            let mut order = order_in(status);
            let before = order.clone();
            let applied = order.apply(event.clone());
            let got = match (&applied, order.status()) {
                (Applied::Duplicate, _) => Dup,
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
fn invalid_events_are_kept_for_reconciliation() {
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
    assert_eq!(order.invalid().len(), 1);
    assert_eq!(order.invalid()[0].event, OrderEvent::Cancelled);
}

#[test]
fn a_repeated_execution_changes_nothing() {
    let mut order = order_in(Status::Working);
    assert_eq!(order.apply(fill("e1", 4)), Applied::Changed);
    let after_first = order.clone();
    assert_eq!(order.apply(fill("e1", 4)), Applied::Duplicate);
    assert_eq!(order, after_first);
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
    let a = replay(&place(), [OrderEvent::Acknowledged, fill("e1", 3), fill("e2", 7)]);
    let b = replay(&place(), [fill("e2", 7), fill("e1", 3), OrderEvent::Acknowledged]);
    assert_eq!((a.status(), a.filled()), (b.status(), b.filled()));
    assert_eq!(a.status(), Status::Filled);
}

#[test]
fn a_fill_after_a_cancel_applies() {
    let mut order = order_in(Status::Cancelled);
    assert_eq!(order.apply(fill("e1", 4)), Applied::Changed);
    assert_eq!(order.status(), Status::Cancelled);
    assert_eq!(order.filled().to_decimal(), Decimal::new(4, 0));
    assert!(order.invalid().is_empty());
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
    assert_eq!(order.fills().len(), 2);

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
    assert_eq!(order.unresolved(), [cid("cmd-c")]);
    assert_eq!(order.status(), Status::Working);

    let refused = OrderEvent::CommandRefused {
        command_id: cid("cmd-c"),
        reason: "too late".into(),
    };
    assert_eq!(order.apply(refused), Applied::Changed);
    assert!(order.unresolved().is_empty());
    assert_eq!(order.status(), Status::Working);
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
    assert_eq!(order.unresolved(), [cid("cmd-m"), cid("cmd-c")]);

    let confirm = OrderEvent::CommandConfirmed {
        command_id: cid("cmd-m"),
    };
    assert_eq!(order.apply(confirm.clone()), Applied::Changed);
    assert_eq!(order.apply(confirm), Applied::Duplicate);
    assert_eq!(order.unresolved(), [cid("cmd-c")]);
}

#[test]
fn replay_equals_stepwise_application() {
    let events = vec![
        OrderEvent::Acknowledged,
        fill("e1", 3),
        fill("e1", 3),
        OrderEvent::Cancelled,
        fill("e2", 2),
        OrderEvent::Acknowledged,
        OrderEvent::Cancelled,
        modified(5),
    ];
    let mut stepwise = Order::new(&place());
    for e in events.clone() {
        stepwise.apply(e);
    }
    assert_eq!(replay(&place(), events.clone()), stepwise);
    assert_eq!(replay(&place(), events), stepwise);
    assert_eq!(stepwise.status(), Status::Cancelled);
    assert_eq!(stepwise.filled().to_decimal(), Decimal::new(5, 0));
    assert_eq!(stepwise.invalid().len(), 1);
}

#[test]
fn commands_share_the_order_and_keep_their_own_ids() {
    let p = Command::Place(place());
    let m = Command::Modify(ModifyOrder::new(cid("cmd-m"), oid(), Some(qty(5)), None, 2_000).unwrap());
    let c = Command::Cancel(CancelOrder::new(cid("cmd-c"), oid(), 3_000));
    assert!(p.client_order_id() == m.client_order_id() && m.client_order_id() == c.client_order_id());
    assert!(p.command_id() != m.command_id() && m.command_id() != c.command_id());
    assert!(!p.is_expired(999));
    assert!(p.is_expired(1_000));
    assert_eq!(c.deadline_ms(), 3_000);
    assert_eq!(
        ModifyOrder::new(cid("cmd-m"), oid(), None, None, 2_000),
        Err(EmptyModify)
    );
}

#[test]
fn commands_round_trip_through_their_wire_records() {
    let commands = [
        Command::Place(place()),
        Command::Modify(ModifyOrder::new(cid("cmd-m"), oid(), None, Some(px(2502)), 2_000).unwrap()),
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
        fill("e1", 4),
        OrderEvent::Cancelled,
        modified(8),
    ];
    for event in events {
        let wire = event.to_event(&oid()).unwrap();
        assert_eq!(OrderEvent::from_event(&wire, &spec()).unwrap(), (oid(), event));
    }
    let unknown = OrderEvent::CommandUnknown {
        command_id: cid("cmd-c"),
    };
    assert_eq!(unknown.to_event(&oid()), None);
}

#[test]
fn invalid_quantities_and_prices_are_rejected_at_the_boundary() {
    let wire = |quantity: &str, limit_price: Option<&str>| {
        Event::OrderPlace(contracts::OrderPlace {
            command_id: cid("cmd-p"),
            client_order_id: oid(),
            side: OrderSide::Buy,
            quantity: quantity.into(),
            limit_price: limit_price.map(Into::into),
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
        client_order_id: oid(),
        execution_id: ExecutionId::new("e1").unwrap(),
        quantity: "0".into(),
        price: "25.01".into(),
    });
    assert!(OrderEvent::from_event(&fill_wire, &spec()).is_err());
    assert!(matches!(
        OrderEvent::from_event(&Command::Place(place()).to_event(), &spec()),
        Err(WireError::WrongKind("order.place"))
    ));
}

#[test]
fn fill_total_overflow_preserves_the_order_and_keeps_the_event() {
    let mut order = Order::new(&place());
    let full = OrderEvent::Filled(Fill {
        execution_id: ExecutionId::new("full").unwrap(),
        quantity: Quantity::from_decimal(Decimal::new(i64::MAX, 9)).unwrap(),
        price: px(100),
    });
    assert!(matches!(order.apply(full), Applied::Overfilled { .. }));
    let before = order.clone();
    let extra = fill("extra", 1);
    assert_eq!(
        order.apply(extra.clone()),
        Applied::Invalid(InvalidReason::Overflow)
    );
    assert_eq!(order.filled(), before.filled());
    assert_eq!(order.fills(), before.fills());
    assert_eq!(order.status(), before.status());
    assert_eq!(order.invalid().last().unwrap().event, extra);
}

#[test]
fn wire_amounts_are_exact_and_written_without_trailing_zeros() {
    let wire = Event::OrderPlace(contracts::OrderPlace {
        command_id: cid("cmd-p"),
        client_order_id: oid(),
        side: OrderSide::Buy,
        quantity: "2.00000000000000".into(),
        limit_price: Some("25.00000000000000".into()),
        deadline_ms: 1_000,
    });
    let command = Command::from_event(&wire, &spec()).unwrap();
    let Event::OrderPlace(canonical) = command.to_event() else {
        panic!("place")
    };
    assert_eq!(canonical.quantity, "2");
    assert_eq!(canonical.limit_price.as_deref(), Some("25"));
    let modify =
        Command::Modify(ModifyOrder::new(cid("cmd-m"), oid(), Some(qty(2)), Some(px(2500)), 1_000).unwrap());
    let Event::OrderModify(canonical) = modify.to_event() else {
        panic!("modify")
    };
    assert_eq!(canonical.quantity.as_deref(), Some("2"));
    assert_eq!(canonical.limit_price.as_deref(), Some("25"));
    let filled = OrderEvent::Filled(Fill {
        execution_id: ExecutionId::new("e1").unwrap(),
        quantity: qty(2),
        price: px(2500),
    });
    let Some(Event::OrderFilled(e)) = filled.to_event(&oid()) else {
        panic!("fill")
    };
    assert_eq!(e.quantity, "2");
    assert_eq!(e.price, "25");
    let modified = OrderEvent::Modified {
        quantity: qty(2),
        limit_price: Some(px(2500)),
    };
    let Some(Event::OrderModified(e)) = modified.to_event(&oid()) else {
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
