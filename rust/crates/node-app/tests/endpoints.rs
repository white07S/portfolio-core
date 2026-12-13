//! The signed endpoints as the node binds them, driven by HTTP requests.

use std::net::SocketAddr;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use contracts::OperatorCommand as Command;
use journal::{Append, Journal as _, Record, RecordSeq, Turn};
use node::{ApprovalFact, ApprovalStatus, InputData, OperatorRefusal, RequiredRole, Scope, StrategyTag};
use projections_postgres::AuditProjector;
use ring::signature::{Ed25519KeyPair, KeyPair};
use signed_http::{Publish, PublishError};
use tokio::net::{TcpListener, TcpStream, UnixListener};

use super::jetstream::link::Link;
use super::jetstream::{Jet, settle};
use super::*;
use crate::endpoints::{Bound, Tasks};
use crate::logon;

const LIMIT: Duration = Duration::from_secs(30);

// The signing keys, by seed. The first credential of each endpoint signs with these.
pub(super) const APPROVER: u8 = 1;
pub(super) const OPERATOR: u8 = 2;
// Credentials that only these tests add.
const APPROVALS_DESK: u8 = 3;
const OPERATORS_DESK: u8 = 4;
const HALTER: u8 = 5;

const NOW_MS: i64 = NOW / 1_000_000;

fn key(seed: u8) -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap()
}

/// The content of the public key file of `seed`.
pub(super) fn public_key(seed: u8) -> String {
    STANDARD.encode(key(seed).public_key())
}

/// Add a credential to `endpoint`, with its principal in controls: the key of the seed `tag`.
fn credential(
    document: &mut Value,
    secrets: &std::path::Path,
    endpoint: &str,
    name: &str,
    tag: u8,
    role: &str,
    scope: &Value,
) {
    let path = secrets.join(format!("{endpoint}-{name}.pub"));
    fs::write(&path, public_key(tag)).unwrap();
    fs::set_permissions(&path, PermissionsExt::from_mode(0o600)).unwrap();
    document[endpoint]["principals"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "name": name, "key_file": path, "principal_tag": tag, "scopes": [scope],
        }));
    document["controls"]["principals"]
        .as_array_mut()
        .unwrap()
        .push(json!({"tag": tag, "roles": [role], "scopes": [scope]}));
}

fn account() -> Value {
    json!({"scope": "account", "venue": "XNAS", "account": "main"})
}

/// An approval request as its signer writes it. The nonce is made from `nonce`.
fn decision(request_id: &str, scope: &Value, nonce: u32) -> Value {
    json!({
        "version": 1,
        "request_id": request_id,
        "approved": true,
        "scope": scope,
        "nonce": format!("nonce-{nonce:016}"),
        "signed_at_ms": NOW_MS,
        "expires_at_ms": NOW_MS + 30_000,
    })
}

/// An operator command as its signer writes it.
fn command(id: &str, command: &Command, nonce: u32) -> Value {
    json!({
        "version": 1,
        "command_id": id,
        "command": command,
        "nonce": format!("nonce-{nonce:016}"),
        "signed_at_ms": NOW_MS,
        "expires_at_ms": NOW_MS + 30_000,
    })
}

fn release_startup() -> Command {
    Command::ReleaseHold {
        source: HoldSource::Kernel,
        scope: OperatorScope::Node,
        reason: HoldReason::Startup,
    }
}

#[derive(Clone, Copy)]
enum To {
    Approvals,
    Operators,
}

/// The bound listeners, as a client reaches them.
struct Http([SocketAddr; 2]);

impl Http {
    /// Send `body` with the signature of `signed` by the key of `seed`. The status of the answer.
    async fn send(&self, to: To, credential: &str, seed: u8, signed: &Value, body: &Value) -> u16 {
        let [approvals, operators] = self.0;
        let (address, path, prefix) = match to {
            To::Approvals => (approvals, "/approvals", "approval"),
            To::Operators => (operators, "/commands", "operator"),
        };
        let signature = STANDARD.encode(key(seed).sign(signed.to_string().as_bytes()));
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let answer = client
            .post(format!("http://{address}{path}"))
            .header(format!("{prefix}-credential"), credential)
            .header(format!("{prefix}-signature"), signature)
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        answer.status().as_u16()
    }

