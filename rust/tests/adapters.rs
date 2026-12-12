//! One end-to-end run of the node over its adapters: an approved order is sent to a fake
//! connector whose answer is lost, the node asks what became of it and learns it is working, a
//! fill comes back over the broker, a notice reaches its receiver, and the audit log holds the
//! run.
//!
//! The approval comes before the send, because on this node every order waits for one.
//!
//! It is `#[ignore]`d so `cargo test` needs no services. To run it, from `rust/`:
//!
//! ```sh
//! docker run -d --rm -p 127.0.0.1:55433:5432 -e POSTGRES_PASSWORD=test postgres:17
//! docker run -d --rm -p 127.0.0.1:54222:4222 nats:2 -js
//! ACCEPTANCE_TEST_DATABASE_URL=postgres://postgres:test@127.0.0.1:55433/postgres \
//! ACCEPTANCE_TEST_NATS_URL=nats://127.0.0.1:54222 \
//! cargo test -p adapter-acceptance -- --ignored
//! ```

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "a test fails by panicking"
)]
#![allow(
    clippy::result_large_err,
    reason = "the engines' trait returns a fixed-size turn error"
)]

#[path = "../crates/controls-engine/tests/common/mod.rs"]
mod common;
#[path = "adapters/composition.rs"]
mod composition;
#[allow(dead_code, reason = "shared with the data tests; this run uses some of it")]
#[path = "../crates/data-engine/tests/common/mod.rs"]
mod data;
#[path = "../crates/controls-engine/tests/common/market.rs"]
mod market;
#[path = "adapters/program.rs"]
mod program;
#[path = "adapters/services.rs"]
mod services;

use std::collections::VecDeque;
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use approval_http::{Endpoint, approval_input};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use connector_client::fake::{FakeConnector, Script};
use connector_client::{ListedVenue, OrdersClient, OrdersClientSettings, QueryClient, order_event_input};
use connector_wire::execution::{Order, OrderPhase, Side};
use contracts::{
    ClientOrderId, CommandId, Envelope, Event, EventId, ExecutionId, OrderFilled, OrderSide, Source, Subject,
};
use facts_nats::{FactsInbound, NatsBroker, NatsPublisher};
use ids::{ExecutionPhase, InstrumentId};
use inbox::PoisonReason;
use instruments::{Instrument, InstrumentSet, TickTable};
use journal_postgres::PostgresJournal;
use node::{
    ApprovalFact, ApprovalStatus, Engine, Fact, Input, OperatorCommand, OperatorInput, OutputData, Reason,
    Scope, SourceTag,
};
use node_runtime::{Bridge, Config, Dispatcher, External, Runner};
use notify_http::Notifier;
use orders::Status;
use projections_postgres::{AuditMonitor, AuditProjector, AuditSettings, Settings, Verification};
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use rust_decimal::Decimal;
use serde_json::json;
use sqlx::Row as _;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use venue_access::Access;

use composition::{AUDIT, Composed, ORDER, spec};
use program::{COMMANDS, Committed, Guard, Manual, OPERATOR_SOURCE, Program, Sources, Translate};
use services::{APPROVALS_SUBJECT, CONNECTOR_SUBJECT, Database, MANIFEST, STREAM};

pub(crate) const CONNECTOR: SourceTag = SourceTag::new(7);
pub(crate) const APPROVALS: SourceTag = SourceTag::new(9);
const TOKEN: &str = "made-up-token";
/// The node's time when the run starts, in milliseconds: just after the quote of its data.
const START_MS: i64 = 600;

/// The program's translation of what the broker delivers: approvals from the endpoint, fills
/// from the connector.
fn translate(from: SourceTag, envelope: &Envelope) -> Result<Input, PoisonReason> {
    if from != CONNECTOR {
        return approval_input(APPROVALS, from, envelope);
    }
    order_event_input(CONNECTOR, &[order_scope()], from, envelope, &instruments(), &[])
}

