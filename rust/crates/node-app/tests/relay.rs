//! A publishing node against PostgreSQL and NATS with JetStream. Set
//! `JOURNAL_TEST_DATABASE_URL` and `OUTBOX_TEST_NATS_URL` (a host and port).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    reason = "integration fixtures fail by panicking"
)]

use std::collections::BTreeSet;
use std::fs;
use std::time::Duration;

use async_nats::jetstream::{self, Context, stream};
use clock::{Clock, RealClock};
use connector_client::fake::FakeDataConnector;
use contracts::Envelope;
use node::{CommandData, DataFact, Fact, OutputData};
use node_app::{
    Config, Error, NoticePoster, PublicationError, PublicationStall, Roles, Running, Status, migrate,
    start_with_poster,
};
use notify_http::{NoticeAt, PostError, Posted};
use serde_json::{Value, json};
use sqlx::{Executor, PgConnection};
use tokio::sync::{oneshot, watch};
use tokio::time::{sleep, timeout};
use url::Url;

#[path = "support/link.rs"]
mod link;
mod support;
use link::Link;
use support::Database;

const LIMIT: Duration = Duration::from_secs(60);
const INSTRUMENTS: [&str; 4] = ["ACME", "BETA", "CORE", "DELTA"];
const TOKEN: &str = "example";
const UNSENT: &str = "SELECT count(*) FROM outbox WHERE sent_at IS NULL";
const ADMITTED: &str = r#"SELECT count(*) FROM outbox WHERE payload LIKE '%"kind":"admitted"%'"#;

struct Filter;

impl NoticePoster for Filter {
    async fn post(&self, _: NoticeAt, _: &node::Notice) -> Result<Posted, PostError> {
        Ok(Posted::BelowMinimum)
    }
}

/// One daily bar per instrument, closed yesterday and not yet at the connector. A test makes an
/// observation by giving the connector that bar.
struct World {
    db: Database,
    dir: tempfile::TempDir,
    connector: FakeDataConnector,
    broker: Link,
    jetstream: Context,
    stream: stream::Stream,
    date: String,
    doc: Value,
}

impl World {
    async fn new(duplicate_window: Duration) -> Self {
        let db = Database::new().await;
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let upstream = std::env::var("OUTBOX_TEST_NATS_URL").expect("OUTBOX_TEST_NATS_URL");
        let jetstream = jetstream::new(async_nats::connect(upstream.as_str()).await.unwrap());
        let subject = format!("relay-test.{}", db.schema);
        let _ = jetstream.delete_stream(&db.schema).await;
        let stream = jetstream
            .create_stream(stream::Config {
                name: db.schema.clone(),
                subjects: vec![subject.clone()],
                duplicate_window,
                ..Default::default()
            })
            .await
            .unwrap();
        let broker = Link::to(upstream).await;
        let connector = connector().await;

        let now = RealClock::new().now();
        let day = 86_400_000_000_000;
        let close = now.unix_nanos() - day;
        let date = jiff::Timestamp::from_nanosecond(i128::from(close))
            .unwrap()
            .to_zoned(jiff::tz::TimeZone::UTC)
            .date()
            .to_string();
        let mut doc = document(connector.endpoint(), close, now.unix_nanos() + day);
        for role in ["writer", "current", "audit", "relay"] {
            let secret = secret(&dir, db.url(role).as_str());
            if role == "relay" {
                doc["publication"] = json!({
                    "relay": {"file": secret},
                    "urls": [format!("nats://127.0.0.1:{}", broker.port)],
                    "publisher": "example",
                    "subject": subject,
                });
            } else {
                doc["node"][role] = json!({"file": secret});
            }
        }
        doc["data_client"]["auth"]["token_file"] = json!(secret(&dir, TOKEN));
        doc["session"]["endpoint"] = json!(dir.path().join("session.sock"));
        Self {
            db,
            dir,
            connector,
            broker,
            jetstream,
            stream,
            date,
            doc,
        }
    }

    fn config(&self) -> Config {
        Config::from_document(&serde_json::to_vec(&self.doc).unwrap()).unwrap()
    }

    async fn start(&self) -> Result<Running<impl NoticePoster + use<>>, Error> {
        start_with_poster(self.config(), vec![], Filter).await
    }

    async fn observe(&self, instrument: usize) {
        let bar = serde_json::from_value(json!({
            "date": self.date, "open": "10", "high": "11", "low": "9", "close": "10", "volume": "5"
        }))
        .unwrap();
        self.connector.bar(conid(instrument), bar).await;
    }

