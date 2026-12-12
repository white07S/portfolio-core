#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "integration fixtures fail by panicking"
)]

use std::fs;
use std::time::Duration;

use clock::{Clock, RealClock};
use journal::StoreError;
use node_app::{
    Config, ConfigError, Error, NoticePoster, ProjectionError, ReaderError, Roles, RunnerError, Status,
    migrate, start, start_with_poster,
};
use node_runtime::RunError;
use notify_http::{NoticeAt, PostError, Posted};
use serde_json::{Value, json};
use sqlx::{Connection, Executor, PgConnection};
use tokio::net::UnixListener;
use tokio::time::timeout;

#[path = "support/logon.rs"]
mod logon;
mod support;
use support::Database;

const LIMIT: Duration = Duration::from_secs(15);

struct Filter;

impl NoticePoster for Filter {
    async fn post(&self, _: NoticeAt, _: &node::Notice) -> Result<Posted, PostError> {
        Ok(Posted::BelowMinimum)
    }
}

fn document(dir: &tempfile::TempDir, db: Option<&Database>) -> Value {
    let mut doc: Value = serde_json::from_str(include_str!("../examples/minimal.json")).unwrap();
    // Runs with a database deliver the audit and session notices to a test poster.
    if db.is_some() {
        doc.as_object_mut().unwrap().remove("notify");
    }
    for role in ["writer", "current", "audit"] {
        let file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        let secret = db.map_or_else(|| "invalid:example".to_string(), |db| db.url(role).to_string());
        fs::write(file.path(), secret).unwrap();
        doc["node"][role] = json!({"file": file.keep().unwrap().1});
    }
    let token = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
    fs::write(token.path(), "example").unwrap();
    doc["data_client"]["auth"]["token_file"] = json!(token.keep().unwrap().1);
    doc["session"]["endpoint"] = json!(dir.path().join("session.sock"));
    // Keep the data reader alive without contacting an HTTP peer.
    let now = RealClock::new().now();
    let end = now.plus(Duration::from_secs(86400)).unix_nanos();
    let calendar = &mut doc["node"]["calendars"][0];
    calendar["coverage"]["end"] = json!(end);
    calendar["schedules"][0]["bars"] = json!([{"start": now.unix_nanos(), "end": end}]);
    doc
}

fn load(doc: &Value) -> Config {
    Config::from_document(&serde_json::to_vec(doc).unwrap()).unwrap()
}

