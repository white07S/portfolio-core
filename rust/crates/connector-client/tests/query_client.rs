#![allow(clippy::unwrap_used, reason = "a failed unwrap fails the test")]
#![allow(clippy::panic, reason = "a test fails by panicking")]
//! The query client against the fake connector. Everything here is made up.

use std::future::poll_fn;
use std::num::NonZeroUsize;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use clock::{Clock, RealClock, Timestamp};
use connector_client::fake::{DataScript, FakeConnector};
use connector_client::{
    AccessSetting, Auth, BehaviourSetting, ContractSetting, DuplicateSendSetting, OrdersClientSettings,
    QueryClient, QueryConnectError, QueryFault, QueryFaultKind, QueryLoad, RetrySettings,
};
use connector_wire::execution::{
    AccountLedger, AccountValue, CurrencyLedger, Execution, Order, OrderPhase, Position, Side,
};
use contracts::{ClientOrderId, CommandId, ExecutionPhase, InstrumentId};
use instruments::{Instrument, InstrumentSet, InstrumentSpec, PriceSign, TickTable};
use money::Currency;
use node::{Completeness, Query, ReconciliationRow, VenueFact};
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
        query_limit: node_runtime::DEFAULT_QUERY_LIMIT,
        query_endpoint: None,
        query_retry: RetrySettings {
            max_attempts: 2,
            min_backoff: 1,
            max_backoff: 5,
        },
        left_out: Vec::new(),
        contracts: vec![ContractSetting {
            conid: 1001,
            instrument: InstrumentId::new("ACME").unwrap(),
        }],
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
    setup_with_cash(change, &[]).await
}