/// The venue and account the connector speaks for.
fn order_scope() -> orders::Scope {
    orders::Scope::from_ids(common::account().venue(), common::account().account())
}

/// The instruments of the run.
fn instruments() -> InstrumentSet {
    let acme = Instrument {
        id: InstrumentId::new("ACME").unwrap(),
        spec: spec(),
        tick_table: TickTable::flat(Decimal::new(1, 2)).unwrap(),
    };
    InstrumentSet::new(vec![acme]).unwrap()
}

fn operator(id: &str, command: OperatorCommand) -> External {
    let input = Input::Operator(OperatorInput {
        command_id: CommandId::new(id).unwrap(),
        principal: common::OPERATOR,
        expires_at: clock::Timestamp::from_unix_nanos(3_000_000_000_000),
        command,
    });
    External::new(OPERATOR_SOURCE, None, input).unwrap()
}

/// What the connector holds of the order, once it is at the venue.
fn working_order() -> Order {
    Order {
        client_order_id: ORDER.to_owned(),
        broker_order_id: 1,
        perm_id: 1,
        account: "A1".to_owned(),
        conid: 1,
        symbol: "ACME".to_owned(),
        side: Some(Side::Sell),
        quantity: Decimal::TEN,
        order_type: "LMT".to_owned(),
        limit_price: Some(Decimal::ONE_HUNDRED),
        status: "Submitted".to_owned(),
        filled: None,
        remaining: None,
        average_fill_price: None,
        phase: Some(OrderPhase {
            phase: ExecutionPhase::Continuous,
            session: 1,
            occurrence: 1,
        }),
    }
}

/// The approval endpoint on a loopback port, publishing to the broker, with one approver whose
/// signing key is made up.
struct Desk {
    url: String,
    key: Ed25519KeyPair,
    _stop: oneshot::Sender<()>,
    _server: JoinSet<()>,
}

impl Desk {
    async fn open(broker: &str, clock: Manual, files: &tempfile::TempDir) -> Self {
        let key = Ed25519KeyPair::from_seed_unchecked(&[1; 32]).unwrap();
        let public = STANDARD.encode(key.public_key());
        let settings: approval_http::Settings = serde_json::from_value(json!({
            "listen": "127.0.0.1:0",
            "principals": [{
                "name": "desk",
                "key_file": services::file(files, "desk.key", &public, 0o644),
                "principal_tag": common::APPROVER.0,
                "scopes": [{"scope": "node"}],
            }],
            "publisher": "approvals",
            "subject": APPROVALS_SUBJECT,
            "broker": {"urls": [broker]},
        }))
        .unwrap();
        let publisher = NatsPublisher::connect(&settings.broker.urls, None, None)
            .await
            .unwrap();
        let endpoint = Endpoint::new(&settings, publisher, clock).unwrap();
        let listener = TcpListener::bind(endpoint.listen()).await.unwrap();
        let url = format!("http://{}/approvals", listener.local_addr().unwrap());
        let (stop, stopped) = oneshot::channel();
        let mut server = JoinSet::new();
        server.spawn(async move {
            let shutdown = async {
                let _ = stopped.await;
            };
            endpoint.serve(listener, shutdown).await.unwrap();
        });
        Self {
            url,
            key,
            _stop: stop,
            _server: server,
        }
    }

    /// Signs and posts the approval of `request`.
    async fn approve(&self, request: ApprovalFact, now_ms: i64) {
        let scope = match request.scope {
            Scope::Node => json!({"scope": "node"}),
            Scope::Account(account) => json!({
                "scope": "account",
                "venue": account.venue().as_str(),
                "account": account.account().as_str(),
            }),
            Scope::Instrument(instrument) => {
                json!({"scope": "instrument", "instrument": instrument.as_str()})
            }
            Scope::Strategy(strategy) => json!({"scope": "strategy", "strategy": strategy.0}),
        };
        let body = json!({
            "version": 1,
            "request_id": request.request_id.as_str(),
            "approved": true,
            "scope": scope,
            "nonce": "nonce-0000000000000001",
            "signed_at_ms": now_ms,
            "expires_at_ms": now_ms + 500,
        })
        .to_string();
        let answer = reqwest::Client::new()
            .post(&self.url)
            .header("approval-credential", "desk")
            .header(
                "approval-signature",
                STANDARD.encode(self.key.sign(body.as_bytes())),
            )
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status().as_u16(), 200);
    }
}

