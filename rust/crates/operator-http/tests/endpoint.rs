//! Signed commands against the endpoint, with a made-up operator and a broker that records.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "a test fails by panicking"
)]

use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use clock::{Clock, Timestamp};
use contracts::{Envelope, Event, EventId, Subject};
use inbox::PoisonReason;
use node::{Code, Engine, Input, OperatorCommand, PrincipalTag, Reason, Scope, SourceTag};
use operator_http::{ConfigError, Endpoint, Publish, PublishError, Refused, Settings, operator_input};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

const NOW_MS: i64 = 1_700_000_000_000;
const OPERATORS: SourceTag = SourceTag::new(8);

struct Fixed;
impl Clock for Fixed {
    fn now(&self) -> Timestamp {
        Timestamp::from_unix_nanos(NOW_MS * 1_000_000)
    }
}

const STORES: u8 = 0;
const FAILS: u8 = 1;
const HANGS: u8 = 2;

struct Broker {
    published: mpsc::UnboundedSender<Vec<u8>>,
    does: Arc<AtomicU8>,
}

impl Publish for Broker {
    async fn publish(&self, subject: &Subject, _: &EventId, payload: Vec<u8>) -> Result<(), PublishError> {
        assert_eq!(subject.as_str(), "facts.operators");
        match self.does.load(Ordering::SeqCst) {
            STORES => {
                self.published.send(payload).unwrap();
                Ok(())
            }
            FAILS => Err(PublishError),
            _ => std::future::pending().await,
        }
    }
}

fn key(seed: u8) -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap()
}

/// `desk` (tag 1) may name one account, `lead` (tag 2) any scope.
struct Test {
    endpoint: Endpoint<Broker, Fixed>,
    published: mpsc::UnboundedReceiver<Vec<u8>>,
    does: Arc<AtomicU8>,
    _keys: tempfile::TempDir,
}

fn start() -> Test {
    let keys = tempfile::tempdir().unwrap();
    let file = |name: &str, seed| {
        let path = keys.path().join(name);
        std::fs::write(&path, STANDARD.encode(key(seed).public_key())).unwrap();
        // Whatever the umask: a key file others can write is refused.
        std::fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        path.to_str().unwrap().to_owned()
    };
    let settings: Settings = serde_json::from_value(json!({
        "listen": "127.0.0.1:0",
        "principals": [
            {"name": "desk", "key_file": file("desk", 1), "principal_tag": 1,
             "scopes": [{"scope": "account", "venue": "V1", "account": "ACC-0001"}]},
            {"name": "lead", "key_file": file("lead", 2), "principal_tag": 2,
             "scopes": [{"scope": "node"}]},
        ],
        "publisher": "operators",
        "subject": "facts.operators",
        "broker": {"urls": ["nats://127.0.0.1:4222"]},
        "publish_timeout": 50,
    }))
    .unwrap();
    let (to, published) = mpsc::unbounded_channel();
    let does = Arc::new(AtomicU8::new(STORES));
    let broker = Broker {
        published: to,
        does: Arc::clone(&does),
    };
    Test {
        endpoint: Endpoint::new(&settings, broker, Fixed).unwrap(),
        published,
        does,
        _keys: keys,
    }
}

fn account_scope() -> Value {
    json!({"account": {"venue": "V1", "account": "ACC-0001"}})
}

fn request_of(nonce: u32, command: Value) -> Value {
    json!({
        "version": 1,
        "command_id": "op-1",
        "nonce": format!("nonce-{nonce:016}"),
        "signed_at_ms": NOW_MS - 1_000,
        "expires_at_ms": NOW_MS + 30_000,
        "command": command,
    })
}

fn request(nonce: u32) -> Value {
    request_of(nonce, json!({"halt": {"scope": account_scope()}}))
}

fn with(mut request: Value, field: &str, value: Value) -> Value {
    request[field] = value;
    request
}

fn signed(seed: u8, request: &Value) -> (Vec<u8>, Vec<u8>) {
    let body = request.to_string().into_bytes();
    (key(seed).sign(&body).as_ref().to_vec(), body)
}

impl Test {
    async fn submit(&self, credential: &str, seed: u8, request: &Value) -> Result<EventId, Refused> {
        let (signature, body) = signed(seed, request);
        self.endpoint.submit(credential, &signature, &body).await
    }

    fn envelope(&mut self) -> Envelope {
        Envelope::decode(&self.published.try_recv().unwrap()).unwrap()
    }

