//! [`NatsBroker`] against a real `nats-server` with JetStream.
//!
//! They are `#[ignore]`d so `cargo test` needs no services. To run them:
//!
//! ```sh
//! docker run -d --rm -p 127.0.0.1:54222:4222 nats:2 -js
//! FACTS_TEST_NATS_URL=nats://127.0.0.1:54222 cargo test -p facts-nats -- --ignored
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

mod common;

use std::future::{Future, poll_fn};
use std::time::Duration;

use async_nats::jetstream::{self, stream};
use common::{envelope, settings};
use facts_nats::{Broker, ConnectError, NatsBroker, NatsPublisher, Received, Settings};

/// A fresh stream named after the test, and the settings that read it.
async fn setup(name: &str) -> (jetstream::Context, Settings) {
    let url = std::env::var("FACTS_TEST_NATS_URL").expect("FACTS_TEST_NATS_URL");
    let js = jetstream::new(async_nats::connect(&url).await.unwrap());
    let _ = js.delete_stream(name).await;
    js.create_stream(stream::Config {
        name: name.to_owned(),
        subjects: vec![format!("{name}.>")],
        ..Default::default()
    })
    .await
    .unwrap();
    let settings = Settings {
        urls: vec![url],
        stream: name.to_owned(),
        ..settings()
    };
    (js, settings)
}

async fn publish(js: &jetstream::Context, subject: String, id: &str) {
    let payload = envelope(id, "connector-a");
    js.publish(subject, payload.into()).await.unwrap().await.unwrap();
}

async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), future)
        .await
        .expect("nothing came")
}

async fn next(broker: &mut NatsBroker) -> Received<<NatsBroker as Broker>::Handle> {
    within(poll_fn(|context| broker.poll_delivery(context))).await
}

#[tokio::test]
#[ignore = "needs a NATS server"]
async fn an_unacknowledged_delivery_returns_before_the_next_one() {
    let (js, settings) = setup("facts_redelivery").await;
    publish(&js, "facts_redelivery.a".to_owned(), "ord-1").await;
    publish(&js, "facts_redelivery.b".to_owned(), "ord-2").await;
    let mut broker = NatsBroker::connect(&settings).await.unwrap();

    let first = next(&mut broker).await;
    assert_eq!(
        (first.subject.as_str(), first.sequence, first.delivered),
        ("facts_redelivery.a", 1, 1)
    );
    // The process ends. The next one gets the same delivery once the wait passes.
    drop(broker);
    let mut broker = NatsBroker::connect(&settings).await.unwrap();
    let again = next(&mut broker).await;
    assert_eq!((again.sequence, again.published_ns), (1, first.published_ns));
    assert!(again.delivered > 1);
    broker.acknowledge(again.handle).await.unwrap();

    let second = next(&mut broker).await;
    assert_eq!((second.sequence, second.delivered), (2, 1));
    broker.acknowledge(second.handle).await.unwrap();
}

#[tokio::test]
#[ignore = "needs a NATS server"]
async fn a_missing_stream_is_refused() {
    let (js, settings) = setup("facts_missing").await;
    js.delete_stream("facts_missing").await.unwrap();
    assert!(matches!(
        NatsBroker::connect(&settings).await,
        Err(ConnectError::Stream(_))
    ));
}

#[tokio::test]
#[ignore = "needs a NATS server"]
async fn a_publish_is_confirmed_by_the_stream_and_a_repeat_is_dropped() {
    let (js, settings) = setup("facts_publish").await;
    let publisher = NatsPublisher::connect(&settings.urls, None, None).await.unwrap();
    for id in ["event-1", "event-1", "event-2"] {
        let payload = envelope("ord-1", "connector-a");
        within(publisher.publish("facts_publish.a".to_owned(), id, payload))
            .await
            .unwrap();
    }
    let mut stream = js.get_stream("facts_publish").await.unwrap();
    assert_eq!(stream.info().await.unwrap().state.messages, 2);
    // A subject that no stream holds is not stored, so not confirmed.
    let lost = publisher.publish("elsewhere.a".to_owned(), "event-3", Vec::new());
    assert!(within(lost).await.is_err());
}