async fn setup_with_cash(
    change: impl FnOnce(&mut OrdersClientSettings),
    cash_currencies: &[Currency],
) -> Setup {
    let connector = FakeConnector::start(Access::ReadOnly, TOKEN).await.unwrap();
    let dir = TempDir::new().unwrap();
    let mut settings = settings(connector.endpoint(), &dir);
    change(&mut settings);
    let (client, faults) = QueryClient::start(
        &settings,
        instruments(),
        cash_currencies,
        Arc::new(RealClock::new()),
    )
    .unwrap();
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

fn position(conid: i32, quantity: i64) -> Position {
    Position {
        account: "ACC-1".to_owned(),
        conid,
        symbol: "ACME".to_owned(),
        sec_type: "STK".to_owned(),
        currency: "USD".to_owned(),
        quantity: Decimal::from(quantity),
        average_cost: Decimal::TEN,
    }
}

fn value(tag: &str, amount: i64, currency: &str) -> AccountValue {
    AccountValue {
        account: "ACC-1".to_owned(),
        tag: tag.to_owned(),
        amount: Decimal::from(amount),
        currency: currency.to_owned(),
    }
}

/// The ledger of `ACC-1` in USD: each entry is a currency, its cash and its rate to USD.
fn ledger(currencies: &[(&str, &str, &str)]) -> AccountLedger {
    AccountLedger {
        account: "ACC-1".to_owned(),
        base_currency: "USD".to_owned(),
        currencies: currencies
            .iter()
            .map(|(currency, cash, rate)| CurrencyLedger {
                currency: (*currency).to_owned(),
                cash: cash.parse().unwrap(),
                exchange_rate: rate.parse().unwrap(),
            })
            .collect(),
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
    setup.connector.position(position(1001, 4)).await;
    setup.connector.position(position(2002, 0)).await;
    let mut elsewhere = position(1001, 7);
    elsewhere.account = "ACC-2".to_owned();
    setup.connector.position(elsewhere).await;
    setup
        .connector
        .account_ledger(ledger(&[("USD", "950", "1"), ("CHF", "0", "1.1")]))
        .await;
    setup
        .connector
        .account_value(value("BuyingPower", 3800, "USD"))
        .await;
    // The total over the currencies, which is no balance of its own.
    setup
        .connector
        .account_value(value("TotalCashValue", 950, "BASE"))
        .await;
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
    let VenueFact::ReconciliationRow {
        row: ReconciliationRow::Position(held),
        ..
    } = setup.answer().await.fact
    else {
        panic!("then the position");
    };
    assert_eq!(
        (held.instrument.as_str(), held.quantity),
        ("ACME", Decimal::from(4))
    );
    let VenueFact::ReconciliationRow {
        row: ReconciliationRow::Cash(balance),
        ..
    } = setup.answer().await.fact
    else {
        panic!("then the cash");
    };
    assert_eq!(
        (balance.currency().code(), balance.amount()),
        ("USD", Decimal::from(950))
    );
    let VenueFact::ReconciliationEnd {
        rows,
        complete,
        cutoff,
        ..
    } = setup.answer().await.fact
    else {
        panic!("the end comes last");
    };
    assert_eq!((rows, complete, cutoff), (4, Completeness::ALL, row.observed_at));
    assert_eq!(
        setup.connector.reads().await,
        [
            "/v1/open-orders",
            "/v1/executions?since=1970-01-01T00%3A00%3A00Z",
            "/v1/positions",
            "/v1/account"
        ]
    );
}

#[tokio::test]
async fn an_execution_the_connector_ties_to_no_command_is_a_row_with_its_id_and_time() {
    // With and without the list of contracts, which plays no part in this.
    for listed in [true, false] {
        let mut setup = setup(|settings| {
            if !listed {
                settings.contracts.clear();
            }
        })
        .await;
        // Made by hand: no client order id.
        let mut by_hand = execution("");
        by_hand.execution_id = "EXEC-2".to_owned();
        by_hand.instrument = None;
        by_hand.side = None;
        setup.connector.execution(by_hand).await;
        // Another program's order, with a reference of its own, on a contract of the node's.
        let mut elsewhere = execution("OTHER-1");
        elsewhere.execution_id = "EXEC-3".to_owned();
        elsewhere.instrument = None;
        setup.connector.execution(elsewhere).await;
        // A conversion of currency: a contract that is none of the node's.
        let mut converted = execution("");
        converted.execution_id = "EXEC-4".to_owned();
        converted.conid = 4004;
        converted.instrument = None;
        setup.connector.execution(converted).await;
        setup.client.ask(report_query());
        let mut unattributed = Vec::new();
        loop {
            let fact = setup.answer().await.fact;
            if let VenueFact::ReconciliationEnd { rows, complete, .. } = fact {
                assert_eq!(rows, 3);
                assert!(complete.executions);
                break;
            }
            if let VenueFact::ReconciliationRow {
                row:
                    ReconciliationRow::UnattributedExecution {
                        execution_id,
                        executed_at,
                    },
                ..
            } = fact
            {
                unattributed.push((execution_id.as_str().to_owned(), executed_at));
            }
        }
        let at = Timestamp::from_unix_nanos(1_767_623_462_000_000_000);
        assert_eq!(
            unattributed,
            [
                ("EXEC-2".to_owned(), at),
                ("EXEC-3".to_owned(), at),
                ("EXEC-4".to_owned(), at)
            ]
        );
    }
}

#[tokio::test]
async fn an_execution_with_its_instrument_is_the_nodes_and_needs_what_a_fact_needs() {
    let mut setup = setup(|_| {}).await;
    // No client order id, but the connector ties it to a command: not a row of its own.
    setup.connector.execution(execution("")).await;
    let (rows, complete) = setup.report_end().await;
    assert_eq!(rows, 0);
    assert!(!complete.executions);
    assert_eq!(setup.faults.recv().await.unwrap().kind, QueryFaultKind::LeftOut);
}

#[tokio::test]
async fn an_execution_without_its_id_or_time_leaves_the_kind_incomplete() {
    for lacking in ["id", "time"] {
        let mut setup = setup(|_| {}).await;
        let mut by_hand = execution("");
        by_hand.instrument = None;
        match lacking {
            "id" => by_hand.execution_id = String::new(),
            _ => by_hand.executed_at = None,
        }
        setup.connector.execution(by_hand).await;
        let (rows, complete) = setup.report_end().await;
        assert_eq!(rows, 0);
        assert!(!complete.executions, "without its {lacking}");
        assert_eq!(setup.faults.recv().await.unwrap().kind, QueryFaultKind::LeftOut);
    }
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
            complete: Completeness {
                orders: false,
                executions: false,
                positions: true,
                cash: false,
            },
            ..
        }
    ));
    assert_eq!(setup.faults.recv().await.unwrap().kind, QueryFaultKind::LeftOut);
}

impl Setup {
    /// The end of a report: its row count and what it says is complete.
    async fn report_end(&mut self) -> (u64, Completeness) {
        self.client.ask(report_query());
        loop {
            if let VenueFact::ReconciliationEnd { rows, complete, .. } = self.answer().await.fact {
                return (rows, complete);
            }
        }
    }
}

