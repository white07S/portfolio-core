//! The production chain and its dispatch guard in front of the shipped orders client, driven by
//! the commit runner over a journal in memory, against a fake connector. It needs no services.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::result_large_err,
    reason = "tests fail by panicking and use small invented numbers"
)]

#[path = "../crates/node/tests/chain/mod.rs"]
mod chain;
#[path = "../crates/node-runtime/tests/harness/mod.rs"]
mod harness;

use std::time::Duration;

// The chain's shared test files name `common` and `data` at the crate root.
use chain::common::{self, account, instrument};
use chain::{Setup, data};
use connector_client::fake::FakeConnector;
use connector_client::{ListedVenue, OrdersClient, OrdersClientSettings};
use connector_wire::execution::Side;
use connector_wire::orders::CommandRequest;
use contracts::{ClientOrderId, EventId, Subject};
use controls_engine::{Reason as HoldReason, TradingState};
use harness::{BUY_NOW, Process, commands, filled};
use node::{
    Code, CommandData, Fact, Input, OperatorCommand, OutputData, PrincipalTag, RequiredRole, Scope,
    SourceTag, VenueFact,
};
use node_runtime::Dispatched;
use operator_http::{Endpoint, Publish, PublishError, operator_input};
use orders::{OrderEvent, Status};
use rust_decimal::Decimal;
use serde_json::json;
use venue_access::Access;

const TOKEN: &str = "made-up-token";

