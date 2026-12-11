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
use contracts::ClientOrderId;
use harness::{BUY_NOW, Process, commands, filled};
use node::{Code, CommandData, Input, OperatorCommand, OutputData, Scope, VenueFact};
use node_runtime::Dispatched;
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
