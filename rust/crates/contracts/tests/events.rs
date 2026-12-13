#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test fails by panicking"
)]

//! Every event: its golden JSON (the wire format, fixed), its round trip, and the version rule.

use contracts::{
    AccountId, AccountScope, Aggressor, ApprovalDecided, ApprovalScope, ClientOrderId, CommandId, Continuity,
    DataDefect, DataRefusal, DataStream, DecodeError, Envelope, Event, EventId, EvidenceId, ExecutionId,
    ExecutionPhase, FeeId, Freshness, GatewayLoginChanged, HoldReason, HoldSource, InstrumentId, LoginState,
    LogoutReason, MismatchedObservation, MissingRange, NodeData, Observation, OperatorCommand,
    OperatorCommanded, OperatorScope, OrderAcknowledged, OrderCancel, OrderCancelled, OrderFee, OrderFilled,
    OrderModified, OrderModify, OrderPlace, OrderRejected, OrderSide, QuoteLevel, RejectCode,
    SequenceNumbers, SessionLogon, SessionLogout, SessionPeerDead, SessionPeerStatusChanged, Source,
    StreamKind, StreamObservation, StreamPosition, Subject, VenueId,
};

fn cmd(raw: &str) -> CommandId {
    CommandId::new(raw).unwrap()
}

fn venue() -> VenueId {
    VenueId::new("example-venue").unwrap()
}

fn account() -> AccountId {
    AccountId::new("ACC-0001").unwrap()
}

fn order(raw: &str) -> ClientOrderId {
    ClientOrderId::new(raw).unwrap()
}

const SEQ: SequenceNumbers = SequenceNumbers {
    last_sent: 7,
    last_received: 9,
};
const SEQ_JSON: &str = r#"{"last_sent":7,"last_received":9}"#;

fn envelope(event: Event) -> Envelope {
    Envelope {
        id: EventId::new("evt-1").unwrap(),
        occurred_at_ms: 1_700_000_000_123,
        source: Source::new("gateway-a").unwrap(),
        subject: Subject::new("events.test").unwrap(),
        event,
    }
}

fn golden(event_type: &str, data: &str) -> String {
    format!(
        r#"{{"id":"evt-1","type":"{event_type}","version":1,"occurred_at_ms":1700000000123,"source":"gateway-a","subject":"events.test","data":{data}}}"#
    )
}

fn operator(command: OperatorCommand) -> Event {
    Event::OperatorCommand(OperatorCommanded {
        command_id: cmd("op-1"),
        principal: 3,
        expires_at_ms: 1_700_000_060_000,
        command,
    })
}

