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
    AccountId, ApprovalDecided, ApprovalScope, ClientOrderId, CommandId, DecodeError, Envelope, Event,
    EventId, EvidenceId, ExecutionId, ExecutionPhase, FeeId, GatewayLoginChanged, HoldReason, HoldSource,
    InstrumentId, LoginState, LogoutReason, OperatorCommand, OperatorCommanded, OperatorScope,
    OrderAcknowledged, OrderCancel, OrderCancelled, OrderFee, OrderFilled, OrderModified, OrderModify,
    OrderPlace, OrderRejected, OrderSide, RejectCode, SequenceNumbers, SessionLogon, SessionLogout,
    SessionPeerDead, SessionPeerStatusChanged, Source, Subject, VenueId,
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
    order_event_input(
        CONNECTOR,
        &[scope()],
        CONNECTOR,
        &envelope(event),
        &instruments(),
        &[],
    )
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
fn what_cannot_be_represented_is_refused() {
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
    assert_eq!(wrong(|f| f.price = "cheap".into()), refused);
    assert_eq!(wrong(|f| f.price = "99999999999".into()), refused);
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
fn a_fill_off_the_instruments_grid_is_still_a_fill() {
    // A venue fills between ticks and in odd quantities; the grid is for the node's own orders.
    let mut fill = filled();
    fill.quantity = "1.5".into();
    fill.price = "25.005".into();
    let Ok(Input::Venue(VenueFact::Execution(execution))) = translate(Event::OrderFilled(fill)) else {
        panic!("an off-grid fill is refused");
    };
    assert_eq!(
        execution.fill.quantity,
        Quantity::from_decimal(Decimal::new(15, 1)).unwrap()
    );
    assert_eq!(
        execution.fill.price,
        Price::from_decimal(Decimal::new(25005, 3)).unwrap()
    );
}

#[test]
fn a_modification_is_read_as_the_venue_states_it() {
    let modified = Event::OrderModified(OrderModified {
        venue: venue(),
        account: account(),
        client_order_id: order(),
        quantity: "1.5".into(),
        limit_price: Some("25.005".into()),
    });
    assert_eq!(
        translate(modified),
        Ok(order_fact(OrderEvent::Modified {
            quantity: Quantity::from_decimal(Decimal::new(15, 1)).unwrap(),
            limit_price: Some(Price::from_decimal(Decimal::new(25005, 3)).unwrap()),
        }))
    );
}

#[test]
fn another_publisher_is_refused() {
    let fill = envelope(Event::OrderFilled(filled()));
    assert_eq!(
        order_event_input(
            CONNECTOR,
            &[scope()],
            SourceTag::new(9),
            &fill,
            &instruments(),
            &[]
        ),
        Err(PoisonReason::UnknownType)
    );
}

#[test]
fn a_connector_speaks_only_for_its_own_scopes() {
    let other_venue = VenueId::new("other-venue").unwrap();
    let other_account = AccountId::new("ACC-0002").unwrap();
    for (venue, account) in [
        (other_venue, account()),
        (venue(), other_account),
        (other_venue, other_account),
    ] {
        let mut fill = filled();
        (fill.venue, fill.account) = (venue, account);
        let events = [
            Event::OrderAcknowledged(OrderAcknowledged {
                venue,
                account,
                client_order_id: order(),
            }),
            Event::OrderRejected(OrderRejected {
                venue,
                account,
                client_order_id: order(),
                code: RejectCode::Other,
            }),
            Event::OrderCancelled(OrderCancelled {
                venue,
                account,
                client_order_id: order(),
            }),
            Event::OrderModified(OrderModified {
                venue,
                account,
                client_order_id: order(),
                quantity: "8".into(),
                limit_price: None,
            }),
            Event::OrderFilled(fill),
        ];
        for event in events {
            let name = event.type_name();
            assert_eq!(translate(event), Err(PoisonReason::UnknownType), "{name}");
        }
    }
    // Two scopes may be named: each is accepted, nothing else is.
    let both = [scope(), Scope::from_ids(other_venue, other_account)];
    let mut fill = filled();
    (fill.venue, fill.account) = (other_venue, other_account);
    let delivered = envelope(Event::OrderFilled(fill));
    assert!(order_event_input(CONNECTOR, &both, CONNECTOR, &delivered, &instruments(), &[]).is_ok());
    assert_eq!(
        order_event_input(CONNECTOR, &[], CONNECTOR, &delivered, &instruments(), &[]),
        Err(PoisonReason::UnknownType)
    );
}

#[test]
fn every_other_kind_of_event_is_refused() {
    let command = CommandId::new("cmd-1").unwrap();
    let sequence = || SequenceNumbers {
        last_sent: 1,
        last_received: 1,
    };
    let other = [
        Event::GatewayLoginChanged(GatewayLoginChanged {
            state: LoginState::LoggedOut,
        }),
        Event::SessionLogon(SessionLogon {
            peer: "peer".into(),
            sequence: sequence(),
        }),
        Event::SessionLogout(SessionLogout {
            peer: None,
            reason: LogoutReason::Shutdown,
            sequence: sequence(),
        }),
        Event::SessionPeerDead(SessionPeerDead {
            peer: "peer".into(),
            sequence: sequence(),
        }),
        Event::SessionPeerStatusChanged(SessionPeerStatusChanged {
            peer: "peer".into(),
            status: "up".into(),
            sequence: sequence(),
        }),
        Event::OrderPlace(OrderPlace {
            command_id: command,
            client_order_id: order(),
            venue: venue(),
            account: account(),
            instrument: InstrumentId::new("EXAMPLE").unwrap(),
            side: OrderSide::Buy,
            quantity: "1".into(),
            limit_price: None,
            phase: ExecutionPhase::Continuous,
            session: 1,
            occurrence: 1,
            deadline_ms: 1,
        }),
        Event::OrderModify(OrderModify {
            command_id: command,
            client_order_id: order(),
            quantity: Some("1".into()),
            limit_price: None,
            phase: ExecutionPhase::Continuous,
            session: 1,
            occurrence: 1,
            deadline_ms: 1,
        }),
        Event::OrderCancel(OrderCancel {
            command_id: command,
            client_order_id: order(),
            deadline_ms: 1,
        }),
        Event::ApprovalDecided(ApprovalDecided {
            request_id: command,
            approved: true,
            scope: ApprovalScope::Node {},
            principal: 1,
            expires_at_ns: 1,
        }),
        Event::OperatorCommand(OperatorCommanded {
            command_id: command,
            principal: 1,
            expires_at_ms: 1,
            command: OperatorCommand::ReleaseHold {
                source: HoldSource::Kernel,
                scope: OperatorScope::Node,
                reason: HoldReason::Operator,
            },
        }),
    ];
    assert_eq!(
        other.len(),
        10,
        "every event type that is not an order event of a connector"
    );
    for event in other {
        let name = event.type_name();
        assert_eq!(translate(event), Err(PoisonReason::UnknownType), "{name}");
    }
}

#[test]
fn a_venue_or_account_that_is_not_an_id_never_decodes() {
    let json = envelope(Event::OrderAcknowledged(OrderAcknowledged {
        venue: venue(),
        account: account(),
        client_order_id: order(),
    }))
    .encode()
    .unwrap();
    for (from, to) in [
        ("\"venue\":\"example-venue\"", "\"venue\":\"\""),
        ("\"account\":\"ACC-0001\"", "\"account\":\"has space\""),
    ] {
        assert!(json.contains(from), "{json}");
        let bad = json.replace(from, to);
        assert!(
            matches!(
                Envelope::decode(bad.as_bytes()),
                Err(DecodeError::InvalidData { .. })
            ),
            "{bad}"
        );
    }
}

#[test]
fn a_fill_whose_time_is_not_a_number_never_decodes() {
    let json = envelope(Event::OrderFilled(filled())).encode().unwrap();
    assert!(json.contains("\"executed_at_ns\":50"), "{json}");
    for time in ["\"soon\"", "null", "1.5"] {
        let bad = json.replace("\"executed_at_ns\":50", &format!("\"executed_at_ns\":{time}"));
        assert!(
            matches!(
                Envelope::decode(bad.as_bytes()),
                Err(DecodeError::InvalidData { .. })
            ),
            "{bad}"
        );
    }
}

fn fee() -> OrderFee {
    OrderFee {
        venue: venue(),
        account: account(),
        execution_id: ExecutionId::new("exec-1").unwrap(),
        fee_id: FeeId::new("fee-1").unwrap(),
        amount: "1.0050".into(),
        currency: "USD".into(),
        charged_at_ns: 60,
        evidence_id: EvidenceId::new("rpt-1").unwrap(),
    }
}

#[test]
fn a_fee_event_is_the_books_fee_input_with_its_amount_exact() {
    let expected = portfolio::ExecutionFee::new(
        scope(),
        FeeId::new("fee-1").unwrap(),
        ExecutionId::new("exec-1").unwrap(),
        portfolio::Balance::new(Decimal::new(10050, 4).normalize(), usd()),
        Timestamp::from_unix_nanos(60),
        EvidenceId::new("rpt-1").unwrap(),
    )
    .unwrap();
    assert_eq!(
        translate(Event::OrderFee(fee())),
        Ok(Input::Accounting(node::AccountingInput::Fee(expected)))
    );
    // Normalized where the input is built: the journal writes decimals normalized, so a replay
    // reads back the amount the turn applied. Trailing zeros of the text do not survive.
    let Ok(Input::Accounting(node::AccountingInput::Fee(got))) = translate(Event::OrderFee(fee())) else {
        panic!("a fee is refused");
    };
    assert_eq!(got.amount().amount().scale(), 3);
    // Finer than the currency's unit, and zero, are kept as they are.
    let mut fine = fee();
    fine.amount = "0.000001".into();
    let Ok(Input::Accounting(node::AccountingInput::Fee(got))) = translate(Event::OrderFee(fine)) else {
        panic!("a fine fee is refused");
    };
    assert_eq!(got.amount().amount(), Decimal::new(1, 6));
    let mut zero = fee();
    zero.amount = "0".into();
    assert!(translate(Event::OrderFee(zero)).is_ok());
}

#[test]
fn a_fee_that_cannot_be_read_is_refused_without_its_amount() {
    let refused = Err(PoisonReason::Undecodable);
    let wrong = |change: fn(&mut OrderFee)| {
        let mut fee = fee();
        change(&mut fee);
        translate(Event::OrderFee(fee))
    };
    assert_eq!(wrong(|f| f.amount = "-0.01".into()), refused);
    assert_eq!(wrong(|f| f.amount = "much".into()), refused);
    assert_eq!(wrong(|f| f.amount = String::new()), refused);
    assert_eq!(wrong(|f| f.currency = "EUR".into()), refused);
    assert_eq!(wrong(|f| f.currency = String::new()), refused);
    // More digits than a decimal holds.
    assert_eq!(wrong(|f| f.amount = format!("0.{}1", "0".repeat(40))), refused);
    assert_eq!(wrong(|f| f.amount = "9".repeat(40)), refused);
    // More digits than a decimal holds.
    assert_eq!(wrong(|f| f.amount = format!("0.{}1", "0".repeat(40))), refused);
    assert_eq!(wrong(|f| f.amount = "9".repeat(40)), refused);
    // A fee of another account, or from another publisher, is not this connector's to report.
    let mut elsewhere = fee();
    elsewhere.account = AccountId::new("ACC-0002").unwrap();
    assert_eq!(
        translate(Event::OrderFee(elsewhere)),
        Err(PoisonReason::UnknownType)
    );
    let other = SourceTag::new(8);
    assert_eq!(
        order_event_input(
            CONNECTOR,
            &[scope()],
            other,
            &envelope(Event::OrderFee(fee())),
            &instruments(),
            &[]
        ),
        Err(PoisonReason::UnknownType)
    );
}

#[test]
fn a_fee_in_a_currency_of_the_books_cash_that_no_instrument_settles_in_is_read() {
    let eur = Currency::new("EUR", 2).unwrap();
    let mut in_euro = fee();
    in_euro.currency = "EUR".into();
    let delivered = envelope(Event::OrderFee(in_euro));
    let input = order_event_input(
        CONNECTOR,
        &[scope()],
        CONNECTOR,
        &delivered,
        &instruments(),
        &[eur],
    );
    let Ok(Input::Accounting(node::AccountingInput::Fee(got))) = input else {
        panic!("a fee in the book's cash is refused: {input:?}");
    };
    assert_eq!(got.amount().currency(), eur);
    // The scale of an instrument's currency wins over a cash currency of the same code.
    let coarse = Currency::new("USD", 0).unwrap();
    let delivered = envelope(Event::OrderFee(fee()));
    let input = order_event_input(
        CONNECTOR,
        &[scope()],
        CONNECTOR,
        &delivered,
        &instruments(),
        &[coarse],
    );
    let Ok(Input::Accounting(node::AccountingInput::Fee(got))) = input else {
        panic!("a fee is refused");
    };
    assert_eq!(got.amount().currency(), usd());
    // In neither it stays refused.
    assert_eq!(
        order_event_input(
            CONNECTOR,
            &[scope()],
            CONNECTOR,
            &delivered_in("GBP"),
            &instruments(),
            &[eur]
        ),
        Err(PoisonReason::Undecodable)
    );
}

fn delivered_in(code: &str) -> Envelope {
    let mut other = fee();
    other.currency = code.into();
    envelope(Event::OrderFee(other))
}

#[test]
fn a_fee_of_another_venue_is_not_this_connectors_to_report() {
    let mut elsewhere = fee();
    elsewhere.venue = VenueId::new("other-venue").unwrap();
    assert_eq!(
        translate(Event::OrderFee(elsewhere)),
        Err(PoisonReason::UnknownType)
    );
}

#[test]
fn a_fee_whose_ids_or_time_or_fields_are_wrong_never_decodes() {
    let json = envelope(Event::OrderFee(fee())).encode().unwrap();
    assert!(json.contains("\"charged_at_ns\":60"), "{json}");
    let invalid = |bad: String| {
        assert!(
            matches!(
                Envelope::decode(bad.as_bytes()),
                Err(DecodeError::InvalidData { .. })
            ),
            "{bad}"
        );
    };
    for (field, value) in [
        ("fee_id", "\"\""),
        ("fee_id", "\"has space\""),
        ("execution_id", "\"\""),
        ("evidence_id", "\"\""),
        ("evidence_id", "7"),
        ("charged_at_ns", "\"soon\""),
        ("charged_at_ns", "null"),
        ("charged_at_ns", "1.5"),
        ("amount", "1.5"),
    ] {
        let current = match field {
            "fee_id" => "\"fee-1\"",
            "execution_id" => "\"exec-1\"",
            "evidence_id" => "\"rpt-1\"",
            "charged_at_ns" => "60",
            _ => "\"1.0050\"",
        };
        let key = format!("\"{field}\":{current}");
        assert!(json.contains(&key), "{json}");
        invalid(json.replace(&key, &format!("\"{field}\":{value}")));
    }
    // A missing field, and a field the event does not have.
    invalid(json.replace(",\"fee_id\":\"fee-1\"", ""));
    invalid(json.replace("\"amount\"", "\"extra\":1,\"amount\""));
}

#[test]
fn a_fee_goes_from_the_envelopes_bytes_to_the_books_input() {
    let bytes = envelope(Event::OrderFee(fee())).encode().unwrap();
    let decoded = Envelope::decode(bytes.as_bytes()).unwrap();
    let Ok(Input::Accounting(node::AccountingInput::Fee(got))) =
        order_event_input(CONNECTOR, &[scope()], CONNECTOR, &decoded, &instruments(), &[])
    else {
        panic!("a decoded fee is refused");
    };
    assert_eq!(got.id(), FeeId::new("fee-1").unwrap());
    assert_eq!(got.amount().amount(), Decimal::new(1005, 3));
    assert_eq!(got.effective_at(), Timestamp::from_unix_nanos(60));
}
