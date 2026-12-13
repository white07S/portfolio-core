//! Exercise the private runner without exposing its writer or its inputs.
use std::collections::VecDeque;
use std::fs;
use std::sync::atomic::{AtomicI64, Ordering};
use std::task::Waker;

use controls_engine::Reason;
use journal::{Deliveries, Disposition};
use node::{Input, VenueFact};
use serde_json::json;
use sqlx::{Connection, Executor, PgConnection};
use url::Url;

use super::*;
use crate::config::chain::REPLAY_REVISION;

use crate::support::Database;

struct Feed {
    tag: SourceTag,
    inputs: VecDeque<External>,
    gap: bool,
    ended: bool,
}

impl Feed {
    fn new(tag: u16) -> Self {
        let tag = SourceTag::new(tag);
        let input = Input::Venue(VenueFact::SessionStatus {
            venue: ids::VenueId::new("XNAS").unwrap(),
            connected: true,
        });
        Self {
            tag,
            inputs: VecDeque::from(vec![External::new(tag, None, input).unwrap(); 2]),
            gap: false,
            ended: false,
        }
    }
}

impl Arrivals for Feed {
    fn poll_input(&mut self, _: &mut Context<'_>) -> Poll<External> {
        self.inputs.pop_front().map_or(Poll::Pending, Poll::Ready)
    }

    fn poll_gap(&mut self, _: &mut Context<'_>) -> Poll<SourceTag> {
        if std::mem::take(&mut self.gap) {
            Poll::Ready(self.tag)
        } else {
            Poll::Pending
        }
    }

    fn source_ended(&self) -> bool {
        self.ended
    }
}

#[test]
fn inputs_and_gaps_rotate_independently() {
    let mut sources = Sources::default();
    for tag in [1, 2, 3] {
        let mut feed = Feed::new(tag);
        feed.gap = tag != 1;
        feed.ended = tag == 3;
        sources.sources.push(Box::new(feed));
    }
    let cx = &mut Context::from_waker(Waker::noop());
    let gaps = [Some(2), Some(3), None, None, None, None];
    for (tag, gap) in [1, 2, 3, 1, 2, 3].into_iter().zip(gaps) {
        assert_eq!(
            sources.poll_gap(cx),
            gap.map_or(Poll::Pending, |tag| Poll::Ready(SourceTag::new(tag)))
        );
        assert!(sources.source_ended());
        assert_eq!(
            sources.poll_input(cx).map(|e| e.source()),
            Poll::Ready(SourceTag::new(tag))
        );
    }
    assert!(sources.poll_input(cx).is_pending());
}

struct Manual(AtomicI64);

impl Clock for Manual {
    fn now(&self) -> Timestamp {
        Timestamp::from_unix_nanos(self.0.load(Ordering::SeqCst))
    }
}

fn minimal(path: &std::path::Path) -> serde_json::Value {
    let mut document: serde_json::Value =
        serde_json::from_str(include_str!("../examples/minimal.json")).unwrap();
    for key in ["writer", "current", "audit"] {
        document["node"][key] = json!({"file": path});
    }
    document["data_client"]["auth"]["token_file"] = json!(path);
    document["node"]["ingress"] = json!(1);
    document
}

fn load(document: &serde_json::Value) -> Config {
    Config::from_document(&serde_json::to_vec(document).unwrap()).unwrap()
}

#[tokio::test]
async fn an_unreachable_relay_fails_startup_and_credentials_are_rechecked_before_open() {
    let secret = tempfile::NamedTempFile::new().unwrap();
    fs::write(secret.path(), "invalid:example-secret").unwrap();
    let mut document = minimal(secret.path());
    let clock = SharedClock(Arc::new(clock::RealClock::new()));
    let config = load(&document);
    document["publication"] = json!({
        "relay": {"file": secret.path()},
        "urls": ["nats://127.0.0.1:4222"], "publisher": "example", "subject": "data.example"
    });
    let publishing = load(&document);
    document.as_object_mut().unwrap().remove("notify");
    let custom = load(&document);
    // Publication never falls back to a local-only run.
    assert!(matches!(
        crate::start_with_poster(custom, vec![], Accept).await,
        Err(crate::Error::Publication(crate::PublicationError::Connection(
            "publication.relay"
        )))
    ));
    drop(secret);
    assert!(matches!(
        crate::start(publishing, vec![]).await,
        Err(crate::Error::Config(ConfigError::Secret("publication.relay")))
    ));
    assert!(matches!(
        Driver::restore(&config, clock, vec![]).await,
        Err(Error::Config(ConfigError::Secret("node.writer")))
    ));
}