    /// The node's input for the command `lead` signed.
    async fn input(&mut self, nonce: u32, command: Value) -> Input {
        let id = self.submit("lead", 2, &request_of(nonce, command)).await.unwrap();
        let envelope = self.envelope();
        assert_eq!(envelope.id, id);
        assert_eq!(envelope.source.as_str(), "operators");
        operator_input(OPERATORS, OPERATORS, &envelope).unwrap()
    }
}

fn account() -> orders::Scope {
    orders::Scope::new("V1", "ACC-0001").unwrap()
}

#[tokio::test]
async fn each_command_reaches_the_node_as_the_input_it_names() {
    let mut test = start();
    let account_scope = account_scope();
    let order = ids::ClientOrderId::new("ord-1").unwrap();
    let command_id = ids::CommandId::new("op-1").unwrap();
    let release = json!({"release_hold": {
        "source": "controls", "scope": "node", "reason": {"finding": {"control": 7, "number": null}}
    }});
    let cases = [
        (
            json!({"halt": {"scope": account_scope}}),
            OperatorCommand::Halt {
                scope: Scope::Account(account()),
            },
        ),
        (
            json!({"kill": {"scope": {"strategy": 3}}}),
            OperatorCommand::Kill {
                scope: Scope::Strategy(ids::StrategyTag(3)),
            },
        ),
        (
            json!({"cancel": {"client_order_id": "ord-1"}}),
            OperatorCommand::Cancel {
                client_order_id: order,
            },
        ),
        (
            json!({"reconcile": {"scope": {"venue": "V1", "account": "ACC-0001"}}}),
            OperatorCommand::Reconcile { scope: account() },
        ),
        (
            release,
            OperatorCommand::ReleaseHold {
                source: Engine::Controls,
                scope: Scope::Node,
                reason: Reason::Finding {
                    control: 7,
                    number: None,
                },
            },
        ),
        (
            json!({"release_hold": {"source": "kernel", "scope": "node", "reason": {"fault": "capacity_reached"}}}),
            OperatorCommand::ReleaseHold {
                source: Engine::Kernel,
                scope: Scope::Node,
                reason: Reason::Fault(Code::CapacityReached),
            },
        ),
    ];
    for (nonce, (command, expected)) in (1..).zip(cases) {
        let Input::Operator(input) = test.input(nonce, command.clone()).await else {
            panic!("not an operator input: {command}");
        };
        // The request's expiry goes to the node, which refuses the command from then on.
        assert_eq!(
            input.expires_at,
            Timestamp::from_unix_millis(NOW_MS + 30_000),
            "{command}"
        );
        // The principal is the credential's, whatever the request says.
        assert_eq!(
            (input.command_id, input.principal, input.command),
            (command_id, PrincipalTag(2), expected),
            "{command}"
        );
    }
}

#[tokio::test]
async fn only_the_endpoints_publisher_commands_the_node() {
    let mut test = start();
    test.submit("desk", 1, &request(1)).await.unwrap();
    let envelope = test.envelope();
    assert_eq!(
        operator_input(OPERATORS, SourceTag::new(7), &envelope),
        Err(PoisonReason::UnknownType)
    );
    let other = Envelope {
        event: Event::GatewayLoginChanged(contracts::GatewayLoginChanged {
            state: contracts::LoginState::LoggedIn,
        }),
        ..envelope.clone()
    };
    assert_eq!(
        operator_input(OPERATORS, OPERATORS, &other),
        Err(PoisonReason::UnknownType)
    );
    // A name the node does not know is not read with a default.
    let mut unknown = envelope;
    if let Event::OperatorCommand(commanded) = &mut unknown.event {
        commanded.command = contracts::OperatorCommand::ReleaseHold {
            source: contracts::HoldSource::Kernel,
            scope: contracts::OperatorScope::Node,
            reason: contracts::HoldReason::Fault("no_such_code".to_owned()),
        };
    }
    assert_eq!(
        operator_input(OPERATORS, OPERATORS, &unknown),
        Err(PoisonReason::Undecodable)
    );
}