    async fn stored(&mut self) -> u64 {
        self.stream.info().await.unwrap().state.messages
    }

    /// The message ids in stream order, each checked against its envelope.
    async fn delivered(&mut self) -> Vec<String> {
        let mut ids = Vec::new();
        for sequence in 1..=self.stored().await {
            let message = self.stream.get_raw_message(sequence).await.unwrap();
            let id = message.headers.get("Nats-Msg-Id").unwrap().as_str().to_owned();
            let envelope = Envelope::decode(&message.payload).unwrap();
            assert_eq!(envelope.id.as_str(), id);
            ids.push(id);
        }
        ids
    }

    async fn close(self) {
        self.jetstream.delete_stream(&self.db.schema).await.unwrap();
        self.db.close().await;
        drop(self.dir);
    }
}

fn conid(instrument: usize) -> i32 {
    1001 + i32::try_from(instrument).unwrap()
}

fn secret(dir: &tempfile::TempDir, contents: &str) -> std::path::PathBuf {
    let file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
    fs::write(file.path(), contents).unwrap();
    file.keep().unwrap().1
}

async fn connector() -> FakeDataConnector {
    let connector = FakeDataConnector::start(TOKEN).await.unwrap();
    for (number, symbol) in INSTRUMENTS.iter().enumerate() {
        connector
            .contract(
                serde_json::from_value(json!({
                    "conid": conid(number), "symbol": symbol, "sec_type": "STK", "long_name": symbol,
                    "primary_exchange": "XNAS", "currency": "USD", "local_symbol": symbol,
                    "trading_class": symbol, "min_tick": "0.01", "valid_exchanges": ["SMART"],
                    "time_zone": "UTC", "trading_hours": "", "liquid_hours": ""
                }))
                .unwrap(),
            )
            .await;
        connector
            .hours(
                serde_json::from_value(json!({"conid": conid(number), "time_zone": "UTC", "sessions": []}))
                    .unwrap(),
            )
            .await;
    }
    connector
}

// The minimal example with a stream for each instrument.
fn document(endpoint: &str, close: i64, end: i64) -> Value {
    let mut doc: Value = serde_json::from_str(include_str!("../examples/minimal.json")).unwrap();
    doc.as_object_mut().unwrap().remove("notify");
    let definition = doc["node"]["instruments"][0]["definitions"][0].clone();
    let stream = doc["data"]["streams"][0].clone();
    let reference = doc["data"]["references"][0].clone();
    let client = doc["data_client"]["streams"][0].clone();
    let mut definitions = Vec::new();
    let mut streams = Vec::new();
    let mut references = Vec::new();
    let mut clients = Vec::new();
    for (number, symbol) in INSTRUMENTS.iter().enumerate() {
        let source = 20 + number;
        let mut next = definition.clone();
        next["id"] = json!(symbol);
        definitions.push(next);
        let mut next = stream.clone();
        next["instrument"] = json!(symbol);
        next["source"] = json!(source);
        streams.push(next);
        let mut next = reference.clone();
        next["instrument"] = json!(symbol);
        next["source"] = json!(source);
        references.push(next);
        let mut next = client.clone();
        next["instrument"] = json!(symbol);
        next["source"] = json!(source);
        next["conid"] = json!(conid(number));
        next["symbol"] = json!(symbol);
        next["delay"] = json!(0);
        next["history"] = json!(1);
        next["date_offset_minutes"] = json!(0);
        clients.push(next);
    }
    doc["node"]["instruments"][0]["definitions"] = json!(definitions);
    doc["data"]["streams"] = json!(streams);
    doc["data"]["references"] = json!(references);
    doc["risk"]["policies"][0]["instruments"] = json!(INSTRUMENTS);
    doc["data_client"]["streams"] = json!(clients);
    doc["data_client"]["endpoint"] = json!(endpoint);
    doc["data_client"]["retry"] = json!({"max_attempts": 10000, "min_backoff": 100, "max_backoff": 200});
    let calendar = &mut doc["node"]["calendars"][0];
    calendar["coverage"]["end"] = json!(end);
    calendar["schedules"][0]["instruments"] = json!(INSTRUMENTS);
    calendar["schedules"][0]["bars"] = json!([
        {"start": close - 3_600_000_000_000_i64, "end": close},
        {"start": close + 1, "end": end},
    ]);
    doc
}