fn audit_settings() -> Settings {
    Settings {
        enabled: false,
        batch: NonZeroUsize::new(500).unwrap(),
        statement_timeout_ms: NonZeroU32::new(10_000).unwrap(),
        audit: AuditSettings {
            enabled: true,
            max_lag: NonZeroU64::new(1000),
            ..AuditSettings::default()
        },
    }
}

async fn audit_projector(database: &Database) -> AuditProjector {
    let connection = database.connect().await;
    AuditProjector::open(connection, services::codec(), STREAM, audit_settings())
        .await
        .unwrap()
}

/// The orders client and the query client of one settings table.
async fn connector_clients(
    connector: &FakeConnector,
    files: &tempfile::TempDir,
    clock: Manual,
) -> (
    OrdersClient,
    QueryClient,
    tokio::sync::mpsc::Receiver<connector_client::QueryFault>,
) {
    let settings: OrdersClientSettings = serde_json::from_value(json!({
        "endpoint": connector.endpoint(),
        "auth": {"token_file": services::file(files, "connector.token", TOKEN, 0o600)},
        "send_timeout": 5000,
        "access": "read_write",
        "query_timeout": 5000,
        "behaviour": {"duplicate_send": "idempotent"},
    }))
    .unwrap();
    let venues: Vec<ListedVenue> = serde_json::from_value(composition::venues()).unwrap();
    let orders = OrdersClient::connect(&settings, "V1", &venues).await.unwrap();
    let instruments = Arc::new(instruments());
    let (queries, faults) = QueryClient::start(&settings, instruments, &[], Arc::new(clock)).unwrap();
    (orders, queries, faults)
}

fn approval(program: &mut Program, status: ApprovalStatus) -> Option<ApprovalFact> {
    program
        .committed()
        .outputs
        .iter()
        .find_map(|output| match output {
            OutputData::Fact(Fact::Approval(fact)) if fact.status == status => Some(*fact),
            _ => None,
        })
}

fn order_status(program: &mut Program) -> Option<Status> {
    composition::status(program.runner.node())
}

/// A fill of the whole order, as the connector publishes it.
fn fill(now_ms: i64) -> Envelope {
    Envelope {
        id: EventId::new("fill-1").unwrap(),
        occurred_at_ms: now_ms,
        source: Source::new("connector").unwrap(),
        subject: Subject::new("orders.A1").unwrap(),
        event: Event::OrderFilled(OrderFilled {
            venue: common::account().venue(),
            account: common::account().account(),
            instrument: common::instrument("ACME"),
            side: OrderSide::Sell,
            currency: "USD".to_owned(),
            client_order_id: ClientOrderId::new(ORDER).unwrap(),
            execution_id: ExecutionId::new("exec-1").unwrap(),
            quantity: "10".to_owned(),
            price: "100.00".to_owned(),
            executed_at_ns: now_ms * 1_000_000,
        }),
    }
}

