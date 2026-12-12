#![allow(clippy::unwrap_used, reason = "a failed unwrap fails the test")]
#![allow(clippy::indexing_slicing, reason = "an index out of range fails the test")]
//! The destination against a local receiver: stable ids, the field allow-list, and failures.

use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::BodyExt;
use ids::{ClientOrderId, InstrumentId};
use journal::test_support::{PUBLISH, STREAM, append, codec, manifest, owed, pending, seq, turn};
use journal::{Capacity, Deliveries, MemoryStore, Progress, RecordSeq, StreamId};
use node::{Code, Correlation, Engine, Notice, Scope, Severity};
use notify_http::{ConfigError, MinSeverity, NoticeAt, Notifier, PostError, Posted, Settings, notice_id};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::task::JoinSet;

/// One request as the receiver parsed it.
struct Request {
    headers: hyper::HeaderMap,
    body: Vec<u8>,
}

type Seen = Arc<Mutex<Vec<Request>>>;

/// A local receiver. Dropping it stops it.
struct Receiver {
    url: String,
    seen: Seen,
    _tasks: JoinSet<()>,
}

/// Answers every request with `status` after `delay`, recording what hyper parsed.
async fn receiver(status: u16, delay: Duration) -> Receiver {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/notices", listener.local_addr().unwrap());
    let seen: Seen = Arc::default();
    let log = Arc::clone(&seen);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let mut connections = JoinSet::new();
        while let Ok((socket, _)) = listener.accept().await {
            let log = Arc::clone(&log);
            let service =
                hyper::service::service_fn(move |request: hyper::Request<hyper::body::Incoming>| {
                    let log = Arc::clone(&log);
                    async move {
                        let (parts, incoming) = request.into_parts();
                        let body = incoming.collect().await?.to_bytes().to_vec();
                        log.lock().await.push(Request {
                            headers: parts.headers,
                            body,
                        });
                        tokio::time::sleep(delay).await;
                        let reply = hyper::Response::builder()
                            .status(status)
                            .body(http_body_util::Empty::<hyper::body::Bytes>::new())
                            .unwrap();
                        Ok::<_, hyper::Error>(reply)
                    }
                });
            connections.spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(socket), service)
                    .await;
            });
        }
    });
    Receiver {
        url,
        seen,
        _tasks: tasks,
    }
}

fn settings(url: &str, timeout: u64, min_severity: MinSeverity) -> Settings {
    serde_json::from_value(serde_json::json!({
        "url": url, "timeout": timeout,
        "min_severity": match min_severity {
            MinSeverity::Info => "info",
            MinSeverity::Warning => "warning",
            MinSeverity::Critical => "critical",
        },
    }))
    .unwrap()
}

fn at(seq: u64) -> NoticeAt {
    NoticeAt {
        stream: StreamId::new([7; 16]),
        seq: RecordSeq::new(seq).unwrap(),
    }
}

fn notice(severity: Severity, scope: Scope) -> Notice {
    Notice {
        hold_reason: None,
        source: Engine::Risk,
        severity,
        code: Code::TimerLate,
        scope,
        correlation: Correlation {
            client_order_id: Some(ClientOrderId::new("ORD-1").unwrap()),
            ..Correlation::default()
        },
    }
}

fn body(request: &Request) -> serde_json::Value {
    serde_json::from_slice(&request.body).unwrap()
}

