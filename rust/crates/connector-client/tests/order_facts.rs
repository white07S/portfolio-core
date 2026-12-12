//! A connector's order events become the node's facts, or are refused.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    reason = "tests fail by panicking"
)]

use clock::Timestamp;
use connector_client::order_event_input;
use contracts::{
    AccountId, ClientOrderId, Envelope, Event, EventId, ExecutionId, GatewayLoginChanged, InstrumentId,
    LoginState, OrderAcknowledged, OrderCancelled, OrderFilled, OrderModified, OrderRejected, OrderSide,
    RejectCode, Source, Subject, VenueId,
};
use inbox::PoisonReason;
use instruments::{Instrument, InstrumentSet, InstrumentSpec, PriceSign, TickTable};
use money::{Currency, Price, Quantity};
use node::{Input, SourceTag, VenueFact};
use orders::{Execution, Fill, OrderEvent, Scope};
use rust_decimal::Decimal;

const CONNECTOR: SourceTag = SourceTag::new(7);

fn venue() -> VenueId {
    VenueId::new("example-venue").unwrap()
}

fn account() -> AccountId {
    AccountId::new("ACC-0001").unwrap()
}

fn scope() -> Scope {
    Scope::from_ids(venue(), account())
}

fn order() -> ClientOrderId {
    ClientOrderId::new("ord-1").unwrap()
}

fn usd() -> Currency {
    Currency::new("USD", 2).unwrap()
}

fn instruments() -> InstrumentSet {
    let spec = InstrumentSpec::new(
        Decimal::new(1, 2),
        Decimal::ONE,
        Decimal::ZERO,
        usd(),
        PriceSign::Positive,
    )
    .unwrap();
    InstrumentSet::new(vec![Instrument {
        id: InstrumentId::new("EXAMPLE").unwrap(),
        spec,
        tick_table: TickTable::flat(Decimal::new(1, 2)).unwrap(),
    }])
    .unwrap()
}

fn envelope(event: Event) -> Envelope {
    Envelope {
        id: EventId::new("evt-1").unwrap(),
        occurred_at_ms: 1,
        source: Source::new("connector").unwrap(),
        subject: Subject::new("orders.ACC-0001").unwrap(),
        event,
    }
}

fn filled() -> OrderFilled {
    OrderFilled {
        venue: venue(),
        account: account(),
        instrument: InstrumentId::new("EXAMPLE").unwrap(),
        side: OrderSide::Sell,
        currency: "USD".into(),
        client_order_id: order(),
        execution_id: ExecutionId::new("exec-1").unwrap(),
        quantity: "4".into(),
        price: "25.01".into(),
        executed_at_ns: 50,
    }
}

fn translate(event: Event) -> Result<Input, PoisonReason> {
    order_event_input(CONNECTOR, CONNECTOR, &envelope(event), &instruments())
}

fn order_fact(event: OrderEvent) -> Input {
    Input::Venue(VenueFact::Order {
        scope: scope(),
        client_order_id: order(),
        event,
    })
}

#[test]
fn each_order_event_is_its_fact() {
    let (venue, account, client_order_id) = (venue(), account(), order());
    assert_eq!(
        translate(Event::OrderAcknowledged(OrderAcknowledged {
            venue,
            account,
            client_order_id
        })),
        Ok(order_fact(OrderEvent::Acknowledged))
    );
    assert_eq!(
        translate(Event::OrderRejected(OrderRejected {
            venue,
            account,
            client_order_id,
            code: RejectCode::MarketClosed
        })),
        Ok(order_fact(OrderEvent::Rejected {
            code: RejectCode::MarketClosed
        }))
    );
    assert_eq!(
        translate(Event::OrderCancelled(OrderCancelled {
            venue,
            account,
            client_order_id
        })),
        Ok(order_fact(OrderEvent::Cancelled))
    );
    assert_eq!(
        translate(Event::OrderModified(OrderModified {
            venue,
            account,
            client_order_id,
            quantity: "8".into(),
            limit_price: Some("25.02".into()),
        })),
        Ok(order_fact(OrderEvent::Modified {
            quantity: Quantity::from_decimal(Decimal::new(8, 0)).unwrap(),
            limit_price: Some(Price::from_decimal(Decimal::new(2502, 2)).unwrap()),
        }))
    );
}

#[test]
fn a_fill_is_an_execution_with_the_instruments_currency() {
    assert_eq!(
        translate(Event::OrderFilled(filled())),
        Ok(Input::Venue(VenueFact::Execution(Execution {
            scope: scope(),
            instrument: InstrumentId::new("EXAMPLE").unwrap(),
            client_order_id: order(),
            side: OrderSide::Sell,
            fill: Fill {
                execution_id: ExecutionId::new("exec-1").unwrap(),
                quantity: Quantity::from_decimal(Decimal::new(4, 0)).unwrap(),
                price: Price::from_decimal(Decimal::new(2501, 2)).unwrap(),
                executed_at: Timestamp::from_unix_nanos(50),
            },
            currency: usd(),
        })))
    );
}

#[test]
fn what_cannot_be_read_is_refused() {
    let wrong = |change: fn(&mut OrderFilled)| {
        let mut fill = filled();
        change(&mut fill);
        translate(Event::OrderFilled(fill))
    };
    let refused = Err(PoisonReason::Undecodable);
    assert_eq!(
        wrong(|f| f.instrument = InstrumentId::new("OTHER").unwrap()),
        refused
    );
    assert_eq!(wrong(|f| f.currency = "EUR".into()), refused);
    assert_eq!(wrong(|f| f.currency = String::new()), refused);
    assert_eq!(wrong(|f| f.quantity = "four".into()), refused);
    assert_eq!(wrong(|f| f.quantity = "0".into()), refused);
    assert_eq!(wrong(|f| f.quantity = "1.5".into()), refused);
    assert_eq!(wrong(|f| f.price = "25.005".into()), refused);
    assert_eq!(wrong(|f| f.price = "-1".into()), refused);
    let modified = Event::OrderModified(OrderModified {
        venue: venue(),
        account: account(),
        client_order_id: order(),
        quantity: "many".into(),
        limit_price: None,
    });
    assert_eq!(translate(modified), refused);
}

#[test]
fn another_publisher_and_other_events_are_refused() {
    let fill = envelope(Event::OrderFilled(filled()));
    assert_eq!(
        order_event_input(CONNECTOR, SourceTag::new(9), &fill, &instruments()),
        Err(PoisonReason::UnknownType)
    );
    let login = Event::GatewayLoginChanged(GatewayLoginChanged {
        state: LoginState::LoggedOut,
    });
    assert_eq!(translate(login), Err(PoisonReason::UnknownType));
}

#[test]
fn a_refusal_names_no_venue_account_or_amount() {
    let mut fill = filled();
    fill.currency = "EUR".into();
    let reason = translate(Event::OrderFilled(fill)).unwrap_err();
    let text = format!("{reason:?}");
    for secret in ["example-venue", "ACC-0001", "25.01", "EUR"] {
        assert!(!text.contains(secret), "{text}");
    }
}

#[test]
fn an_event_naming_an_invalid_venue_or_account_never_decodes() {
    let json = envelope(Event::OrderAcknowledged(OrderAcknowledged {
        venue: venue(),
        account: account(),
        client_order_id: order(),
    }))
    .encode()
    .unwrap();
    for (from, to) in [("example-venue", ""), ("ACC-0001", "has space")] {
        let bad = json.replace(from, to);
        assert!(Envelope::decode(bad.as_bytes()).is_err(), "{bad}");
    }
}
