use std::sync::Arc;

use clock::{SimulatedClock, Timestamp};
use controls_engine::Reason;
use journal::Disposition;
use node_runtime::Turned;
use serde_json::json;
use sqlx::{Connection, Executor};
use tokio::time::timeout;
use url::Url;

use super::*;
use crate::runner::{Driver, SharedClock};
use crate::{Config, Roles, migrate};

const LIMIT: Duration = Duration::from_secs(15);
const INTERVAL_SECS: NonZeroU64 = NonZeroU64::MIN;
const SOURCE: SourceTag = SourceTag::new(23);

struct Database {
    owner: PgConnection,
    url: Url,
    schema: String,
}

impl Database {
    async fn new() -> Self {
        let url = Url::parse(&std::env::var("JOURNAL_TEST_DATABASE_URL").unwrap()).unwrap();
        let mut owner = PgConnection::connect(url.as_str()).await.unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut owner)
            .await
            .unwrap();
        let schema = format!("audit_test_{pid}");
        let setup = format!(
            "CREATE SCHEMA {schema}; SET search_path = {schema};
             CREATE ROLE {schema}_writer; CREATE ROLE {schema}_current; CREATE ROLE {schema}_audit"
        );
        owner.execute(setup.as_str()).await.unwrap();
        migrate(
            &mut owner,
            &Roles {
                writer: &format!("{schema}_writer"),
                current: &format!("{schema}_current"),
                audit: &format!("{schema}_audit"),
                relay: None,
            },
        )
        .await
        .unwrap();
        Self { owner, url, schema }
    }

    fn url(&self, role: &str) -> Url {
        let mut url = self.url.clone();
        let schema = &self.schema;
        url.query_pairs_mut().append_pair(
            "options",
            &format!("-c role={schema}_{role} -c search_path={schema}"),
        );
        url
    }

    async fn close(mut self) {
        let schema = self.schema;
        let cleanup = format!(
            "DROP SCHEMA {schema} CASCADE; DROP ROLE {schema}_writer, {schema}_current, {schema}_audit"
        );
        self.owner.execute(cleanup.as_str()).await.unwrap();
    }

    async fn projections(
        &self,
        runtime: &node_runtime::Config,
        settings: Settings,
    ) -> Result<Projections, Error> {
        let audit = self.url("audit");
        start(
            runtime,
            settings,
            SOURCE,
            INTERVAL_SECS,
            PgConnection::connect(self.url("current").as_str()).await.unwrap(),
            PgConnection::connect(audit.as_str()).await.unwrap(),
            PgConnection::connect(audit.as_str()).await.unwrap(),
        )
        .await
    }
}

fn held(driver: &Driver) -> bool {
    driver.runner.node().read(|s| {
        s.get()
            .views()
            .controls
            .get()
            .holds()
            .any(|h| h.key.reason() == Reason::AuditLog)
    })
}

async fn apply_reading(driver: &mut Driver, monitor: &mut AuditMonitor) {
    timeout(LIMIT, driver.runner.wait(monitor)).await.unwrap();
    assert!(matches!(
        driver.runner.turn(monitor).await.unwrap(),
        Turned::Committed {
            source: SOURCE,
            disposition: Disposition::Applied,
            ..
        }
    ));
}