async fn database() -> (PgConnection, Url) {
    let url = std::env::var("JOURNAL_TEST_DATABASE_URL").expect("JOURNAL_TEST_DATABASE_URL");
    let mut db = PgConnection::connect(&url).await.unwrap();
    db.execute(
        "DROP SCHEMA IF EXISTS runner_test CASCADE;
         DROP ROLE IF EXISTS runner_owner, runner_writer, runner_current, runner_audit;
         CREATE ROLE runner_owner;
         CREATE ROLE runner_writer;
         CREATE ROLE runner_current;
         CREATE ROLE runner_audit;
         CREATE SCHEMA runner_test AUTHORIZATION runner_owner;
         SET search_path = runner_test;
         SET ROLE runner_owner",
    )
    .await
    .unwrap();
    crate::migrate(
        &mut db,
        &crate::Roles {
            writer: "runner_writer",
            current: "runner_current",
            audit: "runner_audit",
            relay: None,
        },
    )
    .await
    .unwrap();
    db.execute("RESET ROLE").await.unwrap();
    let mut writer = Url::parse(&url).unwrap();
    writer
        .query_pairs_mut()
        .append_pair("options", "-c role=runner_writer -c search_path=runner_test")
        .append_pair("application_name", "runner_test_writer");
    (db, writer)
}

fn applied(turn: Turned, tag: u16) -> RecordSeq {
    let Turned::Committed {
        end,
        source,
        disposition: Disposition::Applied,
        ..
    } = turn
    else {
        panic!("expected an applied turn, got {turn:?}");
    };
    assert_eq!(source, SourceTag::new(tag));
    end
}

fn holds<S: Strategy, B: Broker>(driver: &Driver<S, B>, reason: Reason) -> bool {
    driver.runner.node().read(|s| {
        s.get()
            .views()
            .controls
            .get()
            .holds()
            .any(|h| h.key.reason() == reason)
    })
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn restore_suffix_gap_under_load_and_timer() {
    let (mut db, writer) = database().await;
    let secret = tempfile::NamedTempFile::new().unwrap();
    fs::write(secret.path(), writer.as_str()).unwrap();
    let mut document = minimal(secret.path());
    let config = load(&document);
    let close = 57_600_000_000_000;
    let manual = Arc::new(Manual(AtomicI64::new(close)));
    let clock = SharedClock(manual.clone());
    let mut driver = Driver::restore(&config, clock.clone(), vec![]).await.unwrap();
    assert!(matches!(
        Driver::restore(&config, clock.clone(), vec![]).await,
        Err(Error::WriterBusy)
    ));

    let mut sources = Sources::default();
    sources.sources.push(Box::new(Feed::new(4)));
    let start = applied(driver.step(&mut sources).await.unwrap(), 10);
    assert!(holds(&driver, Reason::Startup));
    assert!(holds(&driver, Reason::AuditLog));
    assert_eq!(*driver.commits.borrow_and_update(), start);
    driver.runner.store_snapshot().await.unwrap();

    // Fill the only ingress slot, then lose a different source. Its gap
    // must run before either session reading, and the latch must stick.
    driver.runner.wait(&mut sources).await;
    let mut lost = Feed::new(1);
    lost.inputs.clear();
    lost.gap = true;
    lost.ended = true;
    sources.sources.push(Box::new(lost));
    applied(driver.step(&mut sources).await.unwrap(), 1);
    assert!(holds(&driver, Reason::IngressGap));
    applied(driver.step(&mut sources).await.unwrap(), 4);
    let end = applied(driver.step(&mut sources).await.unwrap(), 4);
    assert!(driver.runner.sending_blocked());
    assert_eq!(*driver.commits.borrow(), end);
    driver.runner.into_journal().close().await.unwrap();

    document["node"]["build"] = json!("example-2");
    assert!(matches!(
        Driver::restore(&load(&document), clock.clone(), vec![]).await,
        Err(Error::ManifestMismatch)
    ));
    // A replay from genesis would now fail. Keep the snapshot's turn
    // boundary intact and make only its original payload unreadable.
    db.execute("UPDATE journal_turn SET document = 'unreadable' WHERE first_seq = 1")
        .await
        .unwrap();
    let mut driver = Driver::restore(&config, clock, vec![]).await.unwrap();
    assert_eq!(*driver.commits.borrow(), end);
    assert!(!driver.commits.has_changed().unwrap());
    assert!(holds(&driver, Reason::IngressGap));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM journal_turn")
        .fetch_one(&mut db)
        .await
        .unwrap();
    assert_eq!(count, 4);

    let mut idle = Sources::default();
    applied(driver.step(&mut idle).await.unwrap(), 10);
    assert!(holds(&driver, Reason::Startup));
    assert!(holds(&driver, Reason::AuditLog));

    // The first missing bar is due two seconds after its close. No
    // external arrival and no database operation should end this wait.
    tokio::time::pause();
    {
        let mut wait = std::pin::pin!(driver.wait(&mut idle));
        assert!(
            tokio::time::timeout(Duration::from_secs(1), &mut wait)
                .await
                .is_err()
        );
        manual
            .0
            .store(close.saturating_add(2_000_000_000), Ordering::SeqCst);
        tokio::time::timeout(Duration::from_millis(1100), &mut wait)
            .await
            .unwrap()
            .unwrap();
        tokio::time::resume();
    }
    applied(driver.step(&mut idle).await.unwrap(), 10);
    assert_eq!(
        driver
            .runner
            .journal_mut()
            .pending(
                store::COMMANDS,
                RecordSeq::BEFORE_FIRST,
                &mut [RecordSeq::BEFORE_FIRST]
            )
            .await
            .unwrap(),
        0
    );
    // A dead session cannot be repaired by retrying the pending turn.
    let terminated: bool = sqlx::query_scalar(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
         WHERE application_name = 'runner_test_writer' AND datname = current_database()",
    )
    .fetch_one(&mut db)
    .await
    .unwrap();
    assert!(terminated);
    idle.sources.push(Box::new(Feed::new(4)));
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), driver.step(&mut idle))
            .await
            .unwrap(),
        Err(Error::Store(StoreError::Unavailable) | Error::Run(RunError::Stopped { .. }))
    ));
    drop(driver);
    db.execute("DROP SCHEMA runner_test CASCADE; DROP ROLE runner_owner, runner_writer, runner_current, runner_audit").await.unwrap();
}

