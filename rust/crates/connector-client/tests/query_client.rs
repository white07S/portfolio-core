#![allow(clippy::unwrap_used, reason = "a failed unwrap fails the test")]
#![allow(clippy::panic, reason = "a test fails by panicking")]
//! The query client against the fake connector. Everything here is made up.

use std::future::poll_fn;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use clock::{RealClock, Timestamp};
use connector_client::fake::{DataScript, FakeConnector};
use connector_client::{
    AccessSetting, Auth, BehaviourSetting, DuplicateSendSetting, OrdersClientSettings, QueryClient,
    QueryConnectError, QueryFault, QueryFaultKind, RetrySettings,
};
use connector_wire::execution::{Execution, Order, OrderPhase, Side};
use contracts::{ClientOrderId, CommandId, ExecutionPhase, InstrumentId};
use instruments::{Instrument, InstrumentSet, InstrumentSpec, PriceSign, TickTable};
use money::Currency;
use node::{Query, ReconciliationRow, VenueFact};
use node_runtime::{QueryAnswer, VenueQueries as _};
use orders::{OrderEvent, Scope};
use rust_decimal::Decimal;
use tempfile::TempDir;
use tokio::sync::mpsc::Receiver;
use venue_access::Access;

const TOKEN: &str = "made-up-token";

struct Setup {
    connector: FakeConnector,
    client: QueryClient,
    faults: Receiver<QueryFault>,
    _dir: TempDir,
}

fn settings(endpoint: &str, dir: &TempDir) -> OrdersClientSettings {
    let path = dir.path().join("token");
    std::fs::write(&path, TOKEN).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    OrdersClientSettings {
        endpoint: endpoint.to_owned(),
        auth: Auth {
            token_file: path.to_str().unwrap().to_owned(),
        },
        send_timeout: 2000,
        access: AccessSetting::ReadOnly,
        query_timeout: 2000,
        query_endpoint: None,
        query_retry: RetrySettings {
            max_attempts: 2,
            min_backoff: 1,
            max_backoff: 5,
        },
        behaviour: BehaviourSetting {
            duplicate_send: DuplicateSendSetting::Idempotent,
            absence_is_final: false,
        },
    }
}

fn instruments() -> Arc<InstrumentSet> {
    let tick = Decimal::new(1, 2);
    let spec = InstrumentSpec::new(
        tick,
        Decimal::ONE,
        Decimal::ZERO,
        Currency::new("USD", 2).unwrap(),
        PriceSign::Positive,
    )
    .unwrap();
    let acme = Instrument {
        id: InstrumentId::new("ACME").unwrap(),
        spec,
        tick_table: TickTable::new(vec![(Decimal::ZERO, tick)]).unwrap(),
    };
    Arc::new(InstrumentSet::new(vec![acme]).unwrap())
}

async fn setup(change: impl FnOnce(&mut OrdersClientSettings)) -> Setup {
    let connector = FakeConnector::start(Access::ReadOnly, TOKEN).await.unwrap();
    let dir = TempDir::new().unwrap();
    let mut settings = settings(connector.endpoint(), &dir);
    change(&mut settings);
    let (client, faults) = QueryClient::start(&settings, instruments(), Arc::new(RealClock::new())).unwrap();
    Setup {
        connector,
        client,
        faults,
        _dir: dir,
    }
}

impl Setup {
    async fn answer(&mut self) -> QueryAnswer {
        let next = poll_fn(|context| self.client.poll_answer(context));
        tokio::time::timeout(Duration::from_secs(5), next).await.unwrap()
    }

    /// The next fault, while the client is polled, and that no answer came with it.
    async fn fault(&mut self) -> QueryFaultKind {
        let client = &mut self.client;
        let answer = poll_fn(|context| client.poll_answer(context));
        let fault = async {
            tokio::select! {
                biased;
                fault = self.faults.recv() => fault.unwrap(),
                answer = answer => panic!("answered {answer:?}"),
            }
        };
        tokio::time::timeout(Duration::from_secs(5), fault)
            .await
            .unwrap()
            .kind
    }
}

fn scope() -> Scope {
    Scope::new("XSIM", "ACC-1").unwrap()
}

fn command_query() -> Query {
    Query::Command {
        scope: scope(),
        command_id: CommandId::new("CMD-1").unwrap(),
        client_order_id: ClientOrderId::new("ORDER-1").unwrap(),
    }
}

fn report_query() -> Query {
    Query::Report {
        scope: scope(),
        request_id: CommandId::new("REPORT-1").unwrap(),
        since: Timestamp::from_unix_nanos(0),
    }
}

