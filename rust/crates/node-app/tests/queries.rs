//! The venue queries of the full profile through the private driver: asked from committed
//! turns, answered by the simulated venue or over HTTP by a fake connector.

use connector_client::fake::{DataScript, FakeConnector};
use connector_client::{QueryConnectError, QueryLoad};
use connector_wire::execution::{
    AccountLedger, CurrencyLedger, Execution as WireExecution, Order as WireOrder, OrderPhase, Side,
};
use instruments::{InstrumentSpec, PriceSign};
use market_data::{Header, Quote};
use node::Query;
use sim_venue::{FeeSchedule, FeeTiming, SimOrders, SimVenue};
use tokio::task::JoinSet;
use venue_access::Access;

use super::*;
use crate::queries::{Queries, QueryFaultCode};

#[path = "recovery.rs"]
mod recovery;

const QUERIES: u16 = 12;
/// The node's clock once its order is committed.
const ASKED: i64 = NOW + 2_000_000_000;
const TOKEN: &str = "example";

/// The account's venue as the simulator, holding four of the order's ten if it received it.
fn simulated(received: Option<orders::Command>) -> SimOrders {
    let spec = InstrumentSpec::new(
        Decimal::new(1, 2),
        Decimal::ONE,
        Decimal::ZERO,
        Currency::new("USD", 2).unwrap(),
        PriceSign::Positive,
    )
    .unwrap();
    let fees = FeeSchedule::new(Decimal::ZERO, Decimal::ZERO, Decimal::ZERO, FeeTiming::WithFill).unwrap();
    let config = sim_venue::Config::new(
        orders::Scope::new("XNAS", "main").unwrap(),
        InstrumentId::new("ACME").unwrap(),
        spec,
        Decimal::ONE,
        fees,
    )
    .unwrap();
    let now = Timestamp::from_unix_nanos(ASKED);
    let mut venue = SimOrders::new(SimVenue::new(config), now);
    venue.set_session(Some(SessionId::new(1)));
    if let Some(command) = received {
        venue.submit(command).unwrap();
        let ask = (
            Price::from_decimal(Decimal::from(10)).unwrap(),
            Quantity::from_decimal(Decimal::from(4)).unwrap(),
        );
        let header = Header::new(InstrumentId::new("ACME").unwrap(), SourceTag::new(1), now, now);
        venue.on_quote(now, &Quote::new(header, None, Some(ask))).unwrap();
    }
    assert!(venue.broken().is_none());
    venue
}

/// Point the node's orders client at `connector`, before its stream is first opened.
fn connected(document: &mut Value, connector: &FakeConnector) {
    let client = &mut document["orders_client"];
    client["endpoint"] = json!(connector.endpoint());
    client["query_endpoint"] = json!(connector.endpoint());
    client["query_retry"] = json!({"max_attempts": 1, "min_backoff": 1, "max_backoff": 1});
}

fn final_absence(node: &mut Node) {
    node.document["orders_client"]["behaviour"]["absence_is_final"] = json!(true);
    node.document["execution"]["venues"][0]["behaviour"]["absence_is_final"] = json!(true);
}

/// The connector's client, started as the node starts it.
fn client(node: &Node, driver: &Full, at: Arc<Manual>, drains: &mut JoinSet<()>) -> Sources {
    let config = node.config();
    let bindings = config.queries().unwrap().unwrap();
    let queries = Queries::start(bindings, at, &driver.status, drains).unwrap();
    asking(queries)
}

fn asking(queries: Queries) -> Sources {
    Sources {
        queries: Some(queries),
        ..Sources::default()
    }
}

/// Commit the node's order and end the process before it is delivered: the next one learns
/// that its outcome is unknown and asks. Returns the command and the turns committed so far.
async fn unsettled(node: &Node) -> (orders::Command, usize) {
    let mut driver = node.trading().await;
    let turns = journal(node, &mut driver).await;
    let command = turns
        .iter()
        .flat_map(|turn| turn.outputs())
        .find_map(|output| match output.payload() {
            OutputData::Command(command) => Some(command.clone().into()),
            _ => None,
        })
        .expect("a committed command");
    driver.runner.into_journal().close().await.unwrap();
    (command, turns.len())
}