async fn connection(db: &Database) -> PgConnection {
    PgConnection::connect(db.url("writer").as_str()).await.unwrap()
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn offline_reader_never_creates_a_stream_even_for_a_publication_profile() {
    let mut db = Database::new().await;
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let mut doc = document(&dir, Some(&db));
    doc["publication"] = json!({
        "relay": doc["node"]["writer"], "urls": ["nats://127.0.0.1:4222"],
        "publisher": "example", "subject": "data.example"
    });
    let config = load(&doc);
    drop(dir);
    assert!(matches!(
        config.open_reader(connection(&db).await).await,
        Err(ReaderError::NoSuchStream)
    ));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM journal_stream")
        .fetch_one(&mut db.owner)
        .await
        .unwrap();
    assert_eq!(count, 0);
    db.close().await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn offline_reader_and_running_node_exclude_each_other() {
    let db = Database::new().await;
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let doc = document(&dir, Some(&db));
    let config = load(&doc);
    let running = start_with_poster(load(&doc), vec![], Filter).await.unwrap();
    let mut status = running.status();
    timeout(
        LIMIT,
        running.run_until(async {
            status.wait_for(|s| s.started).await.unwrap();
            assert!(matches!(
                config.open_reader(connection(&db).await).await,
                Err(ReaderError::WriterBusy)
            ));
        }),
    )
    .await
    .unwrap()
    .unwrap();

    let mut reader = config.open_reader(connection(&db).await).await.unwrap();
    assert!(reader.next_page().await.unwrap().is_some());
    assert!(matches!(
        start_with_poster(load(&doc), vec![], Filter).await,
        Err(Error::Runner(RunnerError::WriterBusy))
    ));
    assert!(matches!(
        config.open_reader(connection(&db).await).await,
        Err(ReaderError::WriterBusy)
    ));
    reader.close().await.unwrap();
    let reopened = config.open_reader(connection(&db).await).await.unwrap();
    reopened.close().await.unwrap();
    db.close().await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn offline_reader_distinguishes_a_changed_manifest_and_a_bad_turn() {
    let mut db = Database::new().await;
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let mut doc = document(&dir, Some(&db));
    let config = load(&doc);
    let running = start_with_poster(load(&doc), vec![], Filter).await.unwrap();
    let mut status = running.status();
    timeout(
        LIMIT,
        running.run_until(async {
            status.wait_for(|s| s.started).await.unwrap();
        }),
    )
    .await
    .unwrap()
    .unwrap();

    doc["node"]["build"] = json!("another-build");
    assert!(matches!(
        load(&doc).open_reader(connection(&db).await).await,
        Err(ReaderError::ManifestMismatch)
    ));

    // Whitespace passes the framing check but fails replay's canonical encoding check.
    for update in [
        "UPDATE journal_turn SET document = document || ' '::bytea
         WHERE end_seq = (SELECT committed_end FROM journal_stream)",
        "UPDATE journal_turn SET document = 'invalid'::bytea WHERE first_seq = 1",
    ] {
        db.owner.execute(update).await.unwrap();
        let mut reader = config.open_reader(connection(&db).await).await.unwrap();
        for _ in 0..2 {
            assert!(matches!(reader.next_page().await, Err(ReaderError::Decode(_))));
        }
        reader.close().await.unwrap();
    }
    db.close().await;
}

#[tokio::test]
async fn requires_exactly_one_poster_before_opening_the_journal() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = document(&dir, None);
    assert!(matches!(
        start_with_poster(load(&doc), vec![], Filter).await,
        Err(Error::Config(ConfigError::Invalid("notify")))
    ));
    doc.as_object_mut().unwrap().remove("notify");
    assert!(matches!(
        start(load(&doc), vec![]).await,
        Err(Error::Config(ConfigError::Invalid("notify")))
    ));
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn ready_while_held_then_disconnect_and_stop() {
    let mut db = Database::new().await;
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let doc = document(&dir, Some(&db));
    let listener = UnixListener::bind(dir.path().join("session.sock")).unwrap();
    let running = start_with_poster(load(&doc), vec![], Filter).await.unwrap();
    let mut status = running.status();
    assert!(!status.borrow().ready());
    timeout(LIMIT, running.run_until(async {
        let peer = logon::accept(&listener).await;
        status.wait_for(Status::ready).await.unwrap();
        loop {
            let held: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM projection_hold WHERE reason = 'startup' AND placed AND state = 'halted')"
            ).fetch_one(&mut db.owner).await.unwrap();
            if held { break; }
            status.changed().await.unwrap();
        }
        assert!(status.borrow().ready());
        drop(peer);
        status.wait_for(|s| !s.session_connected).await.unwrap();
        assert!(!status.borrow().ready());
    })).await.unwrap().unwrap();
    assert!(status.borrow().stopping);
    assert_snapshot(&mut db).await;
    db.close().await;
}

async fn assert_snapshot(db: &mut Database) {
    let bytes: Vec<u8> = sqlx::query_scalar(
        "SELECT t.document FROM journal_snapshot s JOIN journal_stream j USING (stream_id)
         JOIN journal_turn t USING (stream_id)
         WHERE s.at_seq = j.committed_end AND t.end_seq = s.at_seq",
    )
    .fetch_one(&mut db.owner)
    .await
    .unwrap();
    let codec = journal::Codec::new(journal::Limits::new(256, 1, 1).unwrap());
    let turn = node::decode_turn::<node::CommandData>(codec, &bytes, &mut vec![0; bytes.len()]).unwrap();
    assert_eq!(turn.footer().disposition, journal::Disposition::Applied);
    assert_eq!(
        turn.input().payload().0,
        node::Input::Lifecycle(node::LifecycleInput::Stop)
    );
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn reports_retained_turn_and_restores_after_stop_deadline() {
    let mut db = Database::new().await;
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let mut doc = document(&dir, Some(&db));
    doc["node"]["shutdown_secs"] = json!(1);
    let running = start_with_poster(load(&doc), vec![], Filter).await.unwrap();
    let mut status = running.status();
    let revoke = format!("REVOKE INSERT ON journal_turn FROM {}_writer", db.schema);
    let grant = format!("GRANT INSERT ON journal_turn TO {}_writer", db.schema);
    db.owner.execute(revoke.as_str()).await.unwrap();
    let result = timeout(
        LIMIT,
        running.run_until(async {
            status.wait_for(|s| s.retry.is_some()).await.unwrap();
            assert!(matches!(
                status.borrow().retry,
                Some(RunError::NotCommitted(StoreError::Unavailable))
            ));
            assert!(!status.borrow().ready());
            db.owner.execute(grant.as_str()).await.unwrap();
            status.wait_for(|s| s.started && s.retry.is_none()).await.unwrap();
            db.owner.execute(revoke.as_str()).await.unwrap();
        }),
    )
    .await
    .unwrap();
    assert!(matches!(result, Err(Error::Deadline)), "{result:?}");
    assert!(status.borrow().stopping);
    db.owner.execute(grant.as_str()).await.unwrap();
    let running = start_with_poster(load(&doc), vec![], Filter).await.unwrap();
    let mut status = running.status();
    assert!(!status.borrow().started);
    timeout(
        LIMIT,
        running.run_until(async {
            status.wait_for(|s| s.audit_healthy).await.unwrap();
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_snapshot(&mut db).await;
    db.close().await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn current_projector_failure_stops_a_ready_run() {
    let mut db = Database::new().await;
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let doc = document(&dir, Some(&db));
    let listener = UnixListener::bind(dir.path().join("session.sock")).unwrap();
    let running = start_with_poster(load(&doc), vec![], Filter).await.unwrap();
    let mut status = running.status();
    let result = timeout(
        LIMIT,
        running.run_until(async {
            let _peer = logon::accept(&listener).await;
            status.wait_for(Status::ready).await.unwrap();
            let revoke = format!("REVOKE SELECT ON projection_cursor FROM {}_current", db.schema);
            db.owner.execute(revoke.as_str()).await.unwrap();
            std::future::pending::<()>().await;
        }),
    )
    .await
    .unwrap();
    assert!(
        matches!(result, Err(Error::Projection(ProjectionError::Current))),
        "{result:?}"
    );
    assert!(!status.borrow().ready());
    assert_snapshot(&mut db).await;
    db.close().await;
}

struct Unavailable;

impl NoticePoster for Unavailable {
    async fn post(&self, _: NoticeAt, _: &node::Notice) -> Result<Posted, PostError> {
        Err(PostError::Transport)
    }
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn notice_left_by_deadline_drains_before_the_next_snapshot() {
    let mut db = Database::new().await;
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let mut doc = document(&dir, Some(&db));
    doc["node"]["shutdown_secs"] = json!(1);
    // The expired coverage timer produces a late-timer notice. Exhausting the
    // calendar also ends the bar reader without stopping the node.
    doc["node"]["calendars"][0]["coverage"]["end"] = json!(86400000000000_i64);
    doc["node"]["calendars"][0]["schedules"][0]["bars"] = json!([{"start": 0, "end": 57600000000000_i64}]);
    doc["data_client"]["retry"]["max_attempts"] = json!(1);
    doc["data_client"]["endpoint"] = json!("http://127.0.0.1:0");
    let running = start_with_poster(load(&doc), vec![], Unavailable).await.unwrap();
    let mut status = running.status();
    let result = timeout(
        LIMIT,
        running.run_until(async {
            status
                .wait_for(|s| s.source_ended && s.last_post_error.is_some())
                .await
                .unwrap();
            assert!(!status.borrow().ready());
        }),
    )
    .await
    .unwrap();
    assert!(matches!(result, Err(Error::DrainDeadline)), "{result:?}");
    let pending = "SELECT count(*) FROM journal_obligation WHERE NOT acknowledged";
    assert!(
        sqlx::query_scalar::<_, i64>(pending)
            .fetch_one(&mut db.owner)
            .await
            .unwrap()
            > 0
    );
    let running = start_with_poster(load(&doc), vec![], Filter).await.unwrap();
    let mut status = running.status();
    timeout(
        LIMIT,
        running.run_until(async {
            status.wait_for(|s| s.started).await.unwrap();
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>(pending)
            .fetch_one(&mut db.owner)
            .await
            .unwrap(),
        0
    );
    assert_snapshot(&mut db).await;
    db.close().await;
}