struct Accept;

impl crate::NoticePoster for Accept {
    async fn post(
        &self,
        _: notify_http::NoticeAt,
        _: &node::Notice,
    ) -> Result<notify_http::Posted, notify_http::PostError> {
        Ok(notify_http::Posted::Delivered)
    }
}

/// Everything a refused open must leave alone: the manifest, the committed end, the snapshot
/// and the obligations.
async fn stored(db: &mut PgConnection) -> [String; 3] {
    let mut found: [String; 3] = Default::default();
    for (table, rows) in ["journal_stream", "journal_snapshot", "journal_obligation"]
        .iter()
        .zip(&mut found)
    {
        let query = format!("SELECT coalesce(string_agg(t::text, ';' ORDER BY t::text), '') FROM {table} t");
        *rows = sqlx::query_scalar(&query).fetch_one(&mut *db).await.unwrap();
    }
    found
}

/// A writable database for a data-only node with no notice destination, and its document.
/// The secret files live as long as the returned directory.
async fn data_only() -> (Database, tempfile::TempDir, serde_json::Value) {
    let db = Database::new().await;
    let secrets = tempfile::tempdir().unwrap();
    let secret = |role: &str| {
        let file = tempfile::NamedTempFile::new_in(secrets.path()).unwrap();
        fs::write(file.path(), db.url(role).as_str()).unwrap();
        file.keep().unwrap().1
    };
    let mut document = minimal(&secret("writer"));
    document["node"]["current"] = json!({"file": secret("current")});
    document["node"]["audit"] = json!({"file": secret("audit")});
    document.as_object_mut().unwrap().remove("notify");
    (db, secrets, document)
}

/// Startup and the offline reader both report a manifest mismatch, and neither changes a row.
async fn assert_refused(db: &mut Database, config: impl Fn() -> Config, case: &str) {
    let before = stored(&mut db.owner).await;
    let started = crate::start_with_poster(config(), vec![], Accept).await;
    assert!(
        matches!(started, Err(crate::Error::Runner(Error::ManifestMismatch))),
        "startup, {case}"
    );
    assert_eq!(stored(&mut db.owner).await, before, "startup, {case}");
    let reader = PgConnection::connect(db.url("writer").as_str()).await.unwrap();
    assert!(
        matches!(
            config().open_reader(reader).await,
            Err(crate::ReaderError::ManifestMismatch)
        ),
        "reader, {case}"
    );
    assert_eq!(stored(&mut db.owner).await, before, "reader, {case}");
}

