//! Signed requests against the endpoint, with a made-up operator and a broker that records.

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

use approval_http::{ConfigError, Endpoint, Publish, PublishError, Refused, Settings, approval_input};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use clock::{Clock, Timestamp};
use contracts::{Envelope, Event, EventId, Subject};
use inbox::PoisonReason;
use node::{Input, PrincipalTag, Scope, SourceTag};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

const NOW_MS: i64 = 1_700_000_000_000;
const APPROVALS: SourceTag = SourceTag::new(9);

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
        assert_eq!(subject.as_str(), "facts.approvals");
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

/// `desk` may name one account, `lead` any scope.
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
        "publisher": "approvals",
        "subject": "facts.approvals",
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

fn request(nonce: u32) -> Value {
    json!({
        "version": 1,
        "request_id": "approval-1",
        "approved": true,
        "scope": {"scope": "account", "venue": "V1", "account": "ACC-0001"},
        "nonce": format!("nonce-{nonce:016}"),
        "signed_at_ms": NOW_MS - 1_000,
        "expires_at_ms": NOW_MS + 30_000,
    })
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
}

fn expiry(envelope: &Envelope) -> i64 {
    match &envelope.event {
        Event::ApprovalDecided(decided) => decided.expires_at_ns,
        other => panic!("not an approval: {other:?}"),
    }
}

#[tokio::test]
async fn a_signed_request_becomes_the_node_input_of_its_decision() {
    let mut test = start();
    let id = test.submit("desk", 1, &request(1)).await.unwrap();
    let envelope = test.envelope();
    assert_eq!(envelope.id, id);
    assert_eq!(envelope.source.as_str(), "approvals");
    let Ok(Input::Approval(approval)) = approval_input(APPROVALS, APPROVALS, &envelope) else {
        panic!("not an approval input");
    };
    assert_eq!(approval.request_id.to_string(), "approval-1");
    assert!(approval.approved);
    assert_eq!(approval.principal, PrincipalTag(1));
    assert_eq!(
        approval.scope,
        Scope::Account(orders::Scope::new("V1", "ACC-0001").unwrap())
    );
    // `approval.validity` after the signing, as the request states no time.
    assert_eq!(
        approval.expires_at,
        Timestamp::from_unix_nanos((NOW_MS - 1_000 + 300_000) * 1_000_000)
    );
    // Only the endpoint's publisher may approve.
    assert_eq!(
        approval_input(APPROVALS, SourceTag::new(7), &envelope),
        Err(PoisonReason::UnknownType)
    );
}

#[tokio::test]
async fn the_decision_may_outlive_the_age_limit_of_its_request() {
    let mut test = start();
    // An hour, where a signed request is accepted for a minute (`approval.max_age`).
    let until = NOW_MS + 3_600_000;
    let stated = with(request(1), "valid_until_ms", json!(until));
    test.submit("desk", 1, &stated).await.unwrap();
    assert_eq!(expiry(&test.envelope()), until * 1_000_000);
}

#[tokio::test]
async fn every_refusal_of_a_request_reads_the_same() {
    let mut test = start();
    let refused = |credential: &'static str, seed: u8, request: Value| (credential, seed, request);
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
        // A scope that is not the credential's: another account, and the node.
        refused(
            "desk",
            1,
            with(
                request(7),
                "scope",
                json!({"scope": "account", "venue": "V1", "account": "ACC-0002"}),
            ),
        ),
        refused("desk", 1, with(request(8), "scope", json!({"scope": "node"}))),
        // Not the request this version reads.
        refused("desk", 1, with(request(9), "version", json!(2))),
        refused("desk", 1, with(request(10), "principal", json!(2))),
        refused(
            "desk",
            1,
            with(request(11), "scope", json!({"scope": "node", "venue": "V1"})),
        ),
        refused("desk", 1, with(request(12), "nonce", json!("short"))),
    ];
    for (credential, seed, request) in cases {
        assert_eq!(
            test.submit(credential, seed, &request).await,
            Err(Refused::Unauthorised),
            "{credential} {request}"
        );
    }
    // A body changed after signing.
    let (signature, _) = signed(1, &request(13));
    let (_, other) = signed(1, &with(request(13), "approved", json!(false)));
    assert_eq!(
        test.endpoint.submit("desk", &signature, &other).await,
        Err(Refused::Unauthorised)
    );
    assert!(test.published.try_recv().is_err());

    // The limits themselves are accepted, and `node` names any scope.
    let oldest = with(request(14), "signed_at_ms", json!(NOW_MS - 60_000));
    test.submit("desk", 1, &oldest).await.unwrap();
    let ahead = with(request(15), "signed_at_ms", json!(NOW_MS + 5_000));
    test.submit("desk", 1, &ahead).await.unwrap();
    test.submit("lead", 2, &request(16)).await.unwrap();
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

#[tokio::test]
async fn nonces_are_bounded() {
    let test = start();
    for nonce in 0..4096 {
        test.submit("desk", 1, &request(nonce)).await.unwrap();
    }
    assert_eq!(test.submit("desk", 1, &request(4096)).await, Err(Refused::Busy));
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
async fn over_http_a_request_is_published_or_refused_alike() {
    let mut test = start();
    let listener = TcpListener::bind(test.endpoint.listen()).await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let client = async {
        let (signature, body) = signed(1, &request(1));
        let headers = format!(
            "approval-credential: desk\r\napproval-signature: {}\r\n",
            STANDARD.encode(&signature)
        );
        let (status, answer) = send(address, "POST /approvals", &headers, &body).await;
        assert_eq!(status, 200);
        let id = answer["id"].as_str().unwrap().to_owned();

        let unauthorised = (401, json!({"error": "unauthorised"}));
        // A replay, no headers, a signature that is not base64, and a body over the limit.
        assert_eq!(
            send(address, "POST /approvals", &headers, &body).await,
            unauthorised
        );
        assert_eq!(send(address, "POST /approvals", "", &body).await, unauthorised);
        let broken = "approval-credential: desk\r\napproval-signature: ???\r\n";
        assert_eq!(
            send(address, "POST /approvals", broken, &body).await,
            unauthorised
        );
        assert_eq!(
            send(address, "POST /approvals", &headers, &[b' '; 5_000]).await,
            unauthorised
        );
        assert_eq!(send(address, "GET /approvals", &headers, b"").await.0, 404);
        assert_eq!(send(address, "POST /other", &headers, &body).await.0, 404);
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