#[tokio::test]
async fn a_failed_route_leaves_only_its_own_kind_incomplete() {
    let mut setup = setup(|_| {}).await;
    setup
        .connector
        .account_ledger(ledger(&[("USD", "950", "1")]))
        .await;
    assert_eq!(setup.report_end().await, (1, Completeness::ALL));
    for (path, rows, expected) in [
        (
            "/v1/open-orders",
            1,
            Completeness {
                orders: false,
                ..Completeness::ALL
            },
        ),
        (
            "/v1/executions",
            1,
            Completeness {
                executions: false,
                ..Completeness::ALL
            },
        ),
        (
            "/v1/positions",
            1,
            Completeness {
                positions: false,
                ..Completeness::ALL
            },
        ),
        (
            "/v1/account",
            0,
            Completeness {
                cash: false,
                ..Completeness::ALL
            },
        ),
    ] {
        let script = DataScript::Raw {
            status: 502,
            body: String::new(),
        };
        setup.connector.path_script(path, script).await;
        assert_eq!(setup.report_end().await, (rows, expected), "{path}");
        assert_eq!(setup.faults.recv().await.unwrap().kind, QueryFaultKind::Refused);
    }
}

#[tokio::test]
async fn left_out_rows_are_complete_in_book_order_without_an_instrument() {
    let mut setup = setup(|settings| {
        settings.left_out = serde_json::from_value(serde_json::json!([
            {"conid":3003,"book":{"venue":"XSIM","account":"ACC-1"},"currency":"EUR","quantity":"1.5"},
            {"conid":2002,"book":{"venue":"XSIM","account":"ACC-1"},"currency":"USD","quantity":"-4"},
            {"conid":2002,"book":{"venue":"XSIM","account":"ACC-2"},"currency":"USD","quantity":"7"}
        ]))
        .unwrap();
    })
    .await;
    setup.connector.position(position(2002, -4)).await;
    let mut other = position(3003, 1);
    other.quantity = Decimal::new(15, 1);
    other.currency = "EUR".to_owned();
    setup.connector.position(other).await;
    let mut trade = execution("");
    trade.conid = 2002;
    trade.instrument = None;
    setup.connector.execution(trade).await;
    setup.client.ask(report_query());
    for (conid, quantity, currency) in [
        (3003, Decimal::new(15, 1), "EUR"),
        (2002, Decimal::from(-4), "USD"),
    ] {
        let VenueFact::ReconciliationRow {
            row: ReconciliationRow::LeftOut(held),
            ..
        } = setup.answer().await.fact
        else {
            panic!("expected an observation outside the book");
        };
        assert_eq!(
            (held.conid, held.quantity, held.currency.code()),
            (conid, quantity, currency)
        );
    }
    assert!(matches!(
        setup.answer().await.fact,
        VenueFact::ReconciliationRow {
            row: ReconciliationRow::LeftOutTraded,
            ..
        }
    ));
    let VenueFact::ReconciliationEnd { rows, complete, .. } = setup.answer().await.fact else {
        panic!("no other rows");
    };
    assert_eq!(rows, 3);
    assert!(complete.positions && complete.executions);
}

#[tokio::test]
async fn a_holding_or_cash_that_cannot_be_told_leaves_its_kind_incomplete() {
    // A contract that is not configured, and an account with no ledger.
    let mut unknown = setup(|_| {}).await;
    unknown.connector.position(position(2002, 1)).await;
    let expected = Completeness {
        positions: false,
        cash: false,
        ..Completeness::ALL
    };
    assert_eq!(unknown.report_end().await, (0, expected));

    // Another currency than the instrument's, and cash in one no instrument settles in.
    let mut foreign = setup(|_| {}).await;
    let mut held = position(1001, 1);
    held.currency = "CHF".to_owned();
    foreign.connector.position(held).await;
    foreign
        .connector
        .account_ledger(ledger(&[("CHF", "5", "1.1")]))
        .await;
    assert_eq!(foreign.report_end().await, (0, expected));
    // The holding's fault comes first.
    assert_eq!(foreign.faults.recv().await.unwrap().kind, QueryFaultKind::LeftOut);
    let fault = foreign.faults.recv().await.unwrap().kind;
    assert_eq!(
        fault.to_string(),
        "a cash balance is in currency CHF, whose scale is not known"
    );

    // A total in the base currency says nothing of any currency's cash: without a ledger the
    // kind is not complete.
    let mut total = setup(|_| {}).await;
    total
        .connector
        .account_value(value("TotalCashValue", 0, "BASE"))
        .await;
    let expected = Completeness {
        cash: false,
        ..Completeness::ALL
    };
    assert_eq!(total.report_end().await, (0, expected));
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
    let mut unknown = good.clone();
    unknown.contracts[0].instrument = InstrumentId::new("OTHER").unwrap();
    let mut twice = good.clone();
    twice.contracts.push(twice.contracts[0]);
    for (settings, expected) in [
        (unknown, QueryConnectError::BadContracts),
        (twice, QueryConnectError::BadContracts),
        (elsewhere, QueryConnectError::PlaintextNotLoopback),
        (no_time, QueryConnectError::ZeroTimeout),
        (no_attempt, QueryConnectError::BadRetry),
    ] {
        let error =
            QueryClient::start(&settings, instruments(), &[], Arc::new(RealClock::new())).unwrap_err();
        assert_eq!(error, expected);
    }
}

