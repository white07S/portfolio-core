//! The port against the fake connector. A [`Dispatch`] is made only by the runtime, so these
//! call the body of `send` with a record of their own.

use std::future::poll_fn;
use std::os::unix::fs::PermissionsExt as _;

use contracts::{ClientOrderId, CommandId, ExecutionPhase, RejectCode};
use ids::{InstrumentId, PhaseId, SessionId};
use money::{Price, Quantity};
use orders::{CancelOrder, ModifyOrder, PlaceOrder, Scope};
use rust_decimal::Decimal;
use tempfile::TempDir;

use super::*;
use crate::fake::{FakeConnector, Script};
use crate::settings::{AccessSetting, Auth};
use crate::settings::{BehaviourSetting, DuplicateSendSetting, RetrySettings};

const TOKEN: &str = "made-up-token";

fn settings(endpoint: &str, token_dir: &TempDir, access: AccessSetting) -> OrdersClientSettings {
    let path = token_dir.path().join("token");
    std::fs::write(&path, format!("{TOKEN}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    OrdersClientSettings {
        endpoint: endpoint.to_owned(),
        auth: Auth {
            token_file: path.to_str().unwrap().to_owned(),
        },
        send_timeout: 300,
        access,
        query_timeout: 2000,
        query_limit: node_runtime::DEFAULT_QUERY_LIMIT,
        query_endpoint: None,
        query_retry: RetrySettings::default(),
        left_out: Vec::new(),
        contracts: Vec::new(),
        behaviour: BehaviourSetting {
            duplicate_send: DuplicateSendSetting::Idempotent,
            absence_is_final: false,
        },
    }
}

/// Starts a client of a manifest whose `execution.venues` repeats its behaviour.
async fn connect(settings: &OrdersClientSettings) -> Result<OrdersClient, ConnectError> {
    let listed = ListedVenue {
        venue: "example-venue".to_owned(),
        behaviour: settings.behaviour,
    };
    OrdersClient::connect(settings, "example-venue", &[listed]).await
}

async fn pair(access: Access) -> (FakeConnector, OrdersClient, TempDir) {
    let connector = FakeConnector::start(access, TOKEN).await.unwrap();
    let dir = TempDir::new().unwrap();
    let setting = match access {
        Access::ReadOnly => AccessSetting::ReadOnly,
        Access::ReadWrite => AccessSetting::ReadWrite,
    };
    let client = connect(&settings(connector.endpoint(), &dir, setting))
        .await
        .unwrap();
    (connector, client, dir)
}

fn place(command_id: &str, quantity: i64) -> Command {
    Command::Place(PlaceOrder::new(
        CommandId::new(command_id).unwrap(),
        ClientOrderId::new("ORD-1").unwrap(),
        Scope::new("example-venue", "ACC-0001").unwrap(),
        InstrumentId::new("ACME").unwrap(),
        OrderSide::Buy,
        Quantity::from_decimal(Decimal::new(quantity, 0)).unwrap(),
        Some(Price::from_decimal(Decimal::new(2550, 2)).unwrap()),
        PhaseId {
            session: SessionId::new(1),
            occurrence: 2,
            phase: ExecutionPhase::Continuous,
        },
        1_000_000,
    ))
}

async fn result(client: &mut OrdersClient) -> SendResult {
    poll_fn(|context| OrdersPort::<Command>::poll_result(client, context)).await
}

async fn send(client: &mut OrdersClient, command: &Command) -> Transport {
    client.start(RecordSeq::FIRST, command);
    let got = result(client).await;
    assert_eq!(got.record, RecordSeq::FIRST);
    got.transport
}

const SUCCESS: Transport = Transport::Called(CommandOutcome::Success);
const UNKNOWN: Transport = Transport::Called(CommandOutcome::Unknown);

#[tokio::test]
async fn place_modify_and_cancel_reach_the_connector_with_their_ids_and_exact_amounts() {
    let (connector, mut client, _dir) = pair(Access::ReadWrite).await;
    let placed = place("CMD-1", 10);
    let phase = PhaseId {
        session: SessionId::new(1),
        occurrence: 2,
        phase: ExecutionPhase::Continuous,
    };
    let order = ClientOrderId::new("ORD-1").unwrap();
    let eight = Quantity::from_decimal(Decimal::new(8, 0)).unwrap();
    let modify = ModifyOrder::new(
        CommandId::new("CMD-2").unwrap(),
        order,
        Some(eight),
        None,
        phase,
        5,
    );
    let cancel = CancelOrder::new(CommandId::new("CMD-3").unwrap(), order, 6);
    let commands = [placed, Command::Modify(modify.unwrap()), Command::Cancel(cancel)];
    for command in &commands {
        assert_eq!(send(&mut client, command).await, SUCCESS);
    }
    let expected: Vec<_> = commands.iter().map(request).collect();
    let accepted = connector.accepted().await;
    assert_eq!(accepted, expected);
    // What the connector acts on is what the command says, spelled out here rather than derived
    // by the client's own mapping.
    let placed = serde_json::to_value(&accepted[0]).unwrap();
    assert_eq!(placed["venue"], "example-venue");
    assert_eq!(placed["account"], "ACC-0001");
    assert_eq!(placed["instrument"], "ACME");
    assert_eq!(placed["quantity"], "10");
    assert_eq!(placed["limit_price"], "25.5");
}

#[tokio::test]
async fn a_resend_returns_the_first_answer_and_another_body_is_not_executed() {
    let (connector, mut client, _dir) = pair(Access::ReadWrite).await;
    let command = place("CMD-1", 10);
    connector.script(Script::Silent).await;
    assert_eq!(send(&mut client, &command).await, UNKNOWN);
    assert_eq!(connector.writes().await, 1, "a send is never repeated");

    assert_eq!(send(&mut client, &command).await, SUCCESS);
    assert_eq!(send(&mut client, &place("CMD-1", 11)).await, UNKNOWN);
    assert_eq!(connector.accepted().await, [request(&command)]);
}

#[tokio::test]
async fn a_refusal_is_definite_and_stays_the_commands_answer() {
    let (connector, mut client, _dir) = pair(Access::ReadWrite).await;
    connector.script(Script::Refuse(RejectCode::MarketClosed)).await;
    let refused = Transport::Called(CommandOutcome::Refused {
        code: RejectCode::MarketClosed,
    });
    let command = place("CMD-1", 10);
    assert_eq!(send(&mut client, &command).await, refused);
    assert_eq!(send(&mut client, &command).await, refused);
    assert!(connector.accepted().await.is_empty());
}

#[tokio::test]
async fn a_lost_or_unreadable_answer_is_unknown() {
    let (connector, mut client, _dir) = pair(Access::ReadWrite).await;
    let raw = |status, body: &str| Script::Raw {
        status,
        body: body.to_owned(),
    };
    let scripts = [
        Script::Hangup,
        raw(500, "no"),
        raw(200, "{}"),
        raw(200, &" ".repeat(MAX_ANSWER + 1)),
    ];
    for (number, script) in scripts.into_iter().enumerate() {
        connector.script(script.clone()).await;
        let command = place(&format!("CMD-{number}"), 10);
        assert_eq!(send(&mut client, &command).await, UNKNOWN, "{script:?}");
    }
    assert_eq!(connector.writes().await, 4);
}

#[tokio::test]
async fn a_refused_connection_is_not_sent() {
    let (connector, mut client, _dir) = pair(Access::ReadWrite).await;
    drop(connector);
    // The fake's listener closes when its task is next run.
    tokio::task::yield_now().await;
    let got = send(&mut client, &place("CMD-1", 10)).await;
    assert_eq!(got, Transport::NotSent(Code::VenueUnreachable));
}

#[tokio::test]
async fn a_read_only_client_sends_nothing() {
    let (connector, mut client, _dir) = pair(Access::ReadOnly).await;
    let got = send(&mut client, &place("CMD-1", 10)).await;
    assert_eq!(got, Transport::NotSent(Code::InvalidInput));
    assert_eq!(connector.writes().await, 0);
}

#[tokio::test]
async fn calls_in_flight_answer_under_their_own_records() {
    let (connector, mut client, _dir) = pair(Access::ReadWrite).await;
    connector.script(Script::Silent).await;
    let first = RecordSeq::FIRST;
    let second = RecordSeq::new(2).unwrap();
    client.start(first, &place("CMD-1", 10));
    // The silent script is taken before the second write arrives.
    while connector.writes().await == 0 {
        tokio::task::yield_now().await;
    }
    client.start(second, &place("CMD-2", 10));
    let answers = [result(&mut client).await, result(&mut client).await];
    let expected = [(second, SUCCESS), (first, UNKNOWN)];
    let expected = expected.map(|(record, transport)| SendResult { record, transport });
    assert_eq!(answers, expected);
}

#[tokio::test]
async fn a_waiting_poll_is_woken_by_the_next_send() {
    let (_connector, mut client, _dir) = pair(Access::ReadWrite).await;
    let (woken, mut wakes) = tokio::sync::mpsc::unbounded_channel();
    let waker = Waker::from(std::sync::Arc::new(Signal(woken)));
    let mut context = Context::from_waker(&waker);
    assert!(OrdersPort::<Command>::poll_result(&mut client, &mut context).is_pending());
    client.start(RecordSeq::FIRST, &place("CMD-1", 10));
    assert_eq!(wakes.recv().await, Some(()));
}

struct Signal(tokio::sync::mpsc::UnboundedSender<()>);

impl std::task::Wake for Signal {
    fn wake(self: std::sync::Arc<Self>) {
        let _ = self.0.send(());
    }
}
