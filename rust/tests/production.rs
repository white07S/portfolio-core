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
#[allow(dead_code, reason = "shared with the node's tests; this run uses some of it")]
#[path = "../crates/node/tests/connector/mod.rs"]
mod connector;
#[path = "../crates/node-runtime/tests/harness/mod.rs"]
mod harness;

use std::time::Duration;

// The chain's shared test files name `common` and `data` at the crate root.
use chain::common::{self, account, instrument};
use chain::{Setup, data};
use connector::Connector;
use connector_client::fake::FakeConnector;
use connector_client::order_event_input;
use connector_client::{ListedVenue, OrdersClient, OrdersClientSettings};
use connector_wire::execution::Side;
use connector_wire::orders::CommandRequest;
use contracts::{ClientOrderId, EventId, Subject};
use controls_engine::{Reason as HoldReason, TradingState};
use harness::{BUY_NOW, Process, commands, filled};
use node::{
    Code, CommandData, Fact, Input, OperatorCommand, OperatorRefusal, OutputData, PrincipalTag, RequiredRole,
    Scope, SourceTag, VenueFact,
};
use node_runtime::Dispatched;
use operator_http::{Endpoint, Publish, PublishError, operator_input};
use orders::{OrderEvent, Status};
use portfolio_engine::ReportResult;
use rust_decimal::Decimal;
use serde_json::json;
use venue_access::Access;

const TOKEN: &str = "made-up-token";

/// An active node whose orders go to `connector` through the shipped client.
async fn active(connector: &FakeConnector) -> (Process<OrdersClient>, OrdersClientSettings) {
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
        "contracts": [{"instrument": "ACME", "conid": 1001}],
        "left_out": [{"book": {"venue": "V1", "account": "A1"}, "conid": 2002, "currency": "USD", "quantity": "5"}],
    }))
    .unwrap();
    let venues: Vec<ListedVenue> =
        serde_json::from_value(json!([{"venue": "V1", "behaviour": behaviour}])).unwrap();
    let client = OrdersClient::connect(&settings, "V1", &venues).await.unwrap();
    let setup = Setup {
        left_out: Some(settings.left_out_by_book().unwrap()[&account()][0]),
        ..Setup::default()
    };
    let mut process = Process::with_port(setup, client);
    process.activate();
    (process, settings)
}

/// Proposes order "a", which passes risk and controls and is committed. Its command.
fn committed_place(process: &mut Process<OrdersClient>) -> CommandData {
    let released = process.quote(200, BUY_NOW);
    assert_eq!(commands(&released), 1);
    let command = released.into_iter().find_map(|output| match output {
        OutputData::Command(command) => Some(command),
        OutputData::Fact(_)
        | OutputData::Notice(_)
        | OutputData::StrategyRecord(_)
        | OutputData::HoldRequest(_) => None,
    });
    command.unwrap()
}