fn cases() -> Vec<(Event, String)> {
    let mut cases = vec![
        (
            operator(OperatorCommand::Halt {
                scope: OperatorScope::Node,
            }),
            golden(
                "operator.command",
                r#"{"command_id":"op-1","principal":3,"expires_at_ms":1700000060000,"command":{"halt":{"scope":"node"}}}"#,
            ),
        ),
        (
            operator(OperatorCommand::Kill {
                scope: OperatorScope::Account(AccountScope {
                    venue: VenueId::new("example-venue").unwrap(),
                    account: AccountId::new("ACC-0001").unwrap(),
                }),
            }),
            golden(
                "operator.command",
                r#"{"command_id":"op-1","principal":3,"expires_at_ms":1700000060000,"command":{"kill":{"scope":{"account":{"venue":"example-venue","account":"ACC-0001"}}}}}"#,
            ),
        ),
        (
            operator(OperatorCommand::Cancel {
                client_order_id: order("ord-1"),
            }),
            golden(
                "operator.command",
                r#"{"command_id":"op-1","principal":3,"expires_at_ms":1700000060000,"command":{"cancel":{"client_order_id":"ord-1"}}}"#,
            ),
        ),
        (
            operator(OperatorCommand::Reconcile {
                scope: AccountScope {
                    venue: VenueId::new("example-venue").unwrap(),
                    account: AccountId::new("ACC-0001").unwrap(),
                },
            }),
            golden(
                "operator.command",
                r#"{"command_id":"op-1","principal":3,"expires_at_ms":1700000060000,"command":{"reconcile":{"scope":{"venue":"example-venue","account":"ACC-0001"}}}}"#,
            ),
        ),
        (
            operator(OperatorCommand::ReleaseHold {
                source: HoldSource::Controls,
                scope: OperatorScope::Strategy(4),
                reason: HoldReason::Finding {
                    control: 7,
                    number: None,
                },
            }),
            golden(
                "operator.command",
                r#"{"command_id":"op-1","principal":3,"expires_at_ms":1700000060000,"command":{"release_hold":{"source":"controls","scope":{"strategy":4},"reason":{"finding":{"control":7,"number":null}}}}}"#,
            ),
        ),
        (
            operator(OperatorCommand::ReleaseHold {
                source: HoldSource::Kernel,
                scope: OperatorScope::Node,
                reason: HoldReason::Startup,
            }),
            golden(
                "operator.command",
                r#"{"command_id":"op-1","principal":3,"expires_at_ms":1700000060000,"command":{"release_hold":{"source":"kernel","scope":"node","reason":"startup"}}}"#,
            ),
        ),
        (
            Event::ApprovalDecided(ApprovalDecided {
                request_id: cmd("approval-1"),
                approved: true,
                scope: ApprovalScope::Node {},
                principal: 1,
                expires_at_ns: 1_700_000_300_000_000_000,
            }),
            golden(
                "approval.decided",
                r#"{"request_id":"approval-1","approved":true,"scope":{"scope":"node"},"principal":1,"expires_at_ns":1700000300000000000}"#,
            ),
        ),
        (
            Event::ApprovalDecided(ApprovalDecided {
                request_id: cmd("approval-2"),
                approved: false,
                scope: ApprovalScope::Account {
                    venue: VenueId::new("example-venue").unwrap(),
                    account: AccountId::new("ACC-0001").unwrap(),
                },
                principal: 2,
                expires_at_ns: 1,
            }),
            golden(
                "approval.decided",
                r#"{"request_id":"approval-2","approved":false,"scope":{"scope":"account","venue":"example-venue","account":"ACC-0001"},"principal":2,"expires_at_ns":1}"#,
            ),
        ),
        (
            Event::GatewayLoginChanged(GatewayLoginChanged {
                state: LoginState::LoggedIn,
            }),
            golden("gateway.login_state_changed", r#"{"state":"logged_in"}"#),
        ),
        (
            Event::GatewayLoginChanged(GatewayLoginChanged {
                state: LoginState::LoggedOut,
            }),
            golden("gateway.login_state_changed", r#"{"state":"logged_out"}"#),
        ),
        (
            Event::SessionLogon(SessionLogon {
                peer: "broker".into(),
                sequence: SEQ,
            }),
            golden(
                "session.logon",
                &format!(r#"{{"peer":"broker","sequence":{SEQ_JSON}}}"#),
            ),
        ),
        (
            Event::SessionLogout(SessionLogout {
                peer: Some("broker".into()),
                reason: LogoutReason::HeartbeatTimeout,
                sequence: SEQ,
            }),
            golden(
                "session.logout",
                &format!(r#"{{"peer":"broker","reason":"heartbeat_timeout","sequence":{SEQ_JSON}}}"#),
            ),
        ),
        (
            Event::SessionLogout(SessionLogout {
                peer: None,
                reason: LogoutReason::LogonTimeout,
                sequence: SEQ,
            }),
            golden(
                "session.logout",
                &format!(r#"{{"peer":null,"reason":"logon_timeout","sequence":{SEQ_JSON}}}"#),
            ),
        ),
        (
            Event::SessionPeerDead(SessionPeerDead {
                peer: "broker".into(),
                sequence: SEQ,
            }),
            golden(
                "session.peer_dead",
                &format!(r#"{{"peer":"broker","sequence":{SEQ_JSON}}}"#),
            ),
        ),
        (
            Event::SessionPeerStatusChanged(SessionPeerStatusChanged {
                peer: "broker".into(),
                status: "degraded".into(),
                sequence: SEQ,
            }),
            golden(
                "session.peer_status_changed",
                &format!(r#"{{"peer":"broker","status":"degraded","sequence":{SEQ_JSON}}}"#),
            ),
        ),
        (
            Event::OrderPlace(OrderPlace {
                command_id: cmd("cmd-p1"),
                client_order_id: order("ord-1"),
                venue: VenueId::new("example-venue").unwrap(),
                account: AccountId::new("ACC-0001").unwrap(),
                instrument: InstrumentId::new("EXAMPLE").unwrap(),
                side: OrderSide::Buy,
                quantity: "10".into(),
                limit_price: Some("25.01".into()),
                phase: ExecutionPhase::ClosingAuction,
                session: 1,
                occurrence: 7,
                deadline_ms: 1_700_000_005_000,
            }),
            golden_v2(
                "order.place",
                r#"{"command_id":"cmd-p1","client_order_id":"ord-1","venue":"example-venue","account":"ACC-0001","instrument":"EXAMPLE","side":"buy","quantity":"10","limit_price":"25.01","phase":"closing_auction","session":1,"occurrence":7,"deadline_ms":1700000005000}"#,
            ),
        ),
        (
            Event::OrderModify(OrderModify {
                command_id: cmd("cmd-m1"),
                client_order_id: order("ord-1"),
                quantity: None,
                limit_price: Some("25.02".into()),
                phase: ExecutionPhase::Continuous,
                session: 1,
                occurrence: 7,
                deadline_ms: 1_700_000_005_000,
            }),
            golden_v2(
                "order.modify",
                r#"{"command_id":"cmd-m1","client_order_id":"ord-1","quantity":null,"limit_price":"25.02","phase":"continuous","session":1,"occurrence":7,"deadline_ms":1700000005000}"#,
            ),
        ),
        (
            Event::OrderCancel(OrderCancel {
                command_id: cmd("cmd-c1"),
                client_order_id: order("ord-1"),
                deadline_ms: 1_700_000_005_000,
            }),
            golden(
                "order.cancel",
                r#"{"command_id":"cmd-c1","client_order_id":"ord-1","deadline_ms":1700000005000}"#,
            ),
        ),
        (
            Event::OrderAcknowledged(OrderAcknowledged {
                venue: venue(),
                account: account(),
                client_order_id: order("ord-1"),
            }),
            golden_v2(
                "order.acknowledged",
                r#"{"venue":"example-venue","account":"ACC-0001","client_order_id":"ord-1"}"#,
            ),
        ),
        (
            Event::OrderRejected(OrderRejected {
                venue: venue(),
                account: account(),
                client_order_id: order("ord-1"),
                code: RejectCode::UnknownInstrument,
            }),
            golden_v2(
                "order.rejected",
                r#"{"venue":"example-venue","account":"ACC-0001","client_order_id":"ord-1","code":"unknown_instrument"}"#,
            ),
        ),
        (
            Event::OrderFilled(OrderFilled {
                venue: venue(),
                account: account(),
                instrument: InstrumentId::new("EXAMPLE").unwrap(),
                side: OrderSide::Buy,
                currency: "USD".into(),
                client_order_id: order("ord-1"),
                execution_id: ExecutionId::new("exec-1").unwrap(),
                quantity: "4".into(),
                price: "25.01".into(),
                executed_at_ns: 1_700_000_000_000_000_001,
            }),
            golden_v2(
                "order.filled",
                r#"{"venue":"example-venue","account":"ACC-0001","instrument":"EXAMPLE","side":"buy","currency":"USD","client_order_id":"ord-1","execution_id":"exec-1","quantity":"4","price":"25.01","executed_at_ns":1700000000000000001}"#,
            ),
        ),
        (
            Event::OrderCancelled(OrderCancelled {
                venue: venue(),
                account: account(),
                client_order_id: order("ord-1"),
            }),
            golden_v2(
                "order.cancelled",
                r#"{"venue":"example-venue","account":"ACC-0001","client_order_id":"ord-1"}"#,
            ),
        ),
        (
            Event::OrderModified(OrderModified {
                venue: venue(),
                account: account(),
                client_order_id: order("ord-1"),
                quantity: "8".into(),
                limit_price: None,
            }),
            golden_v2(
                "order.modified",
                r#"{"venue":"example-venue","account":"ACC-0001","client_order_id":"ord-1","quantity":"8","limit_price":null}"#,
            ),
        ),
        (
            Event::OrderFee(OrderFee {
                venue: venue(),
                account: account(),
                execution_id: ExecutionId::new("exec-1").unwrap(),
                fee_id: FeeId::new("fee-1").unwrap(),
                amount: "0.0100".into(),
                currency: "USD".into(),
                charged_at_ns: 1_700_000_000_000_000_002,
                evidence_id: EvidenceId::new("rpt-1").unwrap(),
            }),
            golden(
                "order.fee",
                r#"{"venue":"example-venue","account":"ACC-0001","execution_id":"exec-1","fee_id":"fee-1","amount":"0.0100","currency":"USD","charged_at_ns":1700000000000000002,"evidence_id":"rpt-1"}"#,
            ),
        ),
    ];
    cases.extend(node_data_cases());
    cases
}

fn node_data_cases() -> Vec<(Event, String)> {
    let instrument = InstrumentId::new("EXAMPLE").unwrap();
    let bar = DataStream {
        source: 7,
        instrument,
        kind: StreamKind::Bar { interval: 3 },
    };
    let missing = Some(MissingRange { first: 5, last: 6 });
    vec![
        (
            Event::NodeData(NodeData::Admitted {
                sample: StreamObservation::new(
                    bar,
                    Observation::Bar {
                        open_time_ns: 1_699_976_600_000_000_000,
                        open: "25.01".into(),
                        high: "26".into(),
                        low: "24".into(),
                        close: "25.123456789".into(),
                        volume: "100.50".into(),
                    },
                )
                .unwrap(),
                revision: 1,
                generation: 2,
                sequence: 7,
                event_time_ns: 1_700_000_000_000_000_000,
                receive_time_ns: 1_700_000_000_000_000_001,
                continuity: Continuity::Native,
                freshness: Freshness::Current,
                defects: vec![DataDefect::Gap],
                missing,
            }),
            golden(
                "node.data",
                concat!(
                    r#"{"kind":"admitted","stream":{"source":7,"instrument":"EXAMPLE","kind":{"bar":{"interval":3}}},"#,
                    r#""observation":{"bar":{"open_time_ns":1699976600000000000,"open":"25.01","high":"26","low":"24","close":"25.123456789","volume":"100.50"}},"#,
                    r#""revision":1,"generation":2,"sequence":7,"event_time_ns":1700000000000000000,"receive_time_ns":1700000000000000001,"#,
                    r#""continuity":"native","freshness":"current","defects":["gap"],"missing":{"first":5,"last":6}}"#,
                ),
            ),
        ),
        (
            Event::NodeData(NodeData::Admitted {
                sample: StreamObservation::new(
                    DataStream {
                        source: 0,
                        instrument,
                        kind: StreamKind::Quote,
                    },
                    Observation::Quote {
                        bid: Some(QuoteLevel {
                            price: "25.0100".into(),
                            quantity: "1.5".into(),
                        }),
                        ask: None,
                    },
                )
                .unwrap(),
                revision: 1,
                generation: 2,
                sequence: 8,
                event_time_ns: 10,
                receive_time_ns: 11,
                continuity: Continuity::IngressCounter,
                freshness: Freshness::Closed,
                defects: vec![DataDefect::OneSided],
                missing: None,
            }),
            golden(
                "node.data",
                concat!(
                    r#"{"kind":"admitted","stream":{"source":0,"instrument":"EXAMPLE","kind":"quote"},"#,
                    r#""observation":{"quote":{"bid":{"price":"25.0100","quantity":"1.5"},"ask":null}},"#,
                    r#""revision":1,"generation":2,"sequence":8,"event_time_ns":10,"receive_time_ns":11,"#,
                    r#""continuity":"ingress_counter","freshness":"closed","defects":["one_sided"],"missing":null}"#,
                ),
            ),
        ),
        (
            Event::NodeData(NodeData::Admitted {
                sample: StreamObservation::new(
                    DataStream {
                        source: 7,
                        instrument,
                        kind: StreamKind::Trade,
                    },
                    Observation::Trade {
                        price: "10.5".into(),
                        quantity: "1".into(),
                        aggressor: Aggressor::Sell,
                    },
                )
                .unwrap(),
                revision: 1,
                generation: 2,
                sequence: 9,
                event_time_ns: 12,
                receive_time_ns: 13,
                continuity: Continuity::Native,
                freshness: Freshness::Current,
                defects: vec![],
                missing: None,
            }),
            golden(
                "node.data",
                concat!(
                    r#"{"kind":"admitted","stream":{"source":7,"instrument":"EXAMPLE","kind":"trade"},"#,
                    r#""observation":{"trade":{"price":"10.5","quantity":"1","aggressor":"sell"}},"#,
                    r#""revision":1,"generation":2,"sequence":9,"event_time_ns":12,"receive_time_ns":13,"#,
                    r#""continuity":"native","freshness":"current","defects":[],"missing":null}"#,
                ),
            ),
        ),
        (
            Event::NodeData(NodeData::Refused {
                source: 7,
                instrument,
                known_instrument: false,
                position: None,
                reason: DataRefusal::UnknownInstrument,
            }),
            golden(
                "node.data",
                r#"{"kind":"refused","source":7,"instrument":"EXAMPLE","known_instrument":false,"position":null,"reason":"unknown_instrument"}"#,
            ),
        ),
        (
            Event::NodeData(NodeData::Refused {
                source: 8,
                instrument,
                known_instrument: true,
                position: Some(StreamPosition {
                    generation: 2,
                    sequence: 9,
                }),
                reason: DataRefusal::WrongSource,
            }),
            golden(
                "node.data",
                r#"{"kind":"refused","source":8,"instrument":"EXAMPLE","known_instrument":true,"position":{"generation":2,"sequence":9},"reason":"wrong_source"}"#,
            ),
        ),
        (
            Event::NodeData(NodeData::Quality {
                stream: bar,
                freshness: Freshness::Stale,
                defects: vec![DataDefect::Gap, DataDefect::MissingBar],
                missing,
            }),
            golden(
                "node.data",
                r#"{"kind":"quality","stream":{"source":7,"instrument":"EXAMPLE","kind":{"bar":{"interval":3}}},"freshness":"stale","defects":["gap","missing_bar"],"missing":{"first":5,"last":6}}"#,
            ),
        ),
        (
            Event::NodeData(NodeData::Recovered {
                stream: bar,
                generation: 3,
                sequence: 10,
                cleared: vec![DataDefect::Gap, DataDefect::MissingBar],
            }),
            golden(
                "node.data",
                r#"{"kind":"recovered","stream":{"source":7,"instrument":"EXAMPLE","kind":{"bar":{"interval":3}}},"generation":3,"sequence":10,"cleared":["gap","missing_bar"]}"#,
            ),
        ),
    ]
}

#[test]
fn a_quote_stream_cannot_carry_a_trade() {
    let (sample, json) = node_data_cases()
        .into_iter()
        .find_map(|(event, json)| {
            let Event::NodeData(NodeData::Admitted { sample, .. }) = event else {
                return None;
            };
            (sample.stream().kind == StreamKind::Trade).then_some((sample, json))
        })
        .unwrap();
    let quote = DataStream {
        kind: StreamKind::Quote,
        ..sample.stream()
    };
    assert_eq!(
        StreamObservation::new(quote, sample.observation().clone()),
        Err(MismatchedObservation)
    );

    let mut wire: serde_json::Value = serde_json::from_str(&json).unwrap();
    *wire.pointer_mut("/data/stream").unwrap() = serde_json::to_value(quote).unwrap();
    assert!(matches!(
        Envelope::decode(&serde_json::to_vec(&wire).unwrap()),
        Err(DecodeError::InvalidData { event_type, .. }) if event_type == "node.data"
    ));
}

#[test]
fn node_data_refuses_an_unknown_version_before_reading_the_payload() {
    let json = golden_v2("node.data", "{}");
    assert!(matches!(
        Envelope::decode(json.as_bytes()),
        Err(DecodeError::UnsupportedVersion { event_type, version: 2, supported: 1 })
            if event_type == "node.data"
    ));
}

#[test]
fn node_data_requires_each_non_optional_field() {
    for (_, json) in node_data_cases() {
        let wire: serde_json::Value = serde_json::from_str(&json).unwrap();
        let data = wire.get("data").unwrap().as_object().unwrap();
        for field in data.keys() {
            let mut without = data.clone();
            without.remove(field);
            let changed = golden("node.data", &serde_json::to_string(&without).unwrap());
            let result = Envelope::decode(changed.as_bytes());
            if matches!(field.as_str(), "missing" | "position") {
                assert!(result.is_ok(), "{field}: {result:?}");
            } else {
                assert!(
                    matches!(result, Err(DecodeError::InvalidData { .. })),
                    "{field}: {json}"
                );
            }
        }
    }
}

#[test]
fn node_data_refuses_unknown_kinds_and_codes_partial_pairs_and_numeric_amounts() {
    use serde_json::{Value, json};

    let fixtures: Vec<Value> = node_data_cases()
        .into_iter()
        .map(|(_, json)| serde_json::from_str(&json).unwrap())
        .collect();
    for (path, invalid) in [
        ("/data/kind", json!("other")),
        ("/data/stream/kind", json!("other")),
        ("/data/observation", json!({"other": {}})),
        ("/data/stream/kind/bar/interval", Value::Null),
        ("/data/observation/bar/close", json!(1)),
        ("/data/observation/bar/volume", json!(1)),
        ("/data/observation/quote/bid", json!({"price": "25"})),
        ("/data/observation/trade/price", json!(1)),
        ("/data/observation/trade/aggressor", json!("other")),
        ("/data/position", json!({"sequence": 9})),
        ("/data/reason", json!("other")),
        ("/data/cleared", json!(["other"])),
        ("/data/missing", json!({"first": 5})),
    ] {
        let mut wire = fixtures
            .iter()
            .find(|wire| wire.pointer(path).is_some())
            .unwrap()
            .clone();
        *wire.pointer_mut(path).unwrap() = invalid;
        assert!(
            matches!(
                Envelope::decode(&serde_json::to_vec(&wire).unwrap()),
                Err(DecodeError::InvalidData { .. })
            ),
            "{path}: {wire}"
        );
    }
}

#[test]
fn every_event_encodes_to_its_golden_json() {
    for (event, json) in cases() {
        assert_eq!(envelope(event).encode().unwrap(), json);
    }
}

#[test]
fn every_event_decodes_from_its_golden_json_and_round_trips() {
    for (event, json) in cases() {
        let decoded = Envelope::decode(json.as_bytes()).unwrap();
        assert_eq!(decoded, envelope(event));
        assert_eq!(
            Envelope::decode(decoded.encode().unwrap().as_bytes()).unwrap(),
            decoded
        );
    }
}

#[test]
fn every_logout_reason_round_trips_and_matches_the_session_crate() {
    let ours: Vec<String> = [
        LogoutReason::Shutdown,
        LogoutReason::HeartbeatTimeout,
        LogoutReason::LogonTimeout,
        LogoutReason::LogoutTimeout,
        LogoutReason::SequenceError,
        LogoutReason::SequenceExhausted,
        LogoutReason::StaleSendingTime,
        LogoutReason::ProtocolError,
        LogoutReason::Disconnected,
    ]
    .iter()
    .map(|r| serde_json::to_value(r).unwrap().as_str().unwrap().to_owned())
    .collect();
    let theirs: Vec<&str> = session::LogoutReason::ALL.iter().map(|r| r.as_str()).collect();
    assert_eq!(ours, theirs);
    for name in &ours {
        let r: LogoutReason = serde_json::from_value(name.clone().into()).unwrap();
        assert_eq!(
            serde_json::to_value(r).unwrap(),
            serde_json::Value::from(name.clone())
        );
    }
}

fn golden_v2(event_type: &str, data: &str) -> String {
    golden(event_type, data).replace(r#""version":1,"#, r#""version":2,"#)
}

#[test]
fn a_command_without_a_phase_is_refused_and_never_defaulted() {
    for event_type in ["order.place", "order.modify"] {
        // Version 1, from before commands named a phase.
        let old = golden(event_type, "{}");
        assert!(matches!(
            Envelope::decode(old.as_bytes()),
            Err(DecodeError::UnsupportedVersion {
                version: 1,
                supported: 2,
                ..
            })
        ));
    }
    for (event, json) in cases() {
        if !matches!(event, Event::OrderPlace(_) | Event::OrderModify(_)) {
            continue;
        }
        for field in [r#""session":1,"#, r#""occurrence":7,"#] {
            let missing = json.replace(field, "");
            assert!(matches!(
                Envelope::decode(missing.as_bytes()),
                Err(DecodeError::InvalidData { .. })
            ));
        }
        for unknown in [r#""phase":"opening_auction""#, r#""phase":null"#] {
            let start = json.find(r#""phase":""#).unwrap();
            let end = start + json[start..].find(',').unwrap();
            let wrong = format!("{}{unknown}{}", &json[..start], &json[end..]);
            assert!(matches!(
                Envelope::decode(wrong.as_bytes()),
                Err(DecodeError::InvalidData { .. })
            ));
        }
    }
}

#[test]
fn an_operator_command_without_its_expiry_is_refused_and_never_defaulted() {
    for (event, json) in cases() {
        if !matches!(event, Event::OperatorCommand(_)) {
            continue;
        }
        let missing = json.replace(r#""expires_at_ms":1700000060000,"#, "");
        assert_ne!(missing, json);
        assert!(matches!(
            Envelope::decode(missing.as_bytes()),
            Err(DecodeError::InvalidData { .. })
        ));
    }
}

#[test]
fn an_order_event_of_version_1_is_refused_and_one_without_its_scope_is_not_defaulted() {
    for (event, json) in cases() {
        let ty = event.type_name();
        if !matches!(
            ty,
            "order.acknowledged" | "order.rejected" | "order.cancelled" | "order.modified" | "order.filled"
        ) {
            continue;
        }
        let old = json.replace(r#""version":2,"#, r#""version":1,"#);
        assert!(
            matches!(
                Envelope::decode(old.as_bytes()),
                Err(DecodeError::UnsupportedVersion {
                    version: 1,
                    supported: 2,
                    ..
                })
            ),
            "{ty}"
        );
        let mut fields = vec![r#""venue":"example-venue","#, r#""account":"ACC-0001","#];
        if ty == "order.filled" {
            fields.extend([
                r#""instrument":"EXAMPLE","#,
                r#""side":"buy","#,
                r#""currency":"USD","#,
            ]);
        }
        for field in fields {
            let missing = json.replace(field, "");
            assert_ne!(missing, json);
            assert!(
                matches!(
                    Envelope::decode(missing.as_bytes()),
                    Err(DecodeError::InvalidData { .. })
                ),
                "{ty} {field}"
            );
        }
        for bad in [r#""venue":"""#, r#""account":"""#] {
            let key = bad.split(':').next().unwrap();
            let start = json.find(key).unwrap();
            let end = start + json[start..].find(',').unwrap();
            let wrong = format!("{}{bad}{}", &json[..start], &json[end..]);
            assert!(
                matches!(
                    Envelope::decode(wrong.as_bytes()),
                    Err(DecodeError::InvalidData { .. })
                ),
                "{ty} {bad}"
            );
        }
    }
}

#[test]
fn a_place_without_its_scope_or_instrument_is_refused_and_never_defaulted() {
    // The earlier version 2 form named neither.
    let earlier = golden_v2(
        "order.place",
        r#"{"command_id":"cmd-p1","client_order_id":"ord-1","side":"buy","quantity":"10","limit_price":"25.01","phase":"closing_auction","session":1,"occurrence":7,"deadline_ms":1700000005000}"#,
    );
    assert!(matches!(
        Envelope::decode(earlier.as_bytes()),
        Err(DecodeError::InvalidData { .. })
    ));
    let (_, place) = cases()
        .into_iter()
        .find(|(event, _)| matches!(event, Event::OrderPlace(_)))
        .unwrap();
    for field in [
        r#""venue":"example-venue","#,
        r#""account":"ACC-0001","#,
        r#""instrument":"EXAMPLE","#,
    ] {
        let missing = place.replace(field, "");
        assert_ne!(missing, place);
        assert!(matches!(
            Envelope::decode(missing.as_bytes()),
            Err(DecodeError::InvalidData { .. })
        ));
    }
}

#[test]
fn an_added_field_is_ignored() {
    let json = golden(
        "gateway.login_state_changed",
        r#"{"state":"logged_in","since":5}"#,
    )
    .replace(r#""version":1,"#, r#""version":1,"trace":"x","#);
    assert!(Envelope::decode(json.as_bytes()).is_ok());
}

#[test]
fn an_unknown_version_is_refused() {
    let json = golden("session.logon", "{}").replace(r#""version":1"#, r#""version":2"#);
    match Envelope::decode(json.as_bytes()) {
        Err(DecodeError::UnsupportedVersion {
            event_type,
            version: 2,
            supported: 1,
        }) => assert_eq!(event_type, "session.logon"),
        other => panic!("{other:?}"),
    }
    let zero = golden("session.logon", "{}").replace(r#""version":1"#, r#""version":0"#);
    assert!(matches!(
        Envelope::decode(zero.as_bytes()),
        Err(DecodeError::UnsupportedVersion { version: 0, .. })
    ));
}

#[test]
fn unknown_types_bad_data_and_bad_envelopes_are_refused() {
    assert!(matches!(
        Envelope::decode(golden("market.tick", "{}").as_bytes()),
        Err(DecodeError::UnknownType(t)) if t == "market.tick"
    ));
    assert!(matches!(
        Envelope::decode(golden("session.logon", r#"{"peer":"b"}"#).as_bytes()),
        Err(DecodeError::InvalidData { .. })
    ));
    assert!(matches!(
        Envelope::decode(
            golden(
                "session.logout",
                &format!(r#"{{"peer":"b","reason":"nope","sequence":{SEQ_JSON}}}"#)
            )
            .as_bytes()
        ),
        Err(DecodeError::InvalidData { .. })
    ));
    assert!(matches!(Envelope::decode(b"[]"), Err(DecodeError::Malformed(_))));
    let empty_id = golden("session.logon", "{}").replace("evt-1", "");
    assert!(matches!(
        Envelope::decode(empty_id.as_bytes()),
        Err(DecodeError::InvalidField { field: "id", .. })
    ));
}

#[test]
fn an_over_long_id_fails_the_decode() {
    let data = format!(
        r#"{{"venue":"example-venue","account":"ACC-0001","client_order_id":"{}"}}"#,
        "a".repeat(37)
    );
    let decoded = Envelope::decode(golden_v2("order.acknowledged", &data).as_bytes());
    assert!(
        matches!(decoded, Err(DecodeError::InvalidData { .. })),
        "{decoded:?}"
    );
}

#[test]
fn an_operator_command_with_an_unknown_name_or_field_is_refused() {
    for data in [
        r#"{"command_id":"op-1","principal":3,"expires_at_ms":1700000060000,"command":{"flatten":{"scope":"node"}}}"#,
        r#"{"command_id":"op-1","principal":3,"expires_at_ms":1700000060000,"command":{"halt":{"scope":"node","extra":1}}}"#,
        r#"{"command_id":"op-1","principal":3,"expires_at_ms":1700000060000,"command":{"halt":{"scope":"everything"}}}"#,
        r#"{"command_id":"op-1","principal":3,"expires_at_ms":1700000060000,"command":{"release_hold":{"source":"nobody","scope":"node","reason":"startup"}}}"#,
        r#"{"command_id":"op-1","principal":3,"expires_at_ms":1700000060000,"command":{"release_hold":{"source":"risk","scope":"node","reason":"whim"}}}"#,
        r#"{"command_id":"op-1","principal":3,"expires_at_ms":1700000060000,"command":{"halt":{"scope":"node"}},"extra":1}"#,
        r#"{"command_id":"op-1","principal":3,"expires_at_ms":1700000060000,"command":{"release_hold":{"source":"risk","scope":"node","reason":{"finding":{"control":7,"number":null,"extra":1}}}}}"#,
        r#"{"command_id":"op-1","principal":3,"expires_at_ms":1700000060000,"command":{"release_hold":{"source":"risk","scope":"node","reason":{"breach":{"rule":4,"extra":1}}}}}"#,
        r#"{"command_id":"op-1","principal":3,"expires_at_ms":1700000060000,"command":{"reconcile":{"venue":"example-venue","account":"ACC-0001"}}}"#,
    ] {
        let json = golden("operator.command", data);
        assert!(
            matches!(
                Envelope::decode(json.as_bytes()),
                Err(DecodeError::InvalidData { .. })
            ),
            "{data}"
        );
    }
}

#[test]
fn a_fee_event_refuses_unknown_fields_and_a_number_for_its_amount() {
    let good = r#"{"venue":"example-venue","account":"ACC-0001","execution_id":"exec-1","fee_id":"fee-1","amount":"0.01","currency":"USD","charged_at_ns":5,"evidence_id":"rpt-1"}"#;
    assert!(Envelope::decode(golden("order.fee", good).as_bytes()).is_ok());
    let extra = good.replace(r#""amount""#, r#""rebate":"1","amount""#);
    let number = good.replace(r#""amount":"0.01""#, r#""amount":0.01"#);
    let v2 = golden("order.fee", good).replace(r#""version":1,"#, r#""version":2,"#);
    for json in [golden("order.fee", &extra), golden("order.fee", &number), v2] {
        assert!(Envelope::decode(json.as_bytes()).is_err(), "{json}");
    }
}