/// Run the node until `done` holds for what it has committed.
async fn until(
    node: &Node,
    driver: &mut Full,
    sources: &mut Sources,
    done: impl Fn(&[DurableTurn<CommandData>]) -> bool,
) -> Vec<DurableTurn<CommandData>> {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            run(driver, sources).await;
            let turns = journal(node, driver).await;
            if done(&turns) {
                return turns;
            }
            driver.wait(sources).await.unwrap();
        }
    })
    .await
    .expect("the node never committed it")
}

async fn shown(driver: &Full, expected: impl Fn(&crate::Status) -> bool) {
    let status = driver.status.subscribe();
    tokio::time::timeout(Duration::from_secs(20), async {
        while !expected(&status.borrow()) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the status never showed it: {:?}", *status.borrow()));
}

/// Drive the node until the status shows such a fault, which queues nothing for it.
async fn faulted(driver: &mut Full, sources: &mut Sources, code: QueryFaultCode) {
    let status = driver.status.subscribe();
    tokio::time::timeout(Duration::from_secs(20), async {
        while status.borrow().last_query_fault != Some(code) {
            if let Ok(waited) = tokio::time::timeout(Duration::from_millis(10), driver.wait(sources)).await {
                waited.unwrap();
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the status never showed it: {:?}", *status.borrow()));
    run(driver, sources).await;
}

fn reconcile(node: &Node, id: &str) {
    let command = OperatorCommand::Reconcile {
        scope: contracts::AccountScope {
            venue: VenueId::new("XNAS").unwrap(),
            account: AccountId::new("main").unwrap(),
        },
    };
    let event = Event::OperatorCommand(OperatorCommanded {
        command_id: CommandId::new(id).unwrap(),
        principal: 1,
        expires_at_ms: ASKED / 1_000_000 + 60_000,
        command,
    });
    node.publish("facts.operators", envelope(id, "operators", event));
}

/// The venue inputs that the queries gave.
fn answers(turns: &[DurableTurn<CommandData>]) -> Vec<&VenueFact> {
    external(turns)
        .into_iter()
        .filter_map(|(source, input)| match input {
            Input::Venue(fact) if source == QUERIES => Some(fact),
            _ => None,
        })
        .collect()
}

/// The reports that ended, in order.
fn ended(turns: &[DurableTurn<CommandData>]) -> Vec<CommandId> {
    answers(turns)
        .into_iter()
        .filter_map(|fact| match fact {
            VenueFact::ReconciliationEnd { request_id, .. } => Some(*request_id),
            _ => None,
        })
        .collect()
}

/// Every turn from `from` on: its source, its input and what came of it. The venue's own name
/// for the order is the one thing the two venues cannot share.
fn history(turns: &[DurableTurn<CommandData>], from: usize) -> Vec<String> {
    turns[from..]
        .iter()
        .map(|turn| {
            let outputs: Vec<_> = turn.outputs().iter().map(|output| output.payload()).collect();
            let input = &turn.input().payload().0;
            format!("{} {input:?} {outputs:?}", turn.input().source().get()).replace("sim-order-1", "1")
        })
        .collect()
}

/// The lookup of the unsettled order, then a report. `before` is what setting the order up
/// committed, with a report of its own.
async fn asked(
    node: &Node,
    mut driver: Full,
    sources: &mut Sources,
    before: usize,
) -> Vec<DurableTurn<CommandData>> {
    until(node, &mut driver, sources, |turns| {
        answers(&turns[before..])
            .iter()
            .any(|fact| matches!(fact, VenueFact::Execution(_) | VenueFact::CommandNotFound { .. }))
    })
    .await;
    reconcile(node, "report-2");
    let turns = until(node, &mut driver, sources, |turns| {
        !ended(&turns[before..]).is_empty()
    })
    .await;
    driver.runner.into_journal().close().await.unwrap();
    turns
}

/// What the simulator told the node, as a connector holds it.
async fn hold(connector: &FakeConnector, turns: &[DurableTurn<CommandData>]) {
    for fact in answers(turns) {
        let VenueFact::ReconciliationRow { row, .. } = fact else {
            continue;
        };
        match row {
            ReconciliationRow::Order {
                client_order_id,
                quantity,
                filled,
                phase,
                ..
            } => {
                let order = WireOrder {
                    client_order_id: client_order_id.as_str().into(),
                    broker_order_id: 1,
                    perm_id: 1,
                    account: "main".into(),
                    conid: 1001,
                    symbol: "ACME".into(),
                    side: Some(Side::Buy),
                    quantity: quantity.to_decimal(),
                    order_type: "LMT".into(),
                    limit_price: Some(Decimal::from(10)),
                    status: "Submitted".into(),
                    filled: Some(filled.to_decimal()),
                    remaining: None,
                    average_fill_price: None,
                    phase: Some(OrderPhase {
                        phase: phase.phase,
                        session: phase.session.get(),
                        occurrence: phase.occurrence,
                    }),
                };
                connector.order(order).await;
            }
            ReconciliationRow::Execution(execution) => {
                let fill = &execution.fill;
                let at = jiff::Timestamp::from_nanosecond(fill.executed_at.unix_nanos().into()).unwrap();
                let execution = WireExecution {
                    execution_id: fill.execution_id.as_str().into(),
                    client_order_id: execution.client_order_id.as_str().into(),
                    broker_order_id: 1,
                    perm_id: 1,
                    account: "main".into(),
                    conid: 1001,
                    symbol: "ACME".into(),
                    side: Some(Side::Buy),
                    shares: fill.quantity.to_decimal(),
                    price: fill.price.to_decimal(),
                    exchange: "XNAS".into(),
                    time: "made up".into(),
                    commission: None,
                    commission_currency: None,
                    instrument: Some(execution.instrument),
                    executed_at: Some(at),
                };
                connector.execution(execution).await;
            }
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn the_simulated_venue_and_a_connector_give_the_same_journal() {
    for received in [true, false] {
        let mut simulator = Node::new().await;
        final_absence(&mut simulator);
        let (command, before) = unsettled(&simulator).await;
        let venue = simulated(received.then_some(command));
        let mut sources = asking(Queries::new(venue, SourceTag::new(QUERIES)));
        let driver = simulator.start().await;
        let expected = asked(&simulator, driver, &mut sources, before).await;
        // A lookup and a report of several parts, or an absence and an empty report.
        assert_eq!(answers(&expected[before..]).len(), if received { 5 } else { 2 });

        let connector = FakeConnector::start(Access::ReadOnly, TOKEN).await.unwrap();
        // The simulator tells no holdings.
        for path in ["/v1/positions", "/v1/account"] {
            let refused = DataScript::Raw {
                status: 400,
                body: String::new(),
            };
            connector.path_script(path, refused).await;
        }
        if received {
            hold(&connector, &expected[before..]).await;
        }
        let mut node = Node::new().await;
        final_absence(&mut node);
        connected(&mut node.document, &connector);
        let (_, same) = unsettled(&node).await;
        assert_eq!(same, before);
        let driver = node.start().await;
        let mut drains = JoinSet::new();
        let mut sources = client(&node, &driver, node.clock.clone(), &mut drains);
        let turns = asked(&node, driver, &mut sources, before).await;
        assert_eq!(history(&turns, before), history(&expected, before), "{received}");

        simulator.db.close().await;
        node.db.close().await;
    }
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn questions_beyond_the_limit_wait_and_every_one_is_asked() {
    let connector = FakeConnector::start(Access::ReadOnly, TOKEN).await.unwrap();
    let mut node = Node::new().await;
    connected(&mut node.document, &connector);
    node.document["orders_client"]["query_limit"] = json!(1);
    node.document["orders_client"]["query_timeout"] = json!(2_000);
    connector.path_script("/v1/open-orders", DataScript::Silent).await;
    connector
        .account_ledger(AccountLedger {
            account: "main".into(),
            base_currency: "USD".into(),
            currencies: vec![CurrencyLedger {
                currency: "USD".into(),
                cash: Decimal::from(10_000),
                exchange_rate: Decimal::ONE,
            }],
        })
        .await;
    let mut driver = node.start().await;
    let mut drains = JoinSet::new();
    let mut sources = client(&node, &driver, node.clock.clone(), &mut drains);
    for id in ["report-1", "report-2", "report-3", "report-4"] {
        reconcile(&node, id);
    }
    run(&mut driver, &mut sources).await;
    // Halted since its start, and it asks.
    assert!(holds(&driver, Reason::Startup));
    shown(&driver, |s| {
        s.query_load.waiting == 3 && s.query_load.limit_reached == 1
    })
    .await;

    // The first is never answered, and the node waits with nothing else to do.
    let turns = until(&node, &mut driver, &mut sources, |turns| ended(turns).len() == 3).await;
    assert_eq!(
        ended(&turns).iter().map(CommandId::as_str).collect::<Vec<_>>(),
        ["report-2", "report-3", "report-4"]
    );
    let questions = turns
        .iter()
        .flat_map(|turn| turn.outputs())
        .filter(|output| {
            matches!(
                output.payload(),
                OutputData::Fact(Fact::VenueQuery(Query::Report { .. }))
            )
        })
        .count();
    assert_eq!(questions, 4);
    let reads = connector.reads().await;
    assert_eq!(reads.iter().filter(|read| *read == "/v1/open-orders").count(), 4);
    shown(&driver, |s| {
        s.query_load.waiting == 0 && s.last_query_fault == Some(QueryFaultCode::Unavailable)
    })
    .await;
    driver.runner.into_journal().close().await.unwrap();
    node.db.close().await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn a_left_out_part_and_a_failed_lookup_establish_no_agreement() {
    let connector = FakeConnector::start(Access::ReadOnly, TOKEN).await.unwrap();
    let mut node = Node::new().await;
    final_absence(&mut node);
    connected(&mut node.document, &connector);
    let (_, before) = unsettled(&node).await;
    let failed = DataScript::Raw {
        status: 500,
        body: String::new(),
    };
    connector
        .path_script("/v1/orders/by-client-id/order-1", failed)
        .await;
    let mut driver = node.start().await;
    let mut drains = JoinSet::new();
    let mut sources = client(&node, &driver, node.clock.clone(), &mut drains);
    run(&mut driver, &mut sources).await;
    faulted(&mut driver, &mut sources, QueryFaultCode::Unavailable).await;
    assert!(answers(&journal(&node, &mut driver).await[before..]).is_empty());
    assert_eq!(order_status(&driver), Some(orders::Status::PendingNew));

    // An open order whose phase the connector does not know cannot be told as a row.
    let order = WireOrder {
        client_order_id: "order-1".into(),
        broker_order_id: 1,
        perm_id: 1,
        account: "main".into(),
        conid: 1001,
        symbol: "ACME".into(),
        side: Some(Side::Buy),
        quantity: Decimal::from(10),
        order_type: "LMT".into(),
        limit_price: Some(Decimal::from(10)),
        status: "Submitted".into(),
        filled: Some(Decimal::ZERO),
        remaining: Some(Decimal::from(10)),
        average_fill_price: None,
        phase: None,
    };
    connector.order(order).await;
    reconcile(&node, "report-2");
    let turns = until(&node, &mut driver, &mut sources, |turns| {
        !ended(&turns[before..]).is_empty()
    })
    .await;
    let complete = answers(&turns[before..])
        .into_iter()
        .find_map(|fact| match fact {
            VenueFact::ReconciliationEnd { complete, .. } => Some(*complete),
            _ => None,
        })
        .unwrap();
    assert!(!complete.orders && complete.executions);
    let scope = orders::Scope::new("XNAS", "main").unwrap();
    let agreement = driver.runner.node().read(|state| {
        let execution = state.get().views().execution;
        execution.get().report_agreement(&scope)
    });
    assert_eq!(agreement, None);
    assert_eq!(order_status(&driver), Some(orders::Status::PendingNew));
    shown(&driver, |s| s.last_query_fault == Some(QueryFaultCode::LeftOut)).await;
    driver.runner.into_journal().close().await.unwrap();
    node.db.close().await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn an_absence_settles_only_when_final_and_seen_after_the_unknown_outcome() {
    // Whether the venue's absence is final, when the client's clock says it looked, whether the
    // node is told, and where the order stands.
    let cases = [
        (false, ASKED, false, orders::Status::PendingNew),
        (true, ASKED - 1, true, orders::Status::PendingNew),
        (true, ASKED, true, orders::Status::NeverSent),
    ];
    for (finally, looked, told, standing) in cases {
        let connector = FakeConnector::start(Access::ReadOnly, TOKEN).await.unwrap();
        let mut node = Node::new().await;
        if finally {
            final_absence(&mut node);
        }
        connected(&mut node.document, &connector);
        let (_, before) = unsettled(&node).await;
        let mut driver = node.start().await;
        let mut drains = JoinSet::new();
        let clock = Arc::new(Manual(AtomicI64::new(looked)));
        let mut sources = client(&node, &driver, clock, &mut drains);
        if told {
            until(&node, &mut driver, &mut sources, |turns| {
                !answers(&turns[before..]).is_empty()
            })
            .await;
        } else {
            run(&mut driver, &mut sources).await;
            faulted(&mut driver, &mut sources, QueryFaultCode::NotSeen).await;
        }
        let turns = journal(&node, &mut driver).await;
        assert_eq!(answers(&turns[before..]).len(), usize::from(told), "{looked}");
        assert_eq!(order_status(&driver), Some(standing), "{finally} {looked}");
        driver.runner.into_journal().close().await.unwrap();
        node.db.close().await;
    }
}

#[tokio::test]
async fn a_client_that_cannot_start_names_the_setting() {
    let secret = tempfile::NamedTempFile::new().unwrap();
    fs::write(secret.path(), "postgres://localhost/example").unwrap();
    let data = minimal(secret.path());
    assert!(load(&data).queries().unwrap().is_none());

    let secrets = tempfile::tempdir().unwrap();
    let config = load(&full_profile(&data, secrets.path()));
    let bindings = config.queries().unwrap().unwrap();
    assert_eq!(bindings.source, SourceTag::new(QUERIES));
    fs::remove_file(secrets.path().join("token")).unwrap();
    let status = tokio::sync::watch::Sender::default();
    let clock = Arc::new(Manual(AtomicI64::new(NOW)));
    let error = Queries::start(bindings, clock, &status, &mut JoinSet::new())
        .err()
        .unwrap();
    assert_eq!(error, QueryConnectError::BadToken);
    let shown = crate::Error::from(error).to_string();
    assert!(shown.contains("orders_client.auth.token_file"), "{shown}");
    assert!(!shown.contains(secrets.path().to_str().unwrap()), "{shown}");
    for error in [
        QueryConnectError::BadEndpoint,
        QueryConnectError::PlaintextNotLoopback,
        QueryConnectError::ZeroTimeout,
        QueryConnectError::BadRetry,
        QueryConnectError::BadToken,
        QueryConnectError::BadContracts,
        QueryConnectError::Client,
        QueryConnectError::NoRuntime,
    ] {
        let shown = crate::Error::from(error).to_string();
        assert!(shown.contains("orders_client"), "{shown}");
    }
}

#[tokio::test]
async fn a_fault_is_shown_without_what_it_carries() {
    let connector = FakeConnector::start(Access::ReadOnly, TOKEN).await.unwrap();
    // A balance in a currency of no scale: the connector's fault names its code.
    connector
        .account_ledger(AccountLedger {
            account: "main".into(),
            base_currency: "USD".into(),
            currencies: vec![CurrencyLedger {
                currency: "EUR".into(),
                cash: Decimal::from(10),
                exchange_rate: Decimal::ONE,
            }],
        })
        .await;
    let secret = tempfile::NamedTempFile::new().unwrap();
    fs::write(secret.path(), "postgres://localhost/example").unwrap();
    let secrets = tempfile::tempdir().unwrap();
    let mut document = full_profile(&minimal(secret.path()), secrets.path());
    connected(&mut document, &connector);
    let config = load(&document);
    let status = tokio::sync::watch::Sender::default();
    let clock = Arc::new(Manual(AtomicI64::new(NOW)));
    let mut drains = JoinSet::new();
    let bindings = config.queries().unwrap().unwrap();
    let queries = Queries::start(bindings, clock, &status, &mut drains).unwrap();
    let mut sources = asking(queries);
    let mut watcher = status.subscribe();
    // The second fault has the code of the first, and watchers are told of it too.
    for id in ["report-1", "report-2"] {
        sources.ask(Query::Report {
            scope: orders::Scope::new("XNAS", "main").unwrap(),
            request_id: CommandId::new(id).unwrap(),
            since: Timestamp::from_unix_nanos(0),
        });
        tokio::time::timeout(Duration::from_secs(20), async {
            tokio::select! {
                changed = watcher.changed() => changed.unwrap(),
                // The client goes on only while it is polled for its answers.
                () = async {
                    loop {
                        std::future::poll_fn(|context| sources.poll_input(context)).await;
                    }
                } => {}
            }
        })
        .await
        .expect("the watcher was never told");
        let shown = format!("{:?}", *watcher.borrow_and_update());
        assert!(shown.contains("Some(UnknownCashCurrency)"), "{shown}");
        assert!(!shown.contains("EUR"), "{shown}");
    }
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn a_question_committed_as_the_run_ends_is_not_asked() {
    let connector = FakeConnector::start(Access::ReadOnly, TOKEN).await.unwrap();
    let mut node = Node::new().await;
    connected(&mut node.document, &connector);
    let mut driver = node.start().await;
    let mut drains = JoinSet::new();
    let mut sources = client(&node, &driver, node.clock.clone(), &mut drains);
    run(&mut driver, &mut sources).await;
    node.stream.lock().unwrap().held = true;
    reconcile(&node, "report-1");
    let mut commits = driver.commits.clone();
    commits.borrow_and_update();
    // The signal wins while the committed delivery waits for its acknowledgement.
    tokio::time::timeout(Duration::from_secs(20), async {
        tokio::select! {
            biased;
            turned = driver.step(&mut sources) => panic!("the step ended: {turned:?}"),
            changed = commits.changed() => changed.unwrap(),
        }
    })
    .await
    .expect("the node never committed it");

    let deadline = std::pin::pin!(tokio::time::sleep(Duration::from_secs(20)));
    let notices = None::<&mut crate::notices::Notices<notify_http::Notifier>>;
    crate::start::stop(&mut driver, notices, deadline).await.unwrap();
    let untaken = &driver.runner.release_mut().inner_mut().queries;
    assert!(
        matches!(untaken.as_slice(), [Query::Report { .. }]),
        "{untaken:?}"
    );
    assert!(connector.reads().await.is_empty());
    driver.runner.into_journal().close().await.unwrap();
    node.db.close().await;
}

#[test]
fn watchers_are_told_of_a_reached_limit_and_of_lost_faults_only() {
    let status = tokio::sync::watch::Sender::<crate::Status>::default();
    let mut watcher = status.subscribe();
    let mut told = |load: QueryLoad| {
        status.send_if_modified(|s| s.queried(load));
        let told = watcher.has_changed().unwrap();
        assert_eq!(watcher.borrow_and_update().query_load, load);
        told
    };
    let mut load = QueryLoad {
        waiting: 3,
        ..QueryLoad::default()
    };
    assert!(!told(load));
    load.limit_reached = 1;
    assert!(told(load));
    load.waiting = 0;
    assert!(!told(load));
    load.faults_lost = 1;
    assert!(told(load));
}