/// Run a node while `scenario` acts on the world around it, then stop it.
async fn run<P: NoticePoster, T>(
    running: Running<P>,
    scenario: impl AsyncFnOnce(watch::Receiver<Status>) -> T,
) -> T {
    let status = running.status();
    let (stop, stopped) = oneshot::channel::<()>();
    let node = running.run_until(async {
        let _ = stopped.await;
    });
    let scenario = async {
        let result = scenario(status).await;
        stop.send(()).unwrap();
        result
    };
    let (node, result) = timeout(LIMIT, async { tokio::join!(node, scenario) })
        .await
        .unwrap();
    node.unwrap();
    result
}

async fn count(db: &mut PgConnection, query: &str) -> i64 {
    sqlx::query_scalar(query).fetch_one(db).await.unwrap()
}

async fn wait_count(db: &mut PgConnection, query: &str, expected: i64) {
    while count(db, query).await != expected {
        sleep(Duration::from_millis(50)).await;
    }
}

/// Let the facts of startup, among them each missed bar, reach the broker.
async fn settled(db: &mut PgConnection) {
    let missed = r#"SELECT count(*) FROM outbox WHERE payload LIKE '%"missing_bar"%'"#;
    while count(db, missed).await < i64::try_from(INSTRUMENTS.len()).unwrap() || count(db, UNSENT).await != 0
    {
        sleep(Duration::from_millis(50)).await;
    }
}

/// The ids the journal's data facts must be delivered with, in journal order.
async fn journal_ids(db: &mut PgConnection) -> Vec<String> {
    let documents: Vec<Vec<u8>> = sqlx::query_scalar("SELECT document FROM journal_turn ORDER BY first_seq")
        .fetch_all(db)
        .await
        .unwrap();
    let codec = journal::Codec::new(journal::Limits::new(256, 1, 1).unwrap());
    let mut ids = Vec::new();
    for bytes in documents {
        let turn = node::decode_turn::<CommandData>(codec, &bytes, &mut vec![0; bytes.len()]).unwrap();
        for output in turn.outputs() {
            if matches!(
                output.payload(),
                OutputData::Fact(Fact::Data(
                    DataFact::Admitted(_)
                        | DataFact::Refused(_)
                        | DataFact::Quality(_)
                        | DataFact::Recovered(_)
                ))
            ) {
                let id = journal_postgres::event_id(output.stream_id(), output.seq()).unwrap();
                ids.push(id.as_str().to_owned());
            }
        }
    }
    ids
}

/// What a reader that deduplicates by id applies, in order.
fn effects(delivered: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    delivered
        .iter()
        .filter(|id| seen.insert(id.as_str()))
        .cloned()
        .collect()
}

#[tokio::test]
#[ignore = "needs PostgreSQL and NATS with JetStream"]
async fn a_broker_outage_delays_events_without_stopping_commits() {
    let mut world = World::new(Duration::from_secs(120)).await;
    let running = world.start().await.unwrap();
    run(running, async |mut status| {
        world.observe(0).await;
        world.observe(1).await;
        wait_count(&mut world.db.owner, ADMITTED, 2).await;
        settled(&mut world.db.owner).await;
        let before = world.stored().await;

        world.broker.cut();
        world.observe(2).await;
        world.observe(3).await;
        wait_count(&mut world.db.owner, ADMITTED, 4).await;
        assert_eq!(world.stored().await, before);
        assert_eq!(status.borrow().publication_stall, None);
        // Age the owed rows past the relay's budget rather than waiting for it.
        world
            .db
            .owner
            .execute("UPDATE outbox SET created_at = created_at - interval '1 hour' WHERE sent_at IS NULL")
            .await
            .unwrap();
        let overdue = Some(PublicationStall::Overdue);
        status.wait_for(|s| s.publication_stall == overdue).await.unwrap();
        assert!(status.borrow().started && !status.borrow().stopping);

        world.broker.restore();
        wait_count(&mut world.db.owner, UNSENT, 0).await;
        status.wait_for(|s| s.publication_stall.is_none()).await.unwrap();
        assert_eq!(world.delivered().await, journal_ids(&mut world.db.owner).await);
    })
    .await;
    world.close().await;
}