#[tokio::test]
async fn every_refusal_of_a_request_reads_the_same() {
    let mut test = start();
    let refused = |credential: &'static str, seed: u8, request: Value| (credential, seed, request);
    let release =
        |scope: Value| json!({"release_hold": {"source": "risk", "scope": scope, "reason": "startup"}});
    let cases = [
        // Unauthenticated: an unknown credential, and another's key.
        refused("nobody", 1, request(1)),
        refused("desk", 3, request(2)),
        refused("desk", 2, request(3)),
        // Expired, too old, signed too far ahead.
        refused("desk", 1, with(request(4), "expires_at_ms", json!(NOW_MS))),
        refused(
            "desk",
            1,
            with(request(5), "signed_at_ms", json!(NOW_MS - 60_001)),
        ),
        refused("desk", 1, with(request(6), "signed_at_ms", json!(NOW_MS + 5_001))),
        // A scope that is not the credential's, in each command that names one.
        refused("desk", 1, request_of(7, json!({"halt": {"scope": "node"}}))),
        refused(
            "desk",
            1,
            request_of(
                8,
                json!({"kill": {"scope": {"account": {"venue": "V1", "account": "ACC-0002"}}}}),
            ),
        ),
        refused(
            "desk",
            1,
            request_of(
                9,
                json!({"reconcile": {"scope": {"venue": "V1", "account": "ACC-0002"}}}),
            ),
        ),
        refused("desk", 1, request_of(10, release(json!("node")))),
        refused("desk", 1, request_of(11, release(json!({"strategy": 1})))),
        // Not the request this version reads, or a command the node cannot read.
        refused("desk", 1, with(request(12), "version", json!(2))),
        refused("desk", 1, with(request(13), "principal", json!(2))),
        refused("desk", 1, with(request(14), "nonce", json!("short"))),
        refused("desk", 1, request_of(15, json!({"flatten": {"scope": "node"}}))),
        refused(
            "desk",
            1,
            request_of(16, json!({"halt": {"scope": "node", "extra": 1}})),
        ),
        refused(
            "lead",
            2,
            request_of(
                17,
                json!({"release_hold": {"source": "risk", "scope": "node", "reason": {"fault": "no_such_code"}}}),
            ),
        ),
    ];
    for (credential, seed, request) in cases {
        assert_eq!(
            test.submit(credential, seed, &request).await,
            Err(Refused::Unauthorised),
            "{credential} {request}"
        );
    }
    // A body changed after signing.
    let (signature, _) = signed(1, &request(18));
    let (_, other) = signed(1, &request_of(18, json!({"kill": {"scope": account_scope()}})));
    assert_eq!(
        test.endpoint.submit("desk", &signature, &other).await,
        Err(Refused::Unauthorised)
    );
    assert!(test.published.try_recv().is_err());

    // The limits themselves are accepted; a cancel names an order, which the node places; `node`
    // names any scope; and the release of a hold in the credential's own scope passes.
    test.submit(
        "desk",
        1,
        &with(request(19), "signed_at_ms", json!(NOW_MS - 60_000)),
    )
    .await
    .unwrap();
    test.submit(
        "desk",
        1,
        &with(request(20), "signed_at_ms", json!(NOW_MS + 5_000)),
    )
    .await
    .unwrap();
    test.submit(
        "desk",
        1,
        &request_of(21, json!({"cancel": {"client_order_id": "ord-1"}})),
    )
    .await
    .unwrap();
    test.submit("desk", 1, &request_of(22, release(account_scope())))
        .await
        .unwrap();
    // Inside its account, a credential scoped to one account may kill and reconcile too.
    test.submit(
        "desk",
        1,
        &request_of(24, json!({"kill": {"scope": account_scope()}})),
    )
    .await
    .unwrap();
    test.submit(
        "desk",
        1,
        &request_of(
            25,
            json!({"reconcile": {"scope": {"venue": "V1", "account": "ACC-0001"}}}),
        ),
    )
    .await
    .unwrap();
    test.submit("lead", 2, &request_of(23, release(json!("node"))))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_replay_is_refused_and_after_a_restart_is_the_same_delivery() {
    let mut test = start();
    test.submit("desk", 1, &request(1)).await.unwrap();
    assert_eq!(
        test.submit("desk", 1, &request(1)).await,
        Err(Refused::Unauthorised)
    );
    // A nonce is each credential's own.
    test.submit("lead", 2, &request(1)).await.unwrap();

    let mut restarted = start();
    restarted.submit("desk", 1, &request(1)).await.unwrap();
    // The same id and bytes, which the inbox admits once.
    assert_eq!(
        restarted.published.try_recv().unwrap(),
        test.published.try_recv().unwrap()
    );
}

#[tokio::test]
async fn a_command_signed_again_is_another_delivery() {
    let mut test = start();
    let first = test.submit("desk", 1, &request(1)).await.unwrap();
    // The same command with a new nonce and a new signing time.
    let again = with(request(2), "signed_at_ms", json!(NOW_MS - 500));
    let second = test.submit("desk", 1, &again).await.unwrap();
    assert_ne!(first, second);
    let (first, second) = (test.envelope(), test.envelope());
    assert_ne!(first.id, second.id);
    assert_eq!(first.event, second.event);
}

#[tokio::test]
async fn one_credential_filling_its_nonces_does_not_hold_another_back() {
    let test = start();
    let mut sent = 0;
    // Every nonce stays remembered for the age limit; the clock does not move.
    let refused = loop {
        sent += 1;
        match test.submit("desk", 1, &request(sent)).await {
            Ok(_) => continue,
            Err(refused) => break refused,
        }
    };
    assert_eq!((refused, sent), (Refused::Busy, 4097));
    assert_eq!(
        test.submit("desk", 1, &request(1)).await,
        Err(Refused::Unauthorised)
    );
    // The other credential still gives a halt or a kill.
    test.submit("lead", 2, &request_of(1, json!({"kill": {"scope": "node"}})))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_listener_off_loopback_is_refused() {
    let test = start();
    let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
    assert_eq!(
        test.endpoint.serve(listener, std::future::pending()).await,
        Err(ConfigError::PlaintextNotLoopback)
    );
}

#[tokio::test]
async fn what_the_broker_does_not_confirm_is_never_ok() {
    let mut test = start();
    for (nonce, does) in [(1, FAILS), (2, HANGS)] {
        test.does.store(does, Ordering::SeqCst);
        assert_eq!(
            test.submit("desk", 1, &request(nonce)).await,
            Err(Refused::NotPublished)
        );
    }
    test.does.store(STORES, Ordering::SeqCst);
    // The request is spent; a new one goes through.
    assert_eq!(
        test.submit("desk", 1, &request(1)).await,
        Err(Refused::Unauthorised)
    );
    test.submit("desk", 1, &request(3)).await.unwrap();
    test.envelope();
}

async fn send(address: std::net::SocketAddr, line: &str, headers: &str, body: &[u8]) -> (u16, Value) {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let head = format!(
        "{line} HTTP/1.1\r\nHost: localhost\r\n{headers}Content-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    // The server may answer and close before a refused body is sent.
    let _ = stream.write_all(body).await;
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer).await;
    let answer = String::from_utf8(answer).unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, serde_json::from_str(body).unwrap())
}

#[tokio::test]
async fn over_http_a_command_is_published_or_refused_alike() {
    let mut test = start();
    let listener = TcpListener::bind(test.endpoint.listen()).await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let does = Arc::clone(&test.does);
    let client = async {
        let (signature, body) = signed(1, &request(1));
        let headers = format!(
            "operator-credential: desk\r\noperator-signature: {}\r\n",
            STANDARD.encode(&signature)
        );
        let (status, answer) = send(address, "POST /commands", &headers, &body).await;
        assert_eq!(status, 200);
        let id = answer["id"].as_str().unwrap().to_owned();

        let unauthorised = (401, json!({"error": "unauthorised"}));
        // A replay, no headers, a signature that is not base64, and a body over the limit.
        assert_eq!(
            send(address, "POST /commands", &headers, &body).await,
            unauthorised
        );
        assert_eq!(send(address, "POST /commands", "", &body).await, unauthorised);
        let broken = "operator-credential: desk\r\noperator-signature: ???\r\n";
        assert_eq!(send(address, "POST /commands", broken, &body).await, unauthorised);
        assert_eq!(
            send(address, "POST /commands", &headers, &[b' '; 5_000]).await,
            unauthorised
        );
        assert_eq!(send(address, "GET /commands", &headers, b"").await.0, 404);
        assert_eq!(send(address, "POST /approvals", &headers, &body).await.0, 404);

        // The broker does not confirm.
        does.store(FAILS, Ordering::SeqCst);
        let (signature, body) = signed(1, &request(2));
        let headers = format!(
            "operator-credential: desk\r\noperator-signature: {}\r\n",
            STANDARD.encode(&signature)
        );
        assert_eq!(
            send(address, "POST /commands", &headers, &body).await,
            (503, json!({"error": "not published"}))
        );
        stop.send(()).unwrap();
        id
    };
    let server = test.endpoint.serve(listener, async {
        let _ = stopped.await;
    });
    let (served, id) = tokio::join!(server, client);
    served.unwrap();
    let envelope = Envelope::decode(&test.published.try_recv().unwrap()).unwrap();
    assert_eq!(envelope.id.as_str(), id);
    assert!(test.published.try_recv().is_err());
}