fn order(client_order_id: &str, status: &str) -> Order {
    Order {
        client_order_id: client_order_id.to_owned(),
        broker_order_id: 5,
        perm_id: 900,
        account: "ACC-1".to_owned(),
        conid: 1001,
        symbol: "ACME".to_owned(),
        side: Some(Side::Buy),
        quantity: Decimal::from(10),
        order_type: "LMT".to_owned(),
        limit_price: Some(Decimal::new(1050, 2)),
        status: status.to_owned(),
        filled: Some(Decimal::from(4)),
        remaining: Some(Decimal::from(6)),
        average_fill_price: None,
        phase: Some(OrderPhase {
            phase: ExecutionPhase::Continuous,
            session: 1,
            occurrence: 7,
        }),
    }
}

fn execution(client_order_id: &str) -> Execution {
    Execution {
        execution_id: "EXEC-1".to_owned(),
        client_order_id: client_order_id.to_owned(),
        broker_order_id: 5,
        perm_id: 900,
        account: "ACC-1".to_owned(),
        conid: 1001,
        symbol: "ACME".to_owned(),
        side: Some(Side::Buy),
        shares: Decimal::from(4),
        price: Decimal::new(1050, 2),
        exchange: "XSIM".to_owned(),
        time: "made up".to_owned(),
        commission: None,
        commission_currency: None,
        instrument: Some(InstrumentId::new("ACME").unwrap()),
        executed_at: Some("2026-01-05T14:31:02Z".parse().unwrap()),
    }
}

fn order_event(fact: &VenueFact) -> &OrderEvent {
    let VenueFact::Order { event, .. } = fact else {
        panic!("not an order fact: {fact:?}");
    };
    event
}

#[tokio::test]
async fn a_known_command_is_answered_with_its_order_and_fills() {
    let mut setup = setup(|_| {}).await;
    setup.connector.order(order("ORDER-1", "Cancelled")).await;
    setup.connector.execution(execution("ORDER-1")).await;
    setup.client.ask(command_query());
    let first = setup.answer().await;
    assert_eq!(first.query, command_query());
    assert_eq!(*order_event(&first.fact), OrderEvent::Acknowledged);
    let VenueFact::Execution(fill) = setup.answer().await.fact else {
        panic!("the fill comes second");
    };
    assert_eq!(fill.scope, scope());
    assert_eq!(fill.currency.code(), "USD");
    assert_eq!(fill.fill.quantity.to_decimal(), Decimal::from(4));
    assert_eq!(*order_event(&setup.answer().await.fact), OrderEvent::Cancelled);
}

#[tokio::test]
async fn an_unlisted_status_concludes_nothing_about_the_order() {
    let mut setup = setup(|_| {}).await;
    setup.connector.order(order("ORDER-1", "Inactive")).await;
    setup.client.ask(command_query());
    assert_eq!(setup.fault().await, QueryFaultKind::LeftOut);
}

#[tokio::test]
async fn an_order_is_not_ended_while_a_fill_cannot_be_told() {
    let mut setup = setup(|_| {}).await;
    setup.connector.order(order("ORDER-1", "Cancelled")).await;
    setup.connector.execution(execution("ORDER-1")).await;
    let mut untimed = execution("ORDER-1");
    untimed.execution_id = "EXEC-2".to_owned();
    untimed.executed_at = None;
    setup.connector.execution(untimed).await;
    setup.client.ask(command_query());
    assert_eq!(*order_event(&setup.answer().await.fact), OrderEvent::Acknowledged);
    assert!(matches!(setup.answer().await.fact, VenueFact::Execution(_)));
    assert_eq!(setup.faults.recv().await.unwrap().kind, QueryFaultKind::LeftOut);
    // The parts of one answer come out together, so none is still on the way.
    let more = poll_fn(|context| Poll::Ready(setup.client.poll_answer(context))).await;
    assert!(more.is_pending(), "{more:?}");
}

#[tokio::test]
async fn not_found_proves_absence_only_where_the_venue_declares_it() {
    let mut undeclared = setup(|_| {}).await;
    undeclared.client.ask(command_query());
    assert_eq!(undeclared.fault().await, QueryFaultKind::NotSeen);

    let mut declared = setup(|s| s.behaviour.absence_is_final = true).await;
    declared.client.ask(command_query());
    let answer = declared.answer().await;
    let VenueFact::CommandNotFound { observed_at, .. } = answer.fact else {
        panic!("not found is a fact here: {:?}", answer.fact);
    };
    assert_eq!(observed_at, answer.observed_at);
    assert_eq!(
        declared.connector.reads().await,
        ["/v1/orders/by-client-id/ORDER-1"]
    );
}

