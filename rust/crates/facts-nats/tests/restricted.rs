//! Reply permissions on the second JetStream server started by `just database-tests`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test fails by panicking"
)]

use std::future::poll_fn;
use std::time::Duration;

use async_nats::jetstream::{self, context, stream};
use async_nats::{ConnectOptions, Event};
use facts_nats::{Broker, ConnectError, NatsBroker, Settings};
use futures_util::{FutureExt, StreamExt};
use serde_json::json;
use tokio::time::timeout;

fn restricted_url() -> Option<String> {
    match std::env::var("FACTS_TEST_RESTRICTED_NATS_URL") {
        Ok(url) => Some(url),
        Err(std::env::VarError::NotPresent) => {
            eprintln!("skipping restricted broker test: FACTS_TEST_RESTRICTED_NATS_URL is unset");
            None
        }
        Err(error) => panic!("{error}"),
    }
}

fn login(user: &str) -> ConnectOptions {
    ConnectOptions::with_user_and_password(user.to_owned(), format!("test-{user}"))
        .custom_inbox_prefix(format!("_INBOX.{user}"))
}

async fn setup(url: &str, name: &str, subject: &str) -> jetstream::Context {
    let js = jetstream::new(login("setup").connect(url).await.unwrap());
    let _ = js.delete_stream(name).await;
    js.create_stream(stream::Config {
        name: name.to_owned(),
        subjects: vec![subject.to_owned()],
        ..Default::default()
    })
    .await
    .unwrap();
    js
}

#[tokio::test]
#[ignore = "needs the broker configured by users.conf"]
async fn reader_needs_its_own_inbox_for_stream_lookup_delivery_and_ack() {
    let Some(url) = restricted_url() else { return };
    let js = setup(&url, "FACTS", "facts.a").await;
    let secret = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(secret.path(), "test-reader").unwrap();
    let mut settings = json!({
        "urls": [url], "user": "reader", "secret_file": secret.path(),
        "stream": "FACTS", "consumer": "node", "ack_wait": 30000,
        "publishers": [{"name":"connector-a", "subject":"facts.a", "source_tag":7}]
    });
    let default: Settings = serde_json::from_value(settings.clone()).unwrap();
    let Err(ConnectError::Stream(error)) = NatsBroker::connect(&default).await else {
        panic!("expected stream lookup to fail with the default inbox");
    };
    let request = error
        .source()
        .unwrap()
        .downcast_ref::<context::RequestError>()
        .unwrap();
    assert_eq!(request.kind(), context::RequestErrorKind::TimedOut);

    settings["inbox_prefix"] = json!("_INBOX.reader");
    let reader: Settings = serde_json::from_value(settings).unwrap();
    let mut broker = NatsBroker::connect(&reader).await.unwrap();
    let payload = b"delivery".to_vec();
    js.publish("facts.a", payload.clone().into())
        .await
        .unwrap()
        .await
        .unwrap();
    let delivery = timeout(Duration::from_secs(10), poll_fn(|cx| broker.poll_delivery(cx)))
        .await
        .expect("no delivery under the reader prefix");
    assert_eq!(delivery.payload, payload);
    broker.acknowledge(delivery.handle).await.unwrap();

    // Exercise the same consumer information request the pull client makes on reconnect.
    let reader_js = jetstream::new(login("reader").connect(&url).await.unwrap());
    let stream = reader_js.get_stream("FACTS").await.unwrap();
    let info = stream.consumer_info("node").await.unwrap();
    assert_eq!(info.ack_floor.stream_sequence, delivery.sequence);
}

#[tokio::test]
#[ignore = "needs the broker configured by users.conf"]
async fn publisher_needs_its_own_inbox_for_confirmation() {
    let Some(url) = restricted_url() else { return };
    let js = setup(&url, "APPROVALS", "facts.approvals").await;
    let secret = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(secret.path(), "test-publisher").unwrap();
    let mut settings = json!({
        "urls": [url], "user": "publisher", "secret_file": secret.path()
    });
    let broker: approval_http::BrokerSettings = serde_json::from_value(settings.clone()).unwrap();
    let default = broker.connect().await.unwrap();
    let error = default
        .publish("facts.approvals".into(), "first", vec![1])
        .await
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<context::PublishError>().unwrap().kind(),
        context::PublishErrorKind::TimedOut
    );
    // Only the reply was lost.
    assert_eq!(
        js.get_stream("APPROVALS")
            .await
            .unwrap()
            .cached_info()
            .state
            .messages,
        1
    );

    settings["inbox_prefix"] = json!("_INBOX.publisher");
    let broker: approval_http::BrokerSettings = serde_json::from_value(settings).unwrap();
    let publisher = broker.connect().await.unwrap();
    publisher
        .publish("facts.approvals".into(), "second", vec![2])
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "needs the broker configured by users.conf"]
async fn publisher_cannot_read_the_readers_reply() {
    let Some(url) = restricted_url() else { return };
    let reader = login("reader").connect(&url).await.unwrap();
    let inbox = reader.new_inbox();
    let mut replies = reader.subscribe(inbox.clone()).await.unwrap();
    reader.flush().await.unwrap();

    let (send, mut errors) = tokio::sync::mpsc::unbounded_channel();
    let publisher = login("publisher")
        .event_callback(move |event| {
            if let Event::ServerError(error) = event {
                send.send(error).unwrap();
            }
            std::future::ready(())
        })
        .connect(&url)
        .await
        .unwrap();
    let mut denied = publisher.subscribe(inbox.clone()).await.unwrap();
    publisher.flush().await.unwrap();
    let error = timeout(Duration::from_secs(5), errors.recv())
        .await
        .unwrap()
        .unwrap()
        .to_string();
    assert!(
        error.contains("Permissions Violation for Subscription") && error.contains(&inbox),
        "{error}"
    );

    let setup = login("setup").connect(&url).await.unwrap();
    setup.publish(inbox, "reply".into()).await.unwrap();
    let reply = timeout(Duration::from_secs(5), replies.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply.payload, "reply");
    publisher.flush().await.unwrap();
    assert!(denied.next().now_or_never().flatten().is_none());
}