#[tokio::test]
#[ignore = "needs ACCEPTANCE_TEST_DATABASE_URL and ACCEPTANCE_TEST_NATS_URL"]
async fn an_approved_order_with_a_lost_answer_is_found_filled_noticed_and_audited() {
    let database = Database::create().await;
    let (broker, jetstream) = services::broker().await;
    let files = tempfile::tempdir().unwrap();
    let clock = Manual(Arc::new(AtomicI64::new(START_MS)));
    let connector = FakeConnector::start(Access::ReadWrite, TOKEN).await.unwrap();
    let receiver = services::notices().await;
    let desk = Desk::open(&broker, clock.clone(), &files).await;

    let journal = PostgresJournal::open(database.connect().await, services::codec(), &services::manifest())
        .await
        .unwrap();
    let (orders, queries, faults) = connector_clients(&connector, &files, clock.clone()).await;
    let dispatcher =
        Dispatcher::try_new(Committed::default(), orders, Guard, COMMANDS, program::capacity()).unwrap();
    let runner = Runner::try_new(
        composition::node(),
        Composed::new(),
        journal,
        clock.clone(),
        dispatcher,
        Config {
            stream: STREAM,
            manifest: MANIFEST,
            source: SourceTag::new(0),
            limits: services::limits(),
            ingress: program::capacity(),
        },
    )
    .unwrap();
    let facts = services::facts_settings(&broker);
    let deliveries = NatsBroker::connect(&facts).await.unwrap();
    let translate: Translate = Box::new(translate);
    let inbound = FactsInbound::new(&facts, deliveries, translate).unwrap();
    let audit = AuditMonitor::start(audit_projector(&database).await, AUDIT).unwrap();
    let notify = serde_json::from_value(json!({"url": receiver.url, "timeout": 5000})).unwrap();
    let mut program = Program {
        runner,
        bridge: Bridge::new(inbound, program::max_deliveries()),
        sources: Sources {
            operator: VecDeque::new(),
            queries,
            audit,
        },
        faults,
        notifier: Notifier::new(&notify).unwrap(),
        clock,
    };

    // The startup hold is released only once the audit log has reported itself healthy.
    program
        .until("a healthy reading of the audit log", |program| {
            program.committed().audit_healthy
        })
        .await;
    program.sources.operator.push_back(operator(
        "release-1",
        OperatorCommand::ReleaseHold {
            source: Engine::Kernel,
            scope: Scope::Node,
            reason: Reason::Startup,
        },
    ));
    program.sources.operator.push_back(operator(
        "intent-1",
        OperatorCommand::Reconcile {
            scope: common::account(),
        },
    ));
    program
        .until("the order waiting", |program| {
            order_status(program) == Some(Status::WaitingForApproval)
        })
        .await;
    assert_eq!(connector.writes().await, 0);

    // The connector records the order and drops the connection instead of answering.
    connector.script(Script::Hangup).await;
    connector.order(working_order()).await;
    let waiting = approval(&mut program, ApprovalStatus::Pending).expect("a request");
    desk.approve(waiting, program.clock.0.load(Ordering::SeqCst))
        .await;
    program
        .until("the venue's answer to the node's question", |program| {
            order_status(program) == Some(Status::Working)
        })
        .await;
    assert!(approval(&mut program, ApprovalStatus::Approved).is_some());
    let asked = program
        .committed()
        .outputs
        .iter()
        .any(|output| matches!(output, OutputData::Fact(Fact::VenueQuery(_))));
    assert!(asked, "an unknown outcome is asked about");
    // The command left once and was not sent again.
    assert_eq!(connector.writes().await, 1);
    assert_eq!(connector.accepted().await.len(), 1);

    let now = program.clock.0.load(Ordering::SeqCst);
    let publisher = NatsPublisher::connect(&facts.urls, None, None).await.unwrap();
    let payload = fill(now).encode().unwrap().into_bytes();
    publisher
        .publish(CONNECTOR_SUBJECT.to_owned(), "fill-1", payload.clone())
        .await
        .unwrap();
    program
        .until("the fill", |program| {
            order_status(program) == Some(Status::Filled)
        })
        .await;

    // The same envelope published again never reaches the node: the bridge drops it, so the
    // journal does not move. The same execution under another envelope id does reach it and the
    // ledger answers a duplicate: the journal moves, the book still holds the sale once.
    let mut consumer = jetstream
        .get_consumer_from_stream::<async_nats::jetstream::consumer::pull::Config, _, _>(
            &facts.consumer,
            &facts.stream,
        )
        .await
        .unwrap();
    let journal_end = |program: &Program| {
        program
            .runner
            .node()
            .read(|state| state.get().views().kernel.get().position.get())
    };
    let settled = journal_end(&program);
    publisher
        .publish(CONNECTOR_SUBJECT.to_owned(), "fill-1-again", payload)
        .await
        .unwrap();
    delivered_and_stepped(&jetstream, &facts, &mut consumer, &mut program).await;
    assert_eq!(journal_end(&program), settled, "the same envelope id is dropped");
    let mut again = fill(now);
    again.id = EventId::new("fill-1-other-envelope").unwrap();
    publisher
        .publish(
            CONNECTOR_SUBJECT.to_owned(),
            "fill-1-other-envelope",
            again.encode().unwrap().into_bytes(),
        )
        .await
        .unwrap();
    delivered_and_stepped(&jetstream, &facts, &mut consumer, &mut program).await;
    assert!(journal_end(&program) > settled, "the duplicate reached the node");
    program.runner.node().read(|state| {
        let views = state.get().views();
        let book = views.portfolio.get().book(&common::account()).unwrap();
        let held = book.position(&common::instrument("ACME")).unwrap();
        assert_eq!(held.quantity(), Decimal::from(-10));
        let cash: Vec<_> = book.cash().iter().map(|balance| balance.amount()).collect();
        assert_eq!(cash, [Decimal::new(101_000, 0)]);
    });

    let notices = receiver.bodies.lock().await.clone();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0]["code"], json!("delivery_unknown"));

    // Every delivery was acknowledged to the broker.
    let delivered = consumer.info().await.unwrap();
    assert_eq!((delivered.num_pending, delivered.num_ack_pending), (0, 0));

    check_audit(&database, &mut program).await;
}