    async fn post(&self, to: To, credential: &str, seed: u8, body: &Value) -> u16 {
        self.send(to, credential, seed, body, body).await
    }
}

/// Records what the endpoints publish.
#[derive(Clone, Default)]
struct Recorded(Arc<Mutex<Vec<Vec<u8>>>>);

impl Recorded {
    fn count(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

impl Publish for Recorded {
    async fn publish(&self, _: &Subject, _: &EventId, payload: Vec<u8>) -> Result<(), PublishError> {
        self.0.lock().unwrap().push(payload);
        Ok(())
    }
}

/// A full-profile configuration that no test starts a node from, and its secret files.
fn unstarted() -> (tempfile::TempDir, Value) {
    let secrets = tempfile::tempdir().unwrap();
    let url = secrets.path().join("database");
    fs::write(&url, "postgres://node@localhost/node").unwrap();
    fs::set_permissions(&url, PermissionsExt::from_mode(0o600)).unwrap();
    let document = full_profile(&minimal(&url), secrets.path());
    (secrets, document)
}

async fn bind<P: Publish>(
    config: &Config,
    publishers: [P; 2],
    clock: SharedClock,
) -> Result<Bound<P>, crate::Error> {
    let (approval, operator) = config.signed().unwrap();
    Bound::bind(approval, operator, publishers, clock).await
}

/// Bind the endpoints of `config` with publishers that record, and serve them.
async fn recording(config: &Config, clock: Arc<Manual>) -> (Tasks, Http, [Recorded; 2]) {
    let publishers = [Recorded::default(), Recorded::default()];
    let bound = bind(config, publishers.clone(), SharedClock(clock))
        .await
        .unwrap();
    let http = Http(bound.addresses());
    (bound.serve(), http, publishers)
}

#[tokio::test]
async fn a_request_the_endpoint_refuses_publishes_nothing() {
    let (secrets, mut document) = unstarted();
    for (endpoint, name, tag, role) in [
        ("approval", "desk", APPROVALS_DESK, "approve_order"),
        ("operator", "desk", OPERATORS_DESK, "halt_cancel"),
    ] {
        credential(
            &mut document,
            secrets.path(),
            endpoint,
            name,
            tag,
            role,
            &account(),
        );
    }
    let clock = Arc::new(Manual(AtomicI64::new(NOW)));
    let (_tasks, http, published) = recording(&load(&document), clock.clone()).await;
    let node = json!({"scope": "node"});
    let halt = Command::Halt {
        scope: OperatorScope::Node,
    };
    let narrow = Command::Halt {
        scope: OperatorScope::Account(contracts::AccountScope {
            venue: VenueId::new("XNAS").unwrap(),
            account: AccountId::new("main").unwrap(),
        }),
    };
    // The endpoint, its first credential, the narrow one, and what each signs.
    let endpoints = [
        (
            To::Approvals,
            ("approval", APPROVER),
            APPROVALS_DESK,
            Box::new(|id: &str, scope: bool, nonce| {
                decision(id, &if scope { node.clone() } else { account() }, nonce)
            }) as Box<dyn Fn(&str, bool, u32) -> Value>,
        ),
        (
            To::Operators,
            ("operator", OPERATOR),
            OPERATORS_DESK,
            Box::new(|id: &str, scope: bool, nonce| command(id, if scope { &halt } else { &narrow }, nonce)),
        ),
    ];
    for ((to, (name, seed), desk, request), published) in endpoints.into_iter().zip(&published) {
        let signed = request("id-1", true, 1);
        let changed = request("id-2", true, 1);
        assert_eq!(http.send(to, name, seed, &signed, &changed).await, 401);
        // Older than `max_age` by the node's clock.
        let mut stale = request("id-1", true, 2);
        stale["signed_at_ms"] = json!(NOW_MS - 60_001);
        assert_eq!(http.post(to, name, seed, &stale).await, 401);
        // The credential of one account may not name the node.
        assert_eq!(http.post(to, "desk", desk, &request("id-1", true, 3)).await, 401);
        assert_eq!(published.count(), 0);

        // The same requests are good when nothing is wrong with them.
        assert_eq!(http.post(to, name, seed, &signed).await, 200);
        assert_eq!(http.post(to, "desk", desk, &request("id-1", false, 3)).await, 200);
        assert_eq!(published.count(), 2);
        // Its nonce is spent, whatever it now says.
        assert_eq!(http.post(to, name, seed, &request("id-3", true, 1)).await, 401);
        assert_eq!(published.count(), 2);
    }
    // The age follows the node's clock: what was fresh is now too old.
    clock.0.store(NOW + 60_001_000_000, Ordering::SeqCst);
    let late = decision("id-4", &account(), 4);
    assert_eq!(http.post(To::Approvals, "approval", APPROVER, &late).await, 401);
    assert_eq!(published[0].count(), 2);
}

#[tokio::test]
async fn a_broker_or_a_listener_that_fails_names_its_setting() {
    let (_secrets, mut document) = unstarted();
    document["approval"]["broker"]["urls"] = json!(["nats://127.0.0.1:1"]);
    let config = load(&document);
    let connect = || async {
        let (approval, operator) = config.signed().unwrap();
        let clock = SharedClock(Arc::new(clock::RealClock::new()));
        let error = Bound::connect(approval, operator, clock).await.err().unwrap();
        error.to_string()
    };
    assert_eq!(connect().await, "cannot connect to approval.broker.urls");
    // Held to the rules of the other secret files at the connection too.
    let secret = document["approval"]["broker"]["secret_file"].as_str().unwrap();
    fs::set_permissions(secret, PermissionsExt::from_mode(0o644)).unwrap();
    assert_eq!(
        connect().await,
        "missing, empty or unprotected secret for approval.broker.secret_file"
    );
    fs::set_permissions(secret, PermissionsExt::from_mode(0o600)).unwrap();

    for (endpoint, ip) in [("approval", "127.0.0.1"), ("operator", "127.0.0.2")] {
        let taken = TcpListener::bind(format!("{ip}:0")).await.unwrap();
        let mut document = document.clone();
        document[endpoint]["listen"] = json!(taken.local_addr().unwrap().to_string());
        let publishers = [Recorded::default(), Recorded::default()];
        let clock = SharedClock(Arc::new(clock::RealClock::new()));
        let error = bind(&load(&document), publishers, clock).await.err().unwrap();
        assert_eq!(error.to_string(), format!("cannot listen on {endpoint}.listen"));
    }
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn one_ended_endpoint_stops_the_node_and_a_shutdown_closes_both() {
    let (db, _secrets, mut data) = data_only().await;
    // A node is ready with a session and a data source that stays alive.
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("session.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    data["session"]["endpoint"] = json!(socket);
    let now = clock::RealClock::new().now();
    let end = now.plus(Duration::from_secs(86_400)).unix_nanos();
    let calendar = &mut data["node"]["calendars"][0];
    calendar["coverage"]["end"] = json!(end);
    calendar["schedules"][0]["bars"] = json!([{"start": now.unix_nanos(), "end": end}]);
    let (_keys, full) = unstarted();
    let full = load(&full);
    let start = || crate::start_with_poster(load(&data), vec![], Accept);
    let clock = Arc::new(Manual(AtomicI64::new(NOW)));
    let requests = [
        (
            To::Approvals,
            "approval",
            APPROVER,
            decision("id-1", &account(), 1),
        ),
        (
            To::Operators,
            "operator",
            OPERATOR,
            command("id-1", &release_startup(), 1),
        ),
    ];

    for lost in [0, 1] {
        let kept = 1 - lost;
        let mut running = start().await.unwrap();
        let (tasks, http, _) = recording(&full, clock.clone()).await;
        let endpoint = tasks.aborts[lost].clone();
        running.endpoints = tasks;
        let mut status = running.status();
        let mut run = std::pin::pin!(running.run_until(std::future::pending()));
        let ready = async {
            let peer = logon::accept(&listener).await;
            status.wait_for(crate::Status::ready).await.unwrap();
            peer
        };
        let _peer = tokio::select! {
            ended = &mut run => panic!("{ended:?}"),
            peer = tokio::time::timeout(LIMIT, ready) => peer.unwrap(),
        };

        // The run is not polled here, so the node cannot yet have seen the loss.
        endpoint.abort();
        while !endpoint.is_finished() {
            tokio::task::yield_now().await;
        }
        assert!(TcpStream::connect(http.0[lost]).await.is_err());
        let (to, name, seed, body) = &requests[kept];
        assert_eq!(http.post(*to, name, *seed, body).await, 200);
        assert!(status.borrow().ready());

        let ended = tokio::time::timeout(LIMIT, run)
            .await
            .expect("one ended endpoint stops the node");
        assert!(matches!(ended, Err(crate::Error::TaskEnded)), "{ended:?}");
        assert!(status.borrow().stopping);
        assert!(!status.borrow().ready());
        assert!(TcpStream::connect(http.0[kept]).await.is_err());
    }

    let mut running = start().await.unwrap();
    let (tasks, Http(addresses), _) = recording(&full, clock).await;
    running.endpoints = tasks;
    let mut status = running.status();
    let stop = async {
        status.wait_for(|status| status.started).await.unwrap();
        for address in addresses {
            TcpStream::connect(address).await.unwrap();
        }
    };
    running.run_until(stop).await.unwrap();
    for address in addresses {
        assert!(TcpStream::connect(address).await.is_err());
    }
    db.close().await;
}

/// A node over JetStream and PostgreSQL with its endpoints, connected and bound as it does.
async fn serving(node: &Node<Jet>) -> (Tasks, Http) {
    let config = node.config();
    let (approval, operator) = config.signed().unwrap();
    let clock = SharedClock(node.clock.clone());
    let bound = Bound::connect(approval, operator, clock).await.unwrap();
    let http = Http(bound.addresses());
    (bound.serve(), http)
}

fn refusals(turns: &[DurableTurn<CommandData>]) -> Vec<OperatorRefusal> {
    turns
        .iter()
        .flat_map(|turn| turn.outputs())
        .filter_map(|output| match output.payload() {
            OutputData::Fact(Fact::OperatorRefused { refusal, .. }) => Some(*refusal),
            _ => None,
        })
        .collect()
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn without_the_publish_acknowledgement_there_is_no_http_success() {
    let mut node = Node::jetstream(30_000).await;
    let server = url::Url::parse(&node.stream.server).unwrap();
    let port = server.port().unwrap_or(4222);
    let link = Link::to(format!("{}:{port}", server.host_str().unwrap())).await;
    node.document["operator"]["broker"]["urls"] = json!([format!("nats://127.0.0.1:{}", link.port)]);
    node.document["operator"]["publish_timeout"] = json!(500);
    let mut driver = node.start().await;
    run(&mut driver, &mut Sources::default()).await;
    let (_tasks, http) = serving(&node).await;
    let before = journal(&node, &mut driver).await.len();
    let holds = held(&driver);

    link.lose_replies();
    let halt = command(
        "halt-1",
        &Command::Halt {
            scope: OperatorScope::Node,
        },
        1,
    );
    assert_eq!(http.post(To::Operators, "operator", OPERATOR, &halt).await, 503);
    // The exchange itself is in no turn and changes nothing.
    assert_eq!(journal(&node, &mut driver).await.len(), before);
    assert_eq!(held(&driver), holds);

    // The broker stored it all the same: 503 says only that this was not confirmed.
    settle(&mut driver, 1).await;
    let turns = journal(&node, &mut driver).await;
    assert!(matches!(
        external(&turns[before..]).as_slice(),
        [(OPERATORS, Input::Operator(_))]
    ));
    assert_eq!(held(&driver).len(), holds.len() + 1);
    driver.runner.into_journal().close().await.unwrap();
    node.close().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_decision_delivered_twice_has_one_effect() {
    let mut node = Node::jetstream(3_000).await;
    let driver = node.start().await;
    let (mut driver, request) = node.awaiting_approval(driver).await;
    let (_tasks, http) = serving(&node).await;
    let before = journal(&node, &mut driver).await.len();
    let receipts = node.count("inbox_receipt").await;
    let acknowledged = outcomes(&mut driver).len();
    let (_, floor) = node.consumer().await;

    // The first acknowledgement is lost, so the broker delivers the decision again.
    node.stream.refused.store(1, Ordering::SeqCst);
    let body = decision(request.request_id.as_str(), &account(), 1);
    assert_eq!(http.post(To::Approvals, "approval", APPROVER, &body).await, 200);
    settle(&mut driver, acknowledged + 2).await;

    let turns = journal(&node, &mut driver).await;
    let added = &turns[before..];
    assert!(matches!(
        external(added).as_slice(),
        [(APPROVALS, Input::Approval(_))]
    ));
    let commands = added
        .iter()
        .flat_map(|turn| turn.outputs())
        .filter(|output| matches!(output.payload(), OutputData::Command(_)));
    assert_eq!(commands.count(), 1);
    assert_eq!(node.count("inbox_receipt").await, receipts + 1);
    assert_eq!(node.consumer().await, (0, floor + 1));
    // Shadow delivery records the one command as never sent.
    assert_eq!(order_status(&driver), Some(orders::Status::NeverSent));
    driver.runner.into_journal().close().await.unwrap();
    node.close().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_late_release_and_one_without_the_role_are_refused() {
    let mut node = Node::jetstream(30_000).await;
    credential(
        &mut node.document,
        node.secrets.path(),
        "operator",
        "halter",
        HALTER,
        "halt_cancel",
        &json!({"scope": "node"}),
    );
    let mut driver = node.start().await;
    run(&mut driver, &mut Sources::default()).await;
    let (_tasks, http) = serving(&node).await;
    let holds = held(&driver);
    assert!(
        holds.iter().any(|(reason, _)| *reason == Reason::Startup),
        "{holds:?}"
    );

    let body = command("release-1", &release_startup(), 1);
    assert_eq!(http.post(To::Operators, "halter", HALTER, &body).await, 200);
    let before = journal(&node, &mut driver).await.len();
    settle(&mut driver, 1).await;
    let turns = journal(&node, &mut driver).await;
    assert_eq!(
        refusals(&turns[before..]),
        [OperatorRefusal::MissingRole(RequiredRole::ReleaseHold)]
    );
    assert_eq!(held(&driver), holds);

    let body = command("release-2", &release_startup(), 2);
    assert_eq!(http.post(To::Operators, "operator", OPERATOR, &body).await, 200);
    // It reaches the node after it has expired.
    node.clock.0.store(NOW + 31_000_000_000, Ordering::SeqCst);
    let before = turns.len();
    settle(&mut driver, 2).await;
    let turns = journal(&node, &mut driver).await;
    assert_eq!(refusals(&turns[before..]), [OperatorRefusal::Expired]);
    assert_eq!(held(&driver), holds);
    driver.runner.into_journal().close().await.unwrap();
    node.close().await;
}

/// The README's query for the requests that wait for approval.
fn pending_query() -> &'static str {
    include_str!("../README.md")
        .split("```sql\n")
        .skip(1)
        .filter_map(|block| block.split_once("```").map(|(sql, _)| sql))
        .find(|sql| sql.contains("projection_audit"))
        .expect("the query in the README")
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn the_readme_query_gives_what_a_decision_names() {
    let node = Node::jetstream(30_000).await;
    let driver = node.start().await;
    let (mut driver, request) = node.awaiting_approval(driver).await;
    let (_tasks, http) = serving(&node).await;
    let settings = serde_json::from_value(node.document["projections-postgres"].clone()).unwrap();
    let runtime = node.config().drive().unwrap().0;
    let audit = || async {
        PgConnection::connect(node.db.url("audit").as_str())
            .await
            .unwrap()
    };
    let codec = Codec::new(runtime.limits);
    let mut projector = AuditProjector::open(audit().await, codec, runtime.stream, settings)
        .await
        .unwrap();
    let mut reader = audit().await;
    let stream: [u8; 16] = serde_json::from_value(node.document["node"]["stream"].clone()).unwrap();
    projector.catch_up().await.unwrap();

    let pending = sqlx::query(pending_query())
        .bind(stream.as_slice())
        .fetch_all(&mut reader)
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    let id: String = pending[0].get("request_id");
    assert_eq!(id, request.request_id.as_str());
    let scope: Value = pending[0].get::<sqlx::types::Json<Value>, _>("scope").0;
    assert_eq!(scope, account());
    let terms: Value = pending[0].get::<sqlx::types::Json<Value>, _>("terms").0;
    assert_eq!(
        (
            &terms["instrument"],
            &terms["side"],
            &terms["quantity"],
            &terms["limit"]
        ),
        (&json!("ACME"), &json!("buy"), &json!("10"), &json!("10"))
    );
    assert_eq!(
        pending[0].get::<i64, _>("expires_at_ns"),
        request.expires_at.unix_nanos()
    );

    // A decision made from the row is one the node takes, and the request then leaves the list.
    let body = decision(&id, &scope, 1);
    assert_eq!(http.post(To::Approvals, "approval", APPROVER, &body).await, 200);
    let acknowledged = outcomes(&mut driver).len();
    settle(&mut driver, acknowledged + 1).await;
    projector.catch_up().await.unwrap();
    let pending = sqlx::query(pending_query())
        .bind(stream.as_slice())
        .fetch_all(&mut reader)
        .await
        .unwrap();
    assert!(pending.is_empty());
    driver.runner.into_journal().close().await.unwrap();
    node.close().await;
}

/// The README's query turns each kind of scope, as the audit projection writes it, into the
/// form a signed request names.
#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn the_readme_query_names_every_kind_of_scope() {
    let (db, _secrets, document) = data_only().await;
    let config = load(&document);
    let runtime = config.drive().unwrap().0;
    let scopes = [
        (Scope::Node, json!({"scope": "node"})),
        (
            Scope::Account(orders::Scope::new("XNAS", "main").unwrap()),
            account(),
        ),
        (
            Scope::Strategy(StrategyTag(1)),
            json!({"scope": "strategy", "strategy": 1}),
        ),
        (
            Scope::Instrument(InstrumentId::new("ACME").unwrap()),
            json!({"scope": "instrument", "instrument": "ACME"}),
        ),
    ];

    let input = Record::input(
        runtime.stream,
        RecordSeq::FIRST,
        Timestamp::from_unix_nanos(NOW),
        runtime.source,
        None,
        InputData(Input::Lifecycle(LifecycleInput::Start)),
    )
    .unwrap();
    let outputs = (0..)
        .zip(&scopes)
        .map(|(index, (scope, _))| {
            let fact = ApprovalFact {
                request_id: CommandId::new(format!("request-{index}")).unwrap(),
                scope: *scope,
                order: None,
                status: ApprovalStatus::Pending,
                epoch: 1,
                expires_at: Timestamp::from_unix_nanos(NOW + 1),
            };
            let payload = OutputData::Fact(Fact::Approval(fact));
            Record::output(&input, index, runtime.source, payload).unwrap()
        })
        .collect();
    let turn: DurableTurn<CommandData> =
        Turn::new(runtime.manifest, input, outputs, Disposition::Applied).unwrap();
    let writer = crate::store::connect(&config).await.unwrap();
    let mut journal = crate::store::open(writer, &config, Codec::new(runtime.limits))
        .await
        .unwrap();
    journal
        .append(Append {
            expected_end: RecordSeq::BEFORE_FIRST,
            turns: &[turn],
            obligations: &[],
        })
        .await
        .unwrap();

    let audit = || async { PgConnection::connect(db.url("audit").as_str()).await.unwrap() };
    let settings = serde_json::from_value(document["projections-postgres"].clone()).unwrap();
    let codec = Codec::new(runtime.limits);
    AuditProjector::open(audit().await, codec, runtime.stream, settings)
        .await
        .unwrap()
        .catch_up()
        .await
        .unwrap();
    let stream: [u8; 16] = serde_json::from_value(document["node"]["stream"].clone()).unwrap();
    let rows = sqlx::query(pending_query())
        .bind(stream.as_slice())
        .fetch_all(&mut audit().await)
        .await
        .unwrap();
    let named: Vec<Value> = rows
        .iter()
        .map(|row| row.get::<sqlx::types::Json<Value>, _>("scope").0)
        .collect();
    assert_eq!(named, scopes.map(|(_, named)| named));
    journal.close().await.unwrap();
    db.close().await;
}