async fn task_error(running: &mut Projections) -> Error {
    timeout(LIMIT, running.tasks.join_next())
        .await
        .expect("a fatal projection error must reach the supervisor")
        .expect("projection tasks")
        .expect("task returned without panicking")
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn an_older_edit_reaches_controls_and_survives_restart() {
    let mut db = Database::new().await;
    let (mut driver, runtime, settings) = restore(&db).await;
    let mut running = db.projections(&runtime, settings.clone()).await.unwrap();
    assert_eq!(*running.broken_at.borrow(), None);
    catch_up(&mut db, &mut driver, &mut running.monitor).await;
    edit_history(&mut db).await;
    timeout(LIMIT, running.broken_at.wait_for(|p| *p == Some(1)))
        .await
        .unwrap()
        .unwrap();
    apply_reading(&mut driver, &mut running.monitor).await;
    assert!(held(&driver));
    let broken: Option<i64> = sqlx::query_scalar("SELECT broken_at FROM projection_audit_head")
        .fetch_one(&mut db.owner)
        .await
        .unwrap();
    assert_eq!(broken, Some(1));
    assert!(running.tasks.try_join_next().is_none());
    running.tasks.shutdown().await;
    drop(running);

    let mut reopened = db.projections(&runtime, settings).await.unwrap();
    assert_eq!(*reopened.broken_at.borrow(), Some(1));
    apply_reading(&mut driver, &mut reopened.monitor).await;
    assert!(held(&driver));
    reopened.tasks.shutdown().await;
    drop(reopened);
    drop(driver);
    db.close().await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn an_unrecordable_break_requires_shutdown_and_prevents_start() {
    let mut db = Database::new().await;
    let (mut driver, runtime, settings) = restore(&db).await;
    let mut running = db.projections(&runtime, settings.clone()).await.unwrap();
    catch_up(&mut db, &mut driver, &mut running.monitor).await;
    db.owner
        .execute(format!("REVOKE UPDATE ON projection_audit_head FROM {}_audit", db.schema).as_str())
        .await
        .unwrap();
    edit_history(&mut db).await;
    let failure = task_error(&mut running).await;
    assert!(matches!(failure, Error::Unrecorded { position: 1 }));
    let report = driver.runner.shutdown(sleep(LIMIT), async |_| {}).await.unwrap();
    assert!(report.drained);
    assert_eq!(
        driver.runner.turn(&mut running.monitor).await.unwrap(),
        Turned::ShutDown
    );
    running.tasks.shutdown().await;
    drop(running);
    assert!(matches!(
        db.projections(&runtime, settings).await,
        Err(Error::Unrecorded { position: 1 })
    ));
    drop(driver);
    db.close().await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn a_failed_scan_is_fatal_even_without_a_known_break() {
    let mut db = Database::new().await;
    let (driver, runtime, settings) = restore(&db).await;
    let mut running = db.projections(&runtime, settings.clone()).await.unwrap();
    db.owner
        .execute(format!("REVOKE SELECT ON projection_audit FROM {}_audit", db.schema).as_str())
        .await
        .unwrap();
    let failure = task_error(&mut running).await;
    assert!(matches!(failure, Error::Check));
    running.tasks.shutdown().await;
    drop(running);
    assert!(matches!(
        db.projections(&runtime, settings).await,
        Err(Error::Check)
    ));
    drop(driver);
    db.close().await;
}

async fn restore(db: &Database) -> (Driver, node_runtime::Config, Settings) {
    let secret = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(secret.path(), db.url("writer").as_str()).unwrap();
    let mut doc: serde_json::Value =
        serde_json::from_str(include_str!("../../examples/minimal.json")).unwrap();
    for key in ["writer", "current", "audit"] {
        doc["node"][key] = json!({"file": secret.path()});
    }
    doc["data_client"]["auth"]["token_file"] = json!(secret.path());
    doc["node"]["audit_source"] = json!(SOURCE.get());
    doc["node"]["audit_interval_secs"] = json!(INTERVAL_SECS);
    doc["projections-postgres"]["batch"] = json!(1);
    let config = Config::from_document(&serde_json::to_vec(&doc).unwrap()).unwrap();
    let clock = SharedClock(Arc::new(SimulatedClock::new(Timestamp::from_unix_nanos(0))));
    let driver = Driver::restore(&config, clock).await.unwrap();
    (
        driver,
        config.runtime().unwrap().0,
        serde_json::from_value(doc["projections-postgres"].take()).unwrap(),
    )
}

async fn catch_up(db: &mut Database, driver: &mut Driver, monitor: &mut AuditMonitor) {
    driver.runner.turn(monitor).await.unwrap();
    assert!(held(driver));
    apply_reading(driver, monitor).await;
    assert!(!held(driver));

    // Both cursors must pass Start and the reading, even with one record per batch.
    let end = driver.commits.borrow().get().cast_signed();
    timeout(LIMIT, async {
        loop {
            let ready: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM projection_cursor c JOIN projection_audit_head h USING (stream_id)
                 WHERE c.applied_end = $1 AND h.applied_end = $1 AND h.entries > 1)"
            )
            .bind(end)
            .fetch_one(&mut db.owner)
            .await
            .unwrap();
            if ready {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

async fn edit_history(db: &mut Database) {
    assert_eq!(
        db.owner
            .execute("UPDATE projection_audit SET detail = 'changed' WHERE position = 1")
            .await
            .unwrap()
            .rows_affected(),
        1
    );
}