/// An active node whose orders go to `connector` through the shipped client.
async fn active(connector: &FakeConnector) -> Process<OrdersClient> {
    let files = tempfile::tempdir().unwrap();
    let token = files.path().join("connector.token");
    std::fs::write(&token, TOKEN).unwrap();
    std::fs::set_permissions(&token, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let behaviour = json!({"duplicate_send": "idempotent"});
    let settings: OrdersClientSettings = serde_json::from_value(json!({
        "endpoint": connector.endpoint(),
        "auth": {"token_file": token},
        "send_timeout": 5000,
        "access": "read_write",
        "query_timeout": 5000,
        "behaviour": behaviour,
    }))
    .unwrap();
    let venues: Vec<ListedVenue> =
        serde_json::from_value(json!([{"venue": "V1", "behaviour": behaviour}])).unwrap();
    let client = OrdersClient::connect(&settings, "V1", &venues).await.unwrap();
    let mut process = Process::with_port(Setup::default(), client);
    process.activate();
    process
}

/// Proposes order "a", which passes risk and controls and is committed. Its command.
fn committed_place(process: &mut Process<OrdersClient>) -> CommandData {
    let released = process.quote(200, BUY_NOW);
    assert_eq!(commands(&released), 1);
    let command = released.into_iter().find_map(|output| match output {
        OutputData::Command(command) => Some(command),
        OutputData::Fact(_) | OutputData::Notice(_) | OutputData::HoldRequest(_) => None,
    });
    command.unwrap()
}

#[tokio::test]
async fn an_order_is_sent_by_the_orders_client_acknowledged_filled_and_booked() {
    let connector = FakeConnector::start(Access::ReadWrite, TOKEN).await.unwrap();
    let mut process = active(&connector).await;
    let command = committed_place(&mut process);
    let CommandData::Place {
        command_id,
        client_order_id,
        ..
    } = command
    else {
        panic!("a place: {command:?}")
    };
    assert!(matches!(process.dispatch(), Dispatched::Sent { .. }));

    // The client's result comes back from its own task and is a turn of its own.
    let answered = async {
        loop {
            if let Some(outputs) = process.turn() {
                return outputs;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), answered)
        .await
        .expect("the connector's answer");
    process.drain();

    let accepted = connector.accepted().await;
    let [
        CommandRequest::Place {
            command_id: sent_command,
            client_order_id: sent_order,
            venue,
            account: sent_account,
            instrument: sent_instrument,
            side,
            quantity,
            limit_price,
            ..
        },
    ] = accepted.as_slice()
    else {
        panic!("one place: {accepted:?}")
    };
    assert_eq!((*sent_command, *sent_order), (command_id, client_order_id));
    assert_eq!((*venue, *sent_account), (account().venue(), account().account()));
    assert_eq!(*sent_instrument, instrument("ACME"));
    assert_eq!(*side, Side::Buy);
    assert_eq!((*quantity, *limit_price), (Decimal::ONE, Some(Decimal::TEN)));

    let acknowledged = VenueFact::Order {
        scope: account(),
        client_order_id,
        event: OrderEvent::Acknowledged,
    };
    process.step(201, Input::Venue(acknowledged));
    assert_eq!(process.status("a"), Some(Status::Working));
    process.step(202, filled("a", "exec-1", 202));
    assert_eq!(process.status("a"), Some(Status::Filled));

    process.runner.node().read(|state| {
        let views = state.get().views();
        let book = views.portfolio.get().book(&account()).unwrap();
        let held = book.position(&instrument("ACME")).unwrap();
        assert_eq!(held.quantity(), Decimal::ONE);
        // Opening cash of 1000, less one bought at 10.
        let cash: Vec<_> = book.cash().iter().map(|balance| balance.amount()).collect();
        assert_eq!(cash, [Decimal::from(990)]);
    });
    assert_eq!(process.dispatch(), Dispatched::Idle);
    assert_eq!(connector.writes().await, 1);
}

#[tokio::test]
async fn a_place_held_between_its_clearance_and_its_release_never_reaches_the_connector() {
    let connector = FakeConnector::start(Access::ReadWrite, TOKEN).await.unwrap();
    let mut process = active(&connector).await;
    committed_place(&mut process);

    let halt = OperatorCommand::Halt { scope: Scope::Node };
    assert_eq!(commands(&process.step(201, Process::operator(halt, "halt-1"))), 0);
    let held = process.dispatch();
    assert!(
        matches!(
            held,
            Dispatched::Held {
                code: Code::TradingHalted,
                ..
            }
        ),
        "{held:?}"
    );
    process.drain();

    let order = ClientOrderId::new("a").unwrap();
    assert_eq!(process.status(order.as_str()), Some(Status::NeverSent));
    assert_eq!(process.reservations(), 0);
    assert_eq!(process.dispatch(), Dispatched::Idle);
    assert_eq!(connector.writes().await, 0);
}

// The operator endpoint's commands, signed and read back into the node's input, in the production
// chain. The chain's principals: tag 1 holds the release role at the node, tag 3 has none.
struct Recorded(tokio::sync::mpsc::UnboundedSender<Vec<u8>>);

impl Publish for Recorded {
    async fn publish(&self, _: &Subject, _: &EventId, payload: Vec<u8>) -> Result<(), PublishError> {
        self.0.send(payload).unwrap();
        Ok(())
    }
}

struct Fixed;

impl clock::Clock for Fixed {
    fn now(&self) -> clock::Timestamp {
        clock::Timestamp::from_unix_nanos(1_700_000_000_000 * 1_000_000)
    }
}

fn operator_keys(
    directory: &std::path::Path,
    seed: u8,
    name: &str,
) -> (ring::signature::Ed25519KeyPair, String) {
    use base64::Engine as _;
    use ring::signature::KeyPair as _;
    let pair = ring::signature::Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap();
    let path = directory.join(name);
    std::fs::write(
        &path,
        base64::engine::general_purpose::STANDARD.encode(pair.public_key()),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    (pair, path.to_str().unwrap().to_owned())
}

/// The commands a turn recorded as refused, with the role each lacked.
fn refusals(outputs: &[OutputData<CommandData>]) -> Vec<(PrincipalTag, RequiredRole)> {
    outputs
        .iter()
        .filter_map(|output| match output {
            OutputData::Fact(Fact::OperatorRefused {
                principal, missing, ..
            }) => Some((*principal, *missing)),
            OutputData::Command(_)
            | OutputData::Fact(_)
            | OutputData::Notice(_)
            | OutputData::HoldRequest(_) => None,
        })
        .collect()
}

#[tokio::test]
async fn a_start_up_hold_is_released_through_the_endpoint_only_by_a_principal_with_the_role() {
    const OPERATORS: SourceTag = SourceTag::new(8);
    let directory = tempfile::tempdir().unwrap();
    let (releaser, releaser_file) = operator_keys(directory.path(), 1, "releaser");
    let (approver, approver_file) = operator_keys(directory.path(), 2, "approver");
    let settings: operator_http::Settings = serde_json::from_value(json!({
        "listen": "127.0.0.1:0",
        "principals": [
            {"name": "releaser", "key_file": releaser_file, "principal_tag": 1, "scopes": [{"scope": "node"}]},
            {"name": "approver", "key_file": approver_file, "principal_tag": 3, "scopes": [{"scope": "node"}]},
        ],
        "publisher": "operators",
        "subject": "facts.operators",
        "broker": {"urls": ["nats://127.0.0.1:4222"]},
    }))
    .unwrap();
    let (to, mut recorded) = tokio::sync::mpsc::unbounded_channel();
    let endpoint = Endpoint::new(&settings, Recorded(to), Fixed).unwrap();

    let mut nonce = 0;
    let mut release =
        async |process: &mut Process, credential: &str, key: &ring::signature::Ed25519KeyPair, at| {
            nonce += 1;
            let body = json!({
                "version": 1,
                "command_id": format!("release-{nonce}"),
                "nonce": format!("nonce-{nonce:016}"),
                "signed_at_ms": 1_700_000_000_000_i64 - 1_000,
                "expires_at_ms": 1_700_000_000_000_i64 + 30_000,
                "command": {"release_hold": {"source": "kernel", "scope": "node", "reason": "startup"}},
            })
            .to_string()
            .into_bytes();
            endpoint
                .submit(credential, key.sign(&body).as_ref(), &body)
                .await
                .unwrap();
            let payload = recorded.try_recv().unwrap();
            let envelope = contracts::Envelope::decode(&payload).unwrap();
            let input = operator_input(OPERATORS, OPERATORS, &envelope).unwrap();
            process.step(at, input)
        };

    let mut process = <Process>::new(Setup::default());
    process.drain();
    let session = VenueFact::SessionStatus {
        venue: ids::VenueId::new("V1").unwrap(),
        connected: true,
    };
    process.step(100, Input::Venue(session));
    process.quote(100, "10");

    // Nothing has been reconciled: even the role does not lift the hold.
    let outputs = release(&mut process, "releaser", &releaser, 105).await;
    assert!(process.holds().contains(&HoldReason::Startup));
    assert_eq!(refusals(&outputs), []);

    process.report(account(), "report-1", 110);
    process.report(orders::Scope::new("V1", "A2").unwrap(), "report-2", 111);
    // Reconciled, but a principal without the role changes nothing.
    let outputs = release(&mut process, "approver", &approver, 112).await;
    assert!(process.holds().contains(&HoldReason::Startup));
    assert_ne!(process.trading(), TradingState::Active);
    // It is recorded as refused, for the missing role, under the principal the credential stands for.
    assert_eq!(refusals(&outputs), [(PrincipalTag(3), RequiredRole::ReleaseHold)]);

    let outputs = release(&mut process, "releaser", &releaser, 113).await;
    assert_eq!(refusals(&outputs), []);
    assert!(!process.holds().contains(&HoldReason::Startup));
    assert_eq!(process.trading(), TradingState::Active);
}