#[tokio::test]
async fn only_the_connectors_own_not_found_counts() {
    let mut setup = setup(|s| s.behaviour.absence_is_final = true).await;
    for (status, body, expected) in [
        (404, "", QueryFaultKind::Refused),
        (
            200,
            r#"{"order":null,"executions":[]}"#,
            QueryFaultKind::BadAnswer,
        ),
        (200, "nonsense", QueryFaultKind::BadAnswer),
        (504, r#"{"error":"not_found"}"#, QueryFaultKind::Unavailable),
    ] {
        // A 504 is tried twice.
        for _ in 0..2 {
            let body = body.to_owned();
            setup
                .connector
                .read_script(DataScript::Raw { status, body })
                .await;
        }
        setup.client.ask(command_query());
        assert_eq!(setup.fault().await, expected, "{status} {body}");
        // Drop the unused entry of an answer that is not tried again.
        if status != 504 {
            setup.client.ask(command_query());
            assert_eq!(setup.fault().await, expected, "{status} {body}");
        }
    }
}

#[tokio::test]
async fn a_report_lists_the_accounts_rows_and_ends_complete() {
    let mut setup = setup(|_| {}).await;
    setup.connector.order(order("ORDER-1", "Submitted")).await;
    let mut other = order("ORDER-2", "Submitted");
    other.account = "ACC-2".to_owned();
    setup.connector.order(other).await;
    setup.connector.execution(execution("ORDER-1")).await;
    setup.client.ask(report_query());
    let row = setup.answer().await;
    let VenueFact::ReconciliationRow {
        row: ReconciliationRow::Order { venue_order_id, .. },
        ..
    } = row.fact
    else {
        panic!("the open order comes first: {:?}", row.fact);
    };
    assert_eq!(venue_order_id.as_str(), "900");
    assert!(matches!(
        setup.answer().await.fact,
        VenueFact::ReconciliationRow {
            row: ReconciliationRow::Execution(_),
            ..
        }
    ));
    let VenueFact::ReconciliationEnd {
        rows,
        complete,
        cutoff,
        ..
    } = setup.answer().await.fact
    else {
        panic!("the end comes last");
    };
    assert_eq!((rows, complete, cutoff), (2, true, row.observed_at));
    assert_eq!(
        setup.connector.reads().await,
        ["/v1/open-orders", "/v1/executions?since=1970-01-01T00%3A00%3A00Z"]
    );
}

#[tokio::test]
async fn a_row_that_cannot_be_told_leaves_the_report_incomplete() {
    let mut setup = setup(|_| {}).await;
    let mut by_hand = order("ORDER-1", "Submitted");
    by_hand.phase = None;
    setup.connector.order(by_hand).await;
    let mut untimed = execution("ORDER-1");
    untimed.executed_at = None;
    setup.connector.execution(untimed).await;
    setup.client.ask(report_query());
    assert!(matches!(
        setup.answer().await.fact,
        VenueFact::ReconciliationEnd {
            rows: 0,
            complete: false,
            ..
        }
    ));
    assert_eq!(setup.faults.recv().await.unwrap().kind, QueryFaultKind::LeftOut);
}

#[tokio::test]
async fn a_busy_connector_is_waited_for_and_a_silent_one_given_up() {
    let mut setup = setup(|s| s.query_timeout = 300).await;
    setup.connector.order(order("ORDER-1", "Submitted")).await;
    for _ in 0..3 {
        setup.connector.read_script(DataScript::Busy(1)).await;
    }
    setup.client.ask(command_query());
    assert_eq!(*order_event(&setup.answer().await.fact), OrderEvent::Acknowledged);
    assert_eq!(setup.connector.reads().await.len(), 4);

    setup.connector.read_script(DataScript::Silent).await;
    setup.connector.read_script(DataScript::Silent).await;
    setup.client.ask(command_query());
    assert_eq!(setup.fault().await, QueryFaultKind::Unavailable);
}

#[tokio::test]
async fn start_is_refused_for_each_bad_setting() {
    let dir = TempDir::new().unwrap();
    let good = settings("http://127.0.0.1:1", &dir);
    let mut elsewhere = good.clone();
    elsewhere.query_endpoint = Some("http://connector.example.com".to_owned());
    let mut no_time = good.clone();
    no_time.query_timeout = 0;
    let mut no_attempt = good.clone();
    no_attempt.query_retry.max_attempts = 0;
    for (settings, expected) in [
        (elsewhere, QueryConnectError::PlaintextNotLoopback),
        (no_time, QueryConnectError::ZeroTimeout),
        (no_attempt, QueryConnectError::BadRetry),
    ] {
        let error = QueryClient::start(&settings, instruments(), Arc::new(RealClock::new())).unwrap_err();
        assert_eq!(error, expected);
    }
}