/// Steps the program until the consumer has acknowledged everything the stream holds.
async fn delivered_and_stepped(
    jetstream: &async_nats::jetstream::Context,
    facts: &facts_nats::Settings,
    consumer: &mut async_nats::jetstream::consumer::PullConsumer,
    program: &mut Program,
) {
    let last = jetstream
        .get_stream(&facts.stream)
        .await
        .unwrap()
        .info()
        .await
        .unwrap()
        .state
        .last_sequence;
    let wait = async {
        loop {
            program.until("a step", |_| true).await;
            if consumer.info().await.unwrap().ack_floor.stream_sequence >= last {
                return;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .expect("the consumer acknowledges what was published");
}

/// Waits for the audit log to reach the journal's end, checks its chain and what it holds.
async fn check_audit(database: &Database, program: &mut Program) {
    let end = program
        .runner
        .node()
        .read(|state| state.get().views().kernel.get().position.get());
    let mut connection = database.connect().await;
    let caught_up = async {
        loop {
            let applied: Option<i64> = sqlx::query_scalar("SELECT applied_end FROM projection_audit_head")
                .fetch_optional(&mut connection)
                .await
                .unwrap();
            if applied == Some(end.cast_signed()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), caught_up)
        .await
        .expect("the audit log reaches the journal's end");

    let verified = audit_projector(database).await.verify().await.unwrap();
    assert!(matches!(verified, Verification::Intact { .. }), "{verified:?}");

    let rows = sqlx::query("SELECT kind, detail FROM projection_audit ORDER BY position")
        .fetch_all(&mut connection)
        .await
        .unwrap();
    let rows: Vec<(String, String)> = rows.iter().map(|row| (row.get(0), row.get(1))).collect();
    let mut from = 0;
    for (kind, mentions) in [
        ("manifest", ""),
        ("operator_command", "release_hold"),
        ("approval_disposition", "\"pending\""),
        ("approval", "request_id"),
        ("approval_disposition", "\"approved\""),
        ("notice", "delivery_unknown"),
    ] {
        let found = rows[from..]
            .iter()
            .position(|(held, detail)| held == kind && detail.contains(mentions));
        from += found.unwrap_or_else(|| panic!("no {kind} row with {mentions:?} in order: {rows:#?}")) + 1;
    }
}