// The node stops after the broker stored an event and before the row is marked sent.
async fn lost_acknowledgement(duplicate_window: Duration) -> (Vec<String>, Vec<String>) {
    let mut world = World::new(duplicate_window).await;
    world.doc["node"]["shutdown_secs"] = json!(1);
    let running = world.start().await.unwrap();
    run(running, async |_| {
        settled(&mut world.db.owner).await;
        let before = world.stored().await;
        world.broker.lose_replies();
        world.observe(0).await;
        while world.stored().await == before {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let untouched = "SELECT count(*) FROM outbox WHERE sent_at IS NULL AND attempts > 0";
    assert_eq!(count(&mut world.db.owner, untouched).await, 0);
    assert!(count(&mut world.db.owner, UNSENT).await > 0);
    world.broker.restore();
    sleep(duplicate_window.min(Duration::from_secs(1)) * 2).await;

    let running = world.start().await.unwrap();
    run(running, async |_| {
        wait_count(&mut world.db.owner, UNSENT, 0).await
    })
    .await;
    let delivered = world.delivered().await;
    let journal = journal_ids(&mut world.db.owner).await;
    world.close().await;
    (delivered, journal)
}

#[tokio::test]
#[ignore = "needs PostgreSQL and NATS with JetStream"]
async fn a_lost_acknowledgement_is_one_effect_after_restart() {
    let (delivered, journal) = lost_acknowledgement(Duration::from_secs(120)).await;
    assert_eq!(delivered, journal);
}

#[tokio::test]
#[ignore = "needs PostgreSQL and NATS with JetStream"]
async fn a_retry_outside_the_duplicate_window_is_one_effect() {
    let (delivered, journal) = lost_acknowledgement(Duration::from_millis(200)).await;
    assert!(
        delivered.len() > journal.len(),
        "the broker stored the retry again"
    );
    assert_eq!(effects(&delivered), journal);
}

#[tokio::test]
#[ignore = "needs PostgreSQL and NATS with JetStream"]
async fn a_parked_row_shows_survives_restart_and_resumes_after_a_reset() {
    let mut world = World::new(Duration::from_secs(120)).await;
    let parked = Some(PublicationStall::Parked);
    let attempts = "SELECT coalesce(max(attempts), 0)::bigint FROM outbox WHERE sent_at IS NULL";
    let mut stream = world.stream.cached_info().config.clone();
    let running = world.start().await.unwrap();
    run(running, async |mut status| {
        settled(&mut world.db.owner).await;
        // The destination refuses every event, as a full or misconfigured stream does.
        stream.max_message_size = 1;
        world.jetstream.update_stream(stream.clone()).await.unwrap();
        world.observe(0).await;
        while count(&mut world.db.owner, attempts).await == 0 {
            sleep(Duration::from_millis(50)).await;
        }
        // Leave one of the relay's twenty attempts rather than waiting through its backoff.
        world
            .db
            .owner
            .execute("UPDATE outbox SET attempts = 19, next_attempt_at = now() WHERE attempts > 0")
            .await
            .unwrap();
        status.wait_for(|s| s.publication_stall == parked).await.unwrap();
        world.observe(1).await;
        wait_count(&mut world.db.owner, ADMITTED, 2).await;
    })
    .await;
    stream.max_message_size = -1;
    world.jetstream.update_stream(stream).await.unwrap();
    let owed = count(&mut world.db.owner, UNSENT).await;
    let before = world.stored().await;

    let running = world.start().await.unwrap();
    run(running, async |mut status| {
        status.wait_for(|s| s.publication_stall == parked).await.unwrap();
        assert_eq!(count(&mut world.db.owner, attempts).await, 20);
        assert_eq!(count(&mut world.db.owner, UNSENT).await, owed);
        assert_eq!(world.stored().await, before);
        // The reset of the outbox's documentation.
        world
            .db
            .owner
            .execute(
                "BEGIN; SET LOCAL outbox.relay = 'on';
                 UPDATE outbox SET attempts = 0, next_attempt_at = now() WHERE sent_at IS NULL AND attempts >= 20; COMMIT",
            )
            .await
            .unwrap();
        wait_count(&mut world.db.owner, UNSENT, 0).await;
        status.wait_for(|s| s.publication_stall.is_none()).await.unwrap();
    })
    .await;
    assert_eq!(world.delivered().await, journal_ids(&mut world.db.owner).await);
    world.close().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL and NATS with JetStream"]
async fn a_writer_cut_during_commit_keeps_the_turn_and_its_rows_together() {
    // The server either loses its session before the commit ends, or only the client does.
    for server_ends in [true, false] {
        let mut world = World::new(Duration::from_secs(120)).await;
        let mut writer: Url = world.db.url("writer");
        let upstream = format!("{}:{}", writer.host_str().unwrap(), writer.port().unwrap_or(5432));
        let database = Link::to(upstream).await;
        writer.set_host(Some("127.0.0.1")).unwrap();
        writer.set_port(Some(database.port)).unwrap();
        // Names this run's writer among the sessions of a shared server.
        let name = world.db.schema.clone();
        writer.query_pairs_mut().append_pair("application_name", &name);
        world.doc["node"]["writer"] = json!({"file": secret(&world.dir, writer.as_str())});

        let running = world.start().await.unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let node = running.run_until(async {
            let _ = stopped.await;
        });
        let cut = async {
            settled(&mut world.db.owner).await;
            // Hold the commit of the next turn that owes an event.
            world
                .db
                .owner
                .execute(
                    "CREATE FUNCTION hold_commit() RETURNS trigger LANGUAGE plpgsql
                     AS $$ BEGIN PERFORM pg_sleep(3); RETURN NULL; END $$;
                     CREATE CONSTRAINT TRIGGER hold_commit AFTER INSERT ON outbox
                     DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION hold_commit()",
                )
                .await
                .unwrap();
            world.observe(0).await;
            let held = "SELECT pid FROM pg_stat_activity
                 WHERE wait_event = 'PgSleep' AND query ILIKE 'commit%' AND application_name = $1";
            let pid: i32 = loop {
                if let Some(pid) = sqlx::query_scalar(held)
                    .bind(&name)
                    .fetch_optional(&mut world.db.owner)
                    .await
                    .unwrap()
                {
                    break pid;
                }
                sleep(Duration::from_millis(20)).await;
            };
            if server_ends {
                sqlx::query("SELECT pg_terminate_backend($1)")
                    .bind(pid)
                    .execute(&mut world.db.owner)
                    .await
                    .unwrap();
            }
            database.cut();
            let alive = format!("SELECT count(*) FROM pg_stat_activity WHERE pid = {pid}");
            wait_count(&mut world.db.owner, &alive, 0).await;
            let rows: Vec<String> = sqlx::query_scalar("SELECT id FROM outbox ORDER BY seq")
                .fetch_all(&mut world.db.owner)
                .await
                .unwrap();
            assert_eq!(rows, journal_ids(&mut world.db.owner).await);
            // Equal lists and this count: the admission's turn and row are both there or neither.
            assert_eq!(
                count(&mut world.db.owner, ADMITTED).await,
                i64::from(!server_ends)
            );
            let _ = stop.send(());
        };
        // The run cannot outlive its writer; how it ends is the lifecycle's business.
        let (_, ()) = timeout(LIMIT, async { tokio::join!(node, cut) }).await.unwrap();

        world
            .db
            .owner
            .execute("DROP TRIGGER hold_commit ON outbox; DROP FUNCTION hold_commit")
            .await
            .unwrap();
        database.restore();
        let running = world.start().await.unwrap();
        run(running, async |_| {
            wait_count(&mut world.db.owner, ADMITTED, 1).await;
            wait_count(&mut world.db.owner, UNSENT, 0).await;
        })
        .await;
        assert_eq!(world.delivered().await, journal_ids(&mut world.db.owner).await);
        world.close().await;
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL and NATS with JetStream"]
async fn a_relay_that_ends_stops_the_run() {
    let mut world = World::new(Duration::from_secs(120)).await;
    let running = world.start().await.unwrap();
    let revoke = format!("REVOKE SELECT ON outbox FROM {}_relay", world.db.schema);
    let node = running.run_until(async {
        settled(&mut world.db.owner).await;
        world.db.owner.execute(revoke.as_str()).await.unwrap();
        std::future::pending::<()>().await;
    });
    let result = timeout(LIMIT, node).await.unwrap();
    assert!(
        matches!(result, Err(Error::Publication(PublicationError::Stopped))),
        "{result:?}"
    );
    world.close().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL and NATS with JetStream"]
async fn startup_requires_the_grants_and_a_stream() {
    let mut world = World::new(Duration::from_secs(120)).await;
    let grant = format!("GRANT UPDATE ON outbox TO {}_relay", world.db.schema);
    let revoke = format!("REVOKE UPDATE ON outbox FROM {}_relay", world.db.schema);
    world.db.owner.execute(revoke.as_str()).await.unwrap();
    assert!(matches!(
        world.start().await,
        Err(Error::Publication(PublicationError::Grants))
    ));
    world.db.owner.execute(grant.as_str()).await.unwrap();
    world.jetstream.delete_stream(&world.db.schema).await.unwrap();
    assert!(matches!(
        world.start().await,
        Err(Error::Publication(PublicationError::NoStream))
    ));
    // A refused start leaves no stream in the journal.
    let streams = "SELECT count(*) FROM journal_stream";
    assert_eq!(count(&mut world.db.owner, streams).await, 0);
    world.broker.cut();
    assert!(matches!(
        world.start().await,
        Err(Error::Publication(PublicationError::Connection(
            "publication.urls"
        )))
    ));
    world.db.close().await;
}
