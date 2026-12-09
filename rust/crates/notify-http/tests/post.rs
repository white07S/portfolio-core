#![allow(clippy::unwrap_used, reason = "a failed unwrap fails the test")]
#![allow(clippy::indexing_slicing, reason = "an index out of range fails the test")]
//! The destination against a local receiver: stable ids, the field allow-list, and failures.

use std::sync::Arc;
use std::time::Duration;

use ids::{ClientOrderId, InstrumentId};
use journal::{RecordSeq, StreamId};
use node::{Code, Correlation, Engine, Notice, Scope, Severity};
use notify_http::{ConfigError, MinSeverity, NoticeAt, Notifier, PostError, Posted, Settings, notice_id};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::task::JoinSet;

type Seen = Arc<Mutex<Vec<String>>>;

/// A local receiver. Dropping it stops it.
struct Receiver {
    url: String,
    seen: Seen,
    _tasks: JoinSet<()>,
}

/// Answers every request with `status` after `delay`, one connection at a time, recording the
/// raw requests.
async fn receiver(status: u16, delay: Duration) -> Receiver {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/notices", listener.local_addr().unwrap());
    let seen: Seen = Arc::default();
    let log = Arc::clone(&seen);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = Vec::new();
            let mut chunk = [0_u8; 4096];
            loop {
                let n = socket.read(&mut chunk).await.unwrap_or(0);
                request.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&request).into_owned();
                let complete = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                    let length = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .map(str::to_owned)
                        })
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    body.len() >= length
                });
                if n == 0 || complete {
                    log.lock().await.push(text);
                    break;
                }
            }
            tokio::time::sleep(delay).await;
            let reply = format!("HTTP/1.1 {status} X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            let _ = socket.write_all(reply.as_bytes()).await;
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

fn body(request: &str) -> serde_json::Value {
    serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap()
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
    assert!(
        seen[0]
            .to_ascii_lowercase()
            .contains(&format!("idempotency-key: {}", ids[0]))
    );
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
    assert!(!seen[0].contains("ACCT-SECRET-9") && !seen[0].contains("VENUE1"));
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