async fn set_manifest(db: &mut PgConnection, manifest: &[u8]) {
    sqlx::query("UPDATE journal_stream SET manifest = $1")
        .bind(manifest)
        .execute(db)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn only_a_stream_of_the_same_replay_revision_resumes() {
    for snapshot in [false, true] {
        let (mut db, _secrets, document) = data_only().await;
        let config = load(&document);
        let clock = SharedClock(Arc::new(Manual(AtomicI64::new(57_600_000_000_000))));

        let mut driver = Driver::restore(&config, clock.clone(), vec![]).await.unwrap();
        let end = applied(driver.step(&mut Sources::default()).await.unwrap(), 10);
        if snapshot {
            driver.runner.store_snapshot().await.unwrap();
        }
        driver.runner.into_journal().close().await.unwrap();
        let pending: i64 =
            sqlx::query_scalar("SELECT count(*) FROM journal_obligation WHERE NOT acknowledged")
                .fetch_one(&mut db.owner)
                .await
                .unwrap();
        assert!(pending > 0);
        let snapshots: i64 = sqlx::query_scalar("SELECT count(*) FROM journal_snapshot")
            .fetch_one(&mut db.owner)
            .await
            .unwrap();
        assert_eq!(snapshots, i64::from(snapshot));

        let matching: Vec<u8> = sqlx::query_scalar("SELECT manifest FROM journal_stream")
            .fetch_one(&mut db.owner)
            .await
            .unwrap();
        let text = String::from_utf8(matching.clone()).unwrap();
        let field = |revision: u32| format!("\"replay_revision\":{revision},");
        let own = field(REPLAY_REVISION);
        assert_eq!(text.matches(&own).count(), 1);
        let parse = |bytes: &[u8]| serde_json::from_slice::<serde_json::Value>(bytes).unwrap();
        assert_eq!(
            parse(&matching)["data"]["configuration"]["replay_revision"],
            json!(REPLAY_REVISION),
            "the revision is not at data.configuration.replay_revision"
        );
        // No revision (as v0.4 and v0.5 wrote it), an older one and a newer one. Editing the
        // bytes gives exactly what an earlier library wrote.
        for revision in [None, Some(REPLAY_REVISION - 1), Some(REPLAY_REVISION + 1)] {
            let case = format!("revision {revision:?}");
            let edited = text.replace(&own, &revision.map(&field).unwrap_or_default());
            let mut expected = parse(&matching);
            let configuration = expected["data"]["configuration"].as_object_mut().unwrap();
            match revision {
                Some(revision) => configuration.insert("replay_revision".into(), json!(revision)),
                None => configuration.remove("replay_revision"),
            };
            assert_eq!(
                parse(edited.as_bytes()),
                expected,
                "the edit changed more than data.configuration.replay_revision: {case}"
            );
            set_manifest(&mut db.owner, edited.as_bytes()).await;
            assert_refused(&mut db, || load(&document), &case).await;
        }

        set_manifest(&mut db.owner, &matching).await;
        let driver = Driver::restore(&config, clock, vec![]).await.unwrap();
        assert_eq!(*driver.commits.borrow(), end);
        driver.runner.into_journal().close().await.unwrap();
        db.close().await;
    }
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn another_replay_revision_is_refused_while_a_writer_holds_the_stream() {
    let (mut db, _secrets, document) = data_only().await;
    let config = load(&document);
    let clock = SharedClock(Arc::new(Manual(AtomicI64::new(57_600_000_000_000))));
    let mut holder = Driver::restore(&config, clock.clone(), vec![]).await.unwrap();
    applied(holder.step(&mut Sources::default()).await.unwrap(), 10);
    // The lock is held: an open under the same revision gets as far as asking for it.
    assert!(matches!(
        Driver::restore(&config, clock, vec![]).await,
        Err(Error::WriterBusy)
    ));

    // The configuration as a library with the next replay revision builds it.
    let newer = || {
        let mut config = load(&document);
        let mut manifest = serde_json::to_value(&config.manifest).unwrap();
        manifest["data"]["configuration"]["replay_revision"] = json!(REPLAY_REVISION + 1);
        config.manifest = serde_json::from_value(manifest).unwrap();
        config
    };
    assert_refused(&mut db, newer, "held stream").await;

    let mut sources = Sources::default();
    sources.sources.push(Box::new(Feed::new(4)));
    let end = applied(holder.step(&mut sources).await.unwrap(), 4);
    assert_eq!(*holder.commits.borrow(), end);
    holder.runner.into_journal().close().await.unwrap();
    db.close().await;
}

#[path = "facts.rs"]
mod facts;
#[path = "publication.rs"]
mod publication;