fn numbered_query(n: usize) -> Query {
    Query::Command {
        scope: scope(),
        command_id: CommandId::new(format!("CMD-{n}")).unwrap(),
        client_order_id: ClientOrderId::new(format!("ORDER-{n}")).unwrap(),
    }
}

#[tokio::test]
async fn questions_beyond_the_limit_wait_and_are_all_asked_when_there_is_room() {
    let mut setup = setup(|s| {
        s.query_limit = NonZeroUsize::new(2).unwrap();
        s.query_timeout = 500;
    })
    .await;
    let mut load = setup.client.load();
    // The first two reads are never answered; the later ones find no order.
    setup.connector.read_script(DataScript::Silent).await;
    setup.connector.read_script(DataScript::Silent).await;
    let queries: Vec<_> = (1..=5).map(numbered_query).collect();
    for &query in &queries {
        setup.client.ask(query);
    }
    assert_eq!(setup.client.waiting(), 3);
    let reached = QueryLoad {
        waiting: 3,
        limit_reached: 1,
        faults_lost: 0,
    };
    assert_eq!(*load.borrow_and_update(), reached);

    let mut context = Context::from_waker(Waker::noop());
    tokio::time::timeout(Duration::from_secs(5), async {
        while setup.connector.reads().await.len() < 2 {
            assert_eq!(setup.client.poll_answer(&mut context), Poll::Pending);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(setup.client.poll_answer(&mut context), Poll::Pending);
    assert_eq!(setup.connector.reads().await.len(), 2);
    assert_eq!(setup.client.waiting(), 3);

    // The time limit makes room; every question ends in a fault that names it.
    let mut failed = Vec::new();
    for _ in &queries {
        let client = &mut setup.client;
        let faults = &mut setup.faults;
        let fault = async {
            tokio::select! {
                biased;
                fault = faults.recv() => fault.unwrap(),
                answer = poll_fn(|context| client.poll_answer(context)) => panic!("answered {answer:?}"),
            }
        };
        failed.push(tokio::time::timeout(Duration::from_secs(5), fault).await.unwrap());
    }
    for query in queries {
        assert!(failed.iter().any(|fault| fault.query == query), "{failed:?}");
    }
    assert_eq!(setup.client.waiting(), 0);
    assert_eq!(load.borrow().waiting, 0);
    assert_eq!(setup.connector.reads().await.len(), 5);
}

#[tokio::test]
async fn a_fault_that_does_not_fit_is_counted() {
    let mut setup = setup(|_| {}).await;
    // The venue declares no final absence, so each question ends in a fault.
    for n in 1..=70 {
        setup.client.ask(numbered_query(n));
    }
    let mut context = Context::from_waker(Waker::noop());
    tokio::time::timeout(Duration::from_secs(5), async {
        while setup.faults.len() as u64 + setup.client.load().borrow().faults_lost < 70 {
            assert_eq!(setup.client.poll_answer(&mut context), Poll::Pending);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(setup.faults.len(), 64);
    assert_eq!(setup.client.load().borrow().faults_lost, 6);
}

#[derive(Debug)]
struct BrokenClock;

impl Clock for BrokenClock {
    fn now(&self) -> Timestamp {
        panic!("this clock is broken")
    }
}

#[tokio::test]
async fn a_task_that_panics_gives_a_fault_naming_its_question() {
    let dir = TempDir::new().unwrap();
    let mut settings = settings("http://127.0.0.1:1", &dir);
    settings.query_limit = NonZeroUsize::new(1).unwrap();
    let (mut client, mut faults) =
        QueryClient::start(&settings, instruments(), &[], Arc::new(BrokenClock)).unwrap();
    client.ask(numbered_query(1));
    client.ask(numbered_query(2));
    for n in 1..=2 {
        let fault = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                biased;
                fault = faults.recv() => fault.unwrap(),
                answer = poll_fn(|context| client.poll_answer(context)) => panic!("answered {answer:?}"),
            }
        })
        .await
        .unwrap();
        let expected = QueryFault {
            query: numbered_query(n),
            kind: QueryFaultKind::Failed,
        };
        assert_eq!(fault, expected);
    }
}

async fn cash_rows(setup: &mut Setup) -> (Vec<(String, Decimal)>, Completeness) {
    setup.client.ask(report_query());
    let mut balances = Vec::new();
    loop {
        let fact = setup.answer().await.fact;
        if let VenueFact::ReconciliationEnd { complete, .. } = fact {
            return (balances, complete);
        }
        if let VenueFact::ReconciliationRow {
            row: ReconciliationRow::Cash(balance),
            ..
        } = fact
        {
            balances.push((balance.currency().code().to_owned(), balance.amount()));
        }
    }
}

#[tokio::test]
async fn each_currency_of_the_ledger_is_a_cash_row_and_the_total_is_not_read() {
    // EUR settles no instrument: the program lists it among its cash currencies.
    let eur = Currency::new("EUR", 2).unwrap();
    let mut setup = setup_with_cash(|_| {}, &[eur]).await;
    setup
        .connector
        .account_ledger(ledger(&[("USD", "950", "1"), ("EUR", "100.5", "1.1")]))
        .await;
    setup
        .connector
        .account_value(value("TotalCashValue", 1060, "USD"))
        .await;
    let (balances, complete) = cash_rows(&mut setup).await;
    assert_eq!(complete, Completeness::ALL);
    assert_eq!(
        balances,
        [
            ("USD".to_owned(), "950.00".parse().unwrap()),
            ("EUR".to_owned(), "100.50".parse().unwrap())
        ]
    );
}

#[tokio::test]
async fn a_balance_in_a_currency_of_no_known_scale_is_named_and_leaves_cash_incomplete() {
    let mut setup = setup(|_| {}).await;
    setup
        .connector
        .account_ledger(ledger(&[
            ("USD", "950", "1"),
            ("EUR", "100", "1.1"),
            ("GBP", "0", "1.3"),
        ]))
        .await;
    let (balances, complete) = cash_rows(&mut setup).await;
    assert_eq!(balances.len(), 1);
    assert!(!complete.cash);
    let fault = setup.faults.recv().await.unwrap().kind;
    assert_eq!(
        fault.to_string(),
        "a cash balance is in currency EUR, whose scale is not known"
    );
}

#[tokio::test]
async fn a_text_that_is_not_a_code_is_not_named_in_the_fault() {
    for text in ["eur", "EU1", "", "NINECHARS"] {
        let mut setup = setup(|_| {}).await;
        setup
            .connector
            .account_ledger(ledger(&[("USD", "950", "1"), (text, "5", "1")]))
            .await;
        let (_, complete) = cash_rows(&mut setup).await;
        assert!(!complete.cash, "{text}");
        assert_eq!(
            setup.faults.recv().await.unwrap().kind,
            QueryFaultKind::LeftOut,
            "{text}"
        );
    }
}

#[tokio::test]
async fn a_balance_finer_than_its_scale_is_a_row_with_its_exact_amount() {
    let mut setup = setup(|_| {}).await;
    setup
        .connector
        .account_ledger(ledger(&[("USD", "950.005", "1")]))
        .await;
    let (balances, complete) = cash_rows(&mut setup).await;
    assert_eq!(balances, [("USD".to_owned(), "950.005".parse().unwrap())]);
    assert_eq!(complete, Completeness::ALL);
}

#[tokio::test]
async fn two_ledgers_of_one_account_leave_cash_incomplete() {
    let mut setup = setup(|_| {}).await;
    setup
        .connector
        .account_ledger(ledger(&[("USD", "950", "1")]))
        .await;
    setup
        .connector
        .account_ledger(ledger(&[("USD", "10", "1")]))
        .await;
    let (_, complete) = cash_rows(&mut setup).await;
    assert!(!complete.cash);
    assert_eq!(setup.faults.recv().await.unwrap().kind, QueryFaultKind::LeftOut);
}

#[tokio::test]
async fn a_ledger_with_its_reason_leaves_cash_incomplete() {
    let mut setup = setup(|_| {}).await;
    setup
        .connector
        .account_ledger(ledger(&[("USD", "950", "1")]))
        .await;
    setup
        .connector
        .ledger_unavailable("ExchangeRate is missing for currency CHF")
        .await;
    let (balances, complete) = cash_rows(&mut setup).await;
    assert_eq!(balances.len(), 1, "what the ledger holds is still reported");
    assert!(!complete.cash);
    assert_eq!(setup.faults.recv().await.unwrap().kind, QueryFaultKind::LeftOut);
}