#[tokio::test]
async fn a_repeat_of_the_same_record_has_the_same_id_and_another_record_does_not() {
    let server = receiver(200, Duration::ZERO).await;
    let (url, seen) = (&server.url, &server.seen);
    let notifier = Notifier::new(&settings(url, 2000, MinSeverity::Info)).unwrap();
    let n = notice(Severity::Critical, Scope::Node);
    for position in [5, 5, 6] {
        assert_eq!(notifier.post(at(position), &n).await, Ok(Posted::Delivered));
    }
    let seen = seen.lock().await;
    let ids: Vec<_> = seen
        .iter()
        .map(|r| body(r)["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids[0], ids[1]);
    assert_ne!(ids[1], ids[2]);
    assert_eq!(
        ids[0],
        notice_id(StreamId::new([7; 16]), RecordSeq::new(5).unwrap())
    );
    assert_eq!(seen[0].headers["idempotency-key"], ids[0].as_str());
}

#[tokio::test]
async fn the_document_holds_exactly_the_listed_fields() {
    let server = receiver(200, Duration::ZERO).await;
    let (url, seen) = (&server.url, &server.seen);
    let notifier = Notifier::new(&settings(url, 2000, MinSeverity::Info)).unwrap();
    let account = Scope::Account(orders::Scope::new("VENUE1", "ACCT-SECRET-9").unwrap());
    notifier
        .post(at(1), &notice(Severity::Warning, account))
        .await
        .unwrap();
    let instrument = Scope::Instrument(InstrumentId::new("ACME").unwrap());
    notifier
        .post(at(2), &notice(Severity::Warning, instrument))
        .await
        .unwrap();

    let seen = seen.lock().await;
    let text = String::from_utf8(seen[0].body.clone()).unwrap();
    assert!(!text.contains("ACCT-SECRET-9") && !text.contains("VENUE1"));
    assert_eq!(
        body(&seen[0]),
        serde_json::json!({
            "id": notice_id(StreamId::new([7; 16]), RecordSeq::new(1).unwrap()),
            "severity": "warning", "source": "risk", "code": "timer_late",
            "scope": {"kind": "account"},
            "correlation": {"command_id": null, "client_order_id": "ORD-1", "execution_id": null},
        })
    );
    assert_eq!(
        body(&seen[1])["scope"],
        serde_json::json!({"kind": "instrument", "instrument": "ACME"})
    );
}

#[tokio::test]
async fn a_hold_notice_names_the_finding_and_its_scope() {
    let server = receiver(200, Duration::ZERO).await;
    let notifier = Notifier::new(&settings(&server.url, 2000, MinSeverity::Info)).unwrap();
    let n = Notice {
        source: Engine::Controls,
        code: Code::HoldPlaced,
        hold_reason: Some(node::Reason::Finding {
            control: 4,
            number: Some(3),
        }),
        ..notice(
            Severity::Critical,
            Scope::Instrument(InstrumentId::new("ACME").unwrap()),
        )
    };
    notifier.post(at(1), &n).await.unwrap();
    let doc = body(&server.seen.lock().await[0]);
    assert_eq!(doc["code"], "hold_placed");
    assert_eq!(
        doc["hold_reason"],
        serde_json::json!({"finding":{"control":4,"number":3}})
    );
    assert_eq!(
        doc["scope"],
        serde_json::json!({"kind":"instrument","instrument":"ACME"})
    );
}

#[tokio::test]
async fn notices_below_the_minimum_are_not_sent() {
    let server = receiver(200, Duration::ZERO).await;
    let (url, seen) = (&server.url, &server.seen);
    let notifier = Notifier::new(&settings(url, 2000, MinSeverity::Warning)).unwrap();
    assert_eq!(
        notifier.post(at(1), &notice(Severity::Info, Scope::Node)).await,
        Ok(Posted::BelowMinimum)
    );
    assert_eq!(
        notifier
            .post(at(2), &notice(Severity::Warning, Scope::Node))
            .await,
        Ok(Posted::Delivered)
    );
    assert_eq!(seen.lock().await.len(), 1);
}

#[tokio::test]
async fn a_failing_destination_is_an_error_not_a_hang_and_carries_no_body() {
    let n = notice(Severity::Critical, Scope::Node);
    let server = receiver(503, Duration::ZERO).await;
    let url = &server.url;
    let notifier = Notifier::new(&settings(url, 2000, MinSeverity::Info)).unwrap();
    assert_eq!(notifier.post(at(1), &n).await, Err(PostError::Status(503)));

    let server = receiver(302, Duration::ZERO).await;
    let url = &server.url;
    let notifier = Notifier::new(&settings(url, 2000, MinSeverity::Info)).unwrap();
    assert_eq!(notifier.post(at(1), &n).await, Err(PostError::Status(302)));

    let server = receiver(200, Duration::from_secs(5)).await;
    let url = &server.url;
    let notifier = Notifier::new(&settings(url, 100, MinSeverity::Info)).unwrap();
    assert_eq!(notifier.post(at(1), &n).await, Err(PostError::Timeout));

    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", closed.local_addr().unwrap());
    drop(closed);
    let notifier = Notifier::new(&settings(&url, 2000, MinSeverity::Info)).unwrap();
    assert_eq!(notifier.post(at(1), &n).await, Err(PostError::Transport));
}

#[test]
fn the_settings_are_checked() {
    let build = |url: &str, timeout| Notifier::new(&settings(url, timeout, MinSeverity::Warning)).err();
    assert_eq!(build("http://127.0.0.1:9/n", 100), None);
    assert_eq!(build("http://localhost/n", 100), None);
    assert_eq!(build("http://[::1]:9/n", 100), None);
    assert_eq!(build("https://hooks.example.com/n", 100), None);
    assert_eq!(
        build("http://hooks.example.com/n", 100),
        Some(ConfigError::PlaintextNotLoopback)
    );
    assert_eq!(build("ftp://127.0.0.1/n", 100), Some(ConfigError::BadUrl));
    assert_eq!(build("not a url", 100), Some(ConfigError::BadUrl));
    assert_eq!(build("http://127.0.0.1/n", 0), Some(ConfigError::ZeroTimeout));
}

#[test]
fn unknown_settings_keys_are_refused_and_the_minimum_defaults_to_warning() {
    let bad = serde_json::from_str::<Settings>(r#"{"url":"http://127.0.0.1/","timeout":1,"token":"x"}"#);
    assert!(bad.is_err());
    let ok: Settings = serde_json::from_str(r#"{"url":"http://127.0.0.1/","timeout":1}"#).unwrap();
    assert_eq!(ok.min_severity, MinSeverity::Warning);
}

#[tokio::test]
async fn a_token_file_is_sent_as_a_bearer_token_and_never_shown() {
    let server = receiver(200, Duration::ZERO).await;
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    let path = dir.join("notify-http-token");
    std::fs::write(&path, "s3cret-token\n").unwrap();
    let mode = |bits| std::fs::set_permissions(&path, std::fs::Permissions::from_mode(bits)).unwrap();
    mode(0o664);
    let mut with_token = settings(&server.url, 2000, MinSeverity::Info);
    with_token.token_file = Some(path.to_str().unwrap().to_owned());
    assert_eq!(Notifier::new(&with_token).err(), Some(ConfigError::BadToken));
    mode(0o600);
    let notifier = Notifier::new(&with_token).unwrap();
    assert!(!format!("{notifier:?}").contains("s3cret-token"));
    notifier
        .post(at(1), &notice(Severity::Critical, Scope::Node))
        .await
        .unwrap();
    assert_eq!(
        server.seen.lock().await[0].headers["authorization"],
        "Bearer s3cret-token"
    );

    std::fs::write(&path, "  \n").unwrap();
    assert_eq!(Notifier::new(&with_token).err(), Some(ConfigError::BadToken));
    with_token.token_file = Some(dir.join("no-such-token").to_str().unwrap().to_owned());
    assert_eq!(Notifier::new(&with_token).err(), Some(ConfigError::BadToken));

    // Without a token file no credential is sent.
    let plain = Notifier::new(&settings(&server.url, 2000, MinSeverity::Info)).unwrap();
    plain
        .post(at(2), &notice(Severity::Critical, Scope::Node))
        .await
        .unwrap();
    assert!(server.seen.lock().await[1].headers.get("authorization").is_none());
}

/// Posts every pending obligation of the destination in order, settling each one that is
/// delivered, and stops at the first failure: the delivery projection's use of the notifier.
async fn deliver(
    store: &mut MemoryStore,
    notifier: &Notifier,
    notices: &[(u64, Notice)],
) -> Result<(), PostError> {
    for position in pending(store, PUBLISH).await {
        let notice = &notices.iter().find(|(s, _)| seq(*s) == position).unwrap().1;
        let at = NoticeAt {
            stream: STREAM,
            seq: position,
        };
        notifier.post(at, notice).await?;
        store
            .settle(owed(position.get(), PUBLISH), Progress::Acknowledged)
            .await
            .unwrap();
    }
    Ok(())
}

#[tokio::test]
async fn a_stalled_destination_delays_only_its_own_progress() {
    let mut store = MemoryStore::new(
        codec(),
        &manifest(),
        Capacity {
            turns: 8,
            bytes: 1 << 16,
            obligations: 8,
        },
    )
    .unwrap();
    let notices = [
        (2, notice(Severity::Critical, Scope::Node)),
        (4, notice(Severity::Warning, Scope::Node)),
    ];
    append(&mut store, 0, &[turn(1, None, "in", "out")], &[owed(2, PUBLISH)])
        .await
        .unwrap();

    // The destination does not answer: the post fails within the timeout, and the obligation
    // stays pending.
    let stalled = receiver(200, Duration::from_secs(5)).await;
    let slow = Notifier::new(&settings(&stalled.url, 100, MinSeverity::Info)).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(2), deliver(&mut store, &slow, &notices)).await;
    assert_eq!(outcome, Ok(Err(PostError::Timeout)));
    assert_eq!(pending(&mut store, PUBLISH).await, [seq(2)]);

    // The journal keeps taking turns meanwhile; delivery was never in their way.
    append(&mut store, 2, &[turn(3, None, "in", "out")], &[owed(4, PUBLISH)])
        .await
        .unwrap();
    assert_eq!(pending(&mut store, PUBLISH).await, [seq(2), seq(4)]);

    // Once the destination answers, both are delivered in order under their stable ids.
    let healthy = receiver(200, Duration::ZERO).await;
    let fast = Notifier::new(&settings(&healthy.url, 2000, MinSeverity::Info)).unwrap();
    assert_eq!(deliver(&mut store, &fast, &notices).await, Ok(()));
    assert!(pending(&mut store, PUBLISH).await.is_empty());
    let ids: Vec<_> = healthy
        .seen
        .lock()
        .await
        .iter()
        .map(|r| body(r)["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids, [notice_id(STREAM, seq(2)), notice_id(STREAM, seq(4))]);
}
