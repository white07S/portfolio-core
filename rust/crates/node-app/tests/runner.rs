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
async fn refuses_publication_and_rechecks_writer_credentials_before_open() {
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
    drop(secret);
    assert!(matches!(
        Driver::restore(&publishing, clock.clone(), vec![]).await,
        Err(Error::Config(ConfigError::Invalid("publication")))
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

fn holds(driver: &Driver, reason: Reason) -> bool {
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
        Err(Error::Store(StoreError::WrongStream))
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