#[tokio::test]
async fn an_order_is_sent_by_the_orders_client_acknowledged_filled_and_booked() {
    let connector = FakeConnector::start(Access::ReadWrite, TOKEN).await.unwrap();
    let (mut process, settings) = active(&connector).await;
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
    // The connector receives instrument ids. Routing the place to an unmapped
    // id or mapping the accepted instrument to the left-out contract must fail.
    let contract = settings
        .contracts
        .iter()
        .find(|row| row.instrument == *sent_instrument)
        .expect("mapped place");
    assert_ne!(contract.conid, settings.left_out[0].conid);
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
    let (mut process, _) = active(&connector).await;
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
                principal,
                refusal: OperatorRefusal::MissingRole(missing),
                ..
            }) => Some((*principal, *missing)),
            OutputData::Command(_)
            | OutputData::Fact(_)
            | OutputData::Notice(_)
            | OutputData::StrategyRecord(_)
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
    let endpoint = Endpoint::new(&settings, Recorded(to), AtMs(100)).unwrap();

    let mut nonce = 0;
    let mut release =
        async |process: &mut Process, credential: &str, key: &ring::signature::Ed25519KeyPair, at| {
            nonce += 1;
            let body = json!({
                "version": 1,
                "command_id": format!("release-{nonce}"),
                "nonce": format!("nonce-{nonce:016}"),
                "signed_at_ms": 99,
                "expires_at_ms": 100 + 30_000,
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

/// A clock that stands at `.0` milliseconds.
struct AtMs(i64);

impl clock::Clock for AtMs {
    fn now(&self) -> clock::Timestamp {
        clock::Timestamp::from_unix_millis(self.0)
    }
}

#[tokio::test]
async fn a_release_delivered_after_its_expiry_through_the_endpoint_releases_nothing() {
    const OPERATORS: SourceTag = SourceTag::new(8);
    let directory = tempfile::tempdir().unwrap();
    let (releaser, releaser_file) = operator_keys(directory.path(), 1, "releaser");
    let settings: operator_http::Settings = serde_json::from_value(json!({
        "listen": "127.0.0.1:0",
        "principals": [
            {"name": "releaser", "key_file": releaser_file, "principal_tag": 1, "scopes": [{"scope": "node"}]},
        ],
        "publisher": "operators",
        "subject": "facts.operators",
        "broker": {"urls": ["nats://127.0.0.1:4222"]},
    }))
    .unwrap();
    let (to, mut recorded) = tokio::sync::mpsc::unbounded_channel();
    let endpoint = Endpoint::new(&settings, Recorded(to), AtMs(100)).unwrap();
    // The request is good when the endpoint reads it; the broker delivers it later.
    let mut deliver = async |process: &mut Process, id: &str, expires_at_ms: i64, at| {
        let body = json!({
            "version": 1,
            "command_id": id,
            "nonce": format!("nonce-{id:_<16}"),
            "signed_at_ms": 99,
            "expires_at_ms": expires_at_ms,
            "command": {"release_hold": {"source": "kernel", "scope": "node", "reason": "startup"}},
        })
        .to_string()
        .into_bytes();
        endpoint
            .submit("releaser", releaser.sign(&body).as_ref(), &body)
            .await
            .unwrap();
        let envelope = contracts::Envelope::decode(&recorded.try_recv().unwrap()).unwrap();
        process.step(at, operator_input(OPERATORS, OPERATORS, &envelope).unwrap())
    };

    let mut process = <Process>::new(Setup::default());
    process.drain();
    let session = VenueFact::SessionStatus {
        venue: ids::VenueId::new("V1").unwrap(),
        connected: true,
    };
    process.step(100, Input::Venue(session));
    process.quote(100, "10");
    process.report(account(), "report-1", 110);
    process.report(orders::Scope::new("V1", "A2").unwrap(), "report-2", 111);

    // Everything else is in order: only the time has passed.
    let late = deliver(&mut process, "late-release", 112, 113).await;
    assert!(process.holds().contains(&HoldReason::Startup));
    assert!(late.iter().any(|output| matches!(
        output,
        OutputData::Fact(Fact::OperatorRefused {
            refusal: OperatorRefusal::Expired,
            ..
        })
    )));

    deliver(&mut process, "fresh-release", 130, 114).await;
    assert!(!process.holds().contains(&HoldReason::Startup));
    assert_eq!(process.trading(), TradingState::Active);
}

/// The program's instruments: ACME, which settles in USD.
fn program_instruments() -> instruments::InstrumentSet {
    let tick = Decimal::new(1, 2);
    let spec = instruments::InstrumentSpec::new(
        tick,
        Decimal::ONE,
        Decimal::ZERO,
        chain::usd(),
        instruments::PriceSign::Positive,
    )
    .unwrap();
    instruments::InstrumentSet::new(vec![instruments::Instrument {
        id: instrument("ACME"),
        spec,
        tick_table: instruments::TickTable::new(vec![(Decimal::ZERO, tick)]).unwrap(),
    }])
    .unwrap()
}

fn envelope(id: &str, event: contracts::Event) -> contracts::Envelope {
    contracts::Envelope {
        id: EventId::new(id).unwrap(),
        occurred_at_ms: 1,
        source: contracts::Source::new("connector").unwrap(),
        subject: Subject::new("orders.A1").unwrap(),
        event,
    }
}

/// What the connector publishes for one fill of order `a`: one ACME bought at 10.
fn published_fill(execution: &str, at_ms: i64) -> Input {
    let event = contracts::Event::OrderFilled(contracts::OrderFilled {
        venue: account().venue(),
        account: account().account(),
        instrument: instrument("ACME"),
        side: contracts::OrderSide::Buy,
        currency: "USD".to_owned(),
        client_order_id: ClientOrderId::new("a").unwrap(),
        execution_id: contracts::ExecutionId::new(execution).unwrap(),
        quantity: "1".to_owned(),
        price: "10".to_owned(),
        executed_at_ns: at_ms * 1_000_000,
    });
    translated(envelope(&format!("fill-{execution}"), event))
}

/// What the connector publishes for one commission report.
fn published_fee(fee: &str, execution: &str, amount: &str, at_ms: i64) -> Input {
    published_fee_with(fee, execution, amount, "USD", at_ms, &format!("report-of-{fee}"))
}

fn published_fee_with(
    fee: &str,
    execution: &str,
    amount: &str,
    currency: &str,
    at_ms: i64,
    evidence: &str,
) -> Input {
    let event = contracts::Event::OrderFee(contracts::OrderFee {
        venue: account().venue(),
        account: account().account(),
        execution_id: contracts::ExecutionId::new(execution).unwrap(),
        fee_id: ids::FeeId::new(fee).unwrap(),
        amount: amount.to_owned(),
        currency: currency.to_owned(),
        charged_at_ns: at_ms * 1_000_000,
        evidence_id: ids::EvidenceId::new(evidence).unwrap(),
    });
    translated(envelope(&format!("fee-{fee}"), event))
}

/// The input of an event as the node receives it: from the envelope's bytes, decoded.
fn translated(envelope: contracts::Envelope) -> Input {
    let bytes = envelope.encode().unwrap();
    let decoded = contracts::Envelope::decode(bytes.as_bytes()).unwrap();
    // The publisher of the deliveries is the source the book binds for fees.
    order_event_input(
        harness::FEED,
        &[account()],
        harness::FEED,
        &decoded,
        &program_instruments(),
        &[money::Currency::new("EUR", 2).unwrap()],
    )
    .unwrap()
}

/// The codes of the accounting inputs the book refused in `outputs`.
fn booking_refusals(outputs: &[OutputData<CommandData>]) -> Vec<Code> {
    outputs
        .iter()
        .filter_map(|output| match output {
            OutputData::Fact(Fact::AccountingRefused(refused)) => Some(node::accounting_code(refused.reason)),
            OutputData::Fact(_)
            | OutputData::Command(_)
            | OutputData::Notice(_)
            | OutputData::StrategyRecord(_)
            | OutputData::HoldRequest(_) => None,
        })
        .collect()
}

/// The account's cash, its applied fees and its waiting fees.
fn books(process: &Process) -> [Decimal; 3] {
    process.runner.node().read(|state| {
        let views = state.get().views();
        let books = views.portfolio.get();
        let book = books.book(&account()).unwrap();
        [
            book.cash().iter().map(|cash| cash.amount()).sum(),
            book.applied_fees().iter().map(|fees| fees.amount()).sum(),
            book.waiting_amount(chain::usd()).unwrap().amount(),
        ]
    })
}

/// An active node with order `a` working.
fn buying() -> Process {
    let mut process = Process::active();
    assert_eq!(commands(&process.quote(200, BUY_NOW)), 1);
    process
}

#[test]
fn a_fill_and_its_fee_published_as_events_leave_the_book_with_the_fills_value_less_the_fee() {
    let mut process = buying();
    process.step(201, published_fill("exec-1", 201));
    assert_eq!(
        books(&process),
        [Decimal::from(990), Decimal::ZERO, Decimal::ZERO]
    );
    process.step(202, published_fee("fee-1", "exec-1", "0.2500", 202));
    // Exact, not rounded to the cent.
    process.step(203, published_fee("fee-2", "exec-1", "0.000125", 203));
    let booked = Decimal::new(989_749_875, 6);
    assert_eq!(books(&process)[0], booked);
    assert_eq!(books(&process)[1], Decimal::new(250_125, 6));
}

#[test]
fn a_fee_published_before_its_fill_waits_and_is_applied_when_the_fill_comes() {
    let mut process = buying();
    process.step(201, published_fee("fee-1", "exec-1", "0.25", 201));
    assert_eq!(
        books(&process),
        [Decimal::from(1_000), Decimal::ZERO, Decimal::new(25, 2)]
    );
    process.step(202, published_fill("exec-1", 202));
    assert_eq!(
        books(&process),
        [Decimal::new(98_975, 2), Decimal::new(25, 2), Decimal::ZERO]
    );
}

#[test]
fn the_same_fee_published_twice_is_applied_once() {
    let mut process = buying();
    process.step(201, published_fill("exec-1", 201));
    process.step(202, published_fee("fee-1", "exec-1", "0.25", 202));
    process.step(203, published_fee("fee-1", "exec-1", "0.25", 202));
    assert_eq!(
        books(&process),
        [Decimal::new(98_975, 2), Decimal::new(25, 2), Decimal::ZERO]
    );
}

#[test]
fn a_fee_in_the_books_cash_that_no_instrument_settles_in_is_applied() {
    let setup = Setup {
        euro_cash: true,
        ..Setup::default()
    };
    let mut process = Process::activated(setup);
    assert_eq!(commands(&process.quote(200, BUY_NOW)), 1);
    process.step(201, published_fill("exec-1", 201));
    let outputs = process.step(
        202,
        published_fee_with("fee-1", "exec-1", "1.50", "EUR", 202, "report-1"),
    );
    assert_eq!(booking_refusals(&outputs), []);
    process.runner.node().read(|state| {
        let views = state.get().views();
        let book = views.portfolio.get().book(&account()).unwrap();
        let eur: Vec<_> = book
            .cash()
            .iter()
            .filter(|cash| cash.currency().code() == "EUR")
            .map(|cash| cash.amount())
            .collect();
        assert_eq!(eur, [Decimal::new(49_850, 2)]);
        assert_eq!(book.fee_count(), 1);
    });
}

#[test]
fn a_fee_dated_after_its_turn_is_refused_as_not_effective_and_not_retried() {
    let mut process = buying();
    process.step(201, published_fill("exec-1", 201));
    let before = books(&process);
    let outputs = process.step(202, published_fee("fee-1", "exec-1", "0.25", 500));
    assert_eq!(booking_refusals(&outputs), [Code::AccountingNotEffective]);
    // Nothing holds it: the commission is missing from the book, also when the clock passes it.
    assert_eq!(books(&process), before);
    process.step(600, published_fill("exec-2", 600));
    assert_eq!(books(&process)[1], Decimal::ZERO);
}

#[test]
fn the_same_fee_id_under_another_time_or_evidence_is_a_conflict() {
    let mut process = buying();
    process.step(201, published_fill("exec-1", 201));
    process.step(202, published_fee("fee-1", "exec-1", "0.25", 202));
    let applied = books(&process);
    let outputs = process.step(203, published_fee("fee-1", "exec-1", "0.25", 203));
    assert_eq!(booking_refusals(&outputs), [Code::AccountingConflict]);
    let outputs = process.step(
        204,
        published_fee_with("fee-1", "exec-1", "0.25", "USD", 202, "another-report"),
    );
    assert_eq!(booking_refusals(&outputs), [Code::AccountingConflict]);
    assert_eq!(books(&process), applied);
}

#[test]
fn a_fee_written_with_trailing_zeros_replays_as_the_turn_applied_it() {
    let mut process = buying();
    process.step(201, published_fill("exec-1", 201));
    process.step(202, published_fee("fee-1", "exec-1", "0.2500", 202));
    process.runner.node().read(|state| {
        let views = state.get().views();
        let book = views.portfolio.get().book(&account()).unwrap();
        let [applied] = book.applied_fees() else {
            panic!("one currency of fees: {:?}", book.applied_fees())
        };
        assert_eq!(applied.amount().scale(), 2);
    });
}

/// The node's report of its first account, asked for and answered by the shipped query client
/// reading `connector`: the result of the book report the turns put out.
fn reported(process: &mut Process, connector: &Connector) -> Vec<ReportResult> {
    let asked = Process::operator(OperatorCommand::Reconcile { scope: account() }, "report-fee");
    let outputs = process.step(300, asked);
    let query = outputs
        .iter()
        .find_map(|output| match output {
            OutputData::Fact(Fact::VenueQuery(query)) => Some(*query),
            OutputData::Fact(_)
            | OutputData::Command(_)
            | OutputData::Notice(_)
            | OutputData::StrategyRecord(_)
            | OutputData::HoldRequest(_) => None,
        })
        .expect("the node asks the venue");
    let mut results = Vec::new();
    for fact in connector.answer(query, clock::Timestamp::from_unix_nanos(300 * 1_000_000)) {
        for output in process.step(300, Input::Venue(fact)) {
            if let OutputData::Fact(Fact::BookReport(summary)) = output {
                results.push(summary.result);
            }
        }
    }
    results
}

#[test]
fn a_report_of_the_connector_whose_ledger_holds_the_cash_after_the_fee_agrees() {
    let connector = Connector::start();
    connector.ledger("A1", &[("USD", "989.75")]);
    connector.position("A1", 1);
    connector.execution("A1", "a", "exec-1", 1, "1970-01-01T00:00:00.201Z");

    let mut process = buying();
    process.step(201, published_fill("exec-1", 201));
    process.step(202, published_fee("fee-1", "exec-1", "0.25", 202));
    assert_eq!(reported(&mut process, &connector), [ReportResult::Agreed]);

    // Without the fee the same report differs: the book's cash was above the account's.
    let mut without = buying();
    without.step(201, published_fill("exec-1", 201));
    assert_eq!(reported(&mut without, &connector), [ReportResult::Differs]);
}
