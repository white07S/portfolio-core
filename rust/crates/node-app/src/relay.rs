//! Delivery of a publishing node's outbox: checked at startup, run after `Start`.

use std::str::FromStr;
use std::time::Duration;

use async_nats::jetstream::context::GetStreamByNameErrorKind;
use async_nats::jetstream::{self, Context, response::Response};
use outbox::{Relay, RelayConfig};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{PgConnection, PgPool};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use zeroize::Zeroizing;

use crate::Status;

const CONNECT: Duration = Duration::from_secs(30);
const STALL_CHECK: Duration = Duration::from_millis(500);
const DATABASE: &str = "publication.relay";
const BROKER: &str = "publication.urls";

/// Why publication could not start, or stopped.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cannot connect to {0}")]
    Connection(&'static str),
    /// The writer needs to insert into the outbox, and the relay to read and update the same
    /// table. Run the migration with a relay role.
    #[error("the writer and relay roles lack their grants on one outbox")]
    Grants,
    /// The relay must see what the writer commits: the same database of the same running server,
    /// not another server or a copy.
    #[error("publication.relay does not reach the writer's database")]
    OtherDatabase,
    #[error("no JetStream stream captures publication.subject")]
    NoStream,
    #[error("the stream that captures publication.subject also takes inbound messages")]
    SharedStream,
    #[error("the relay stopped unexpectedly")]
    Stopped,
}

pub(crate) struct Settings<'a> {
    pub(crate) database: Zeroizing<String>,
    pub(crate) urls: Vec<String>,
    pub(crate) token: Option<Zeroizing<String>>,
    pub(crate) subject: &'a contracts::Subject,
    pub(crate) inbound: Option<&'a facts_nats::Settings>,
}

/// The relay's pool, which only it uses.
pub(crate) async fn pool(database: &str) -> Result<PgPool, Error> {
    let options = PgConnectOptions::from_str(database.trim())
        .map_err(|_| Error::Connection(DATABASE))?
        // The outbox supports a transaction pooler, which keeps no statements.
        .statement_cache_capacity(0);
    PgPoolOptions::new()
        // One for the cycle and one to read what holds it back.
        .max_connections(2)
        .acquire_timeout(CONNECT)
        .connect_with(options)
        .await
        .map_err(|_| Error::Connection(DATABASE))
}

/// Check both roles and the destination, and give the relay a client of its own. `writer` is the
/// session the journal then keeps.
pub(crate) async fn connect(
    settings: Settings<'_>,
    pool: PgPool,
    writer: &mut PgConnection,
) -> Result<Relay, Error> {
    check_grants(&pool, writer).await?;
    let token = settings.token.as_ref().map(|token| token.trim());
    let client = timeout(CONNECT, facts_nats::connect_with_token(&settings.urls, token))
        .await
        .map_err(|_| Error::Connection(BROKER))?
        .map_err(|_| Error::Connection(BROKER))?;
    let jetstream = jetstream::new(client);
    check_destination(&jetstream, settings.subject.as_str(), settings.inbound).await?;
    // The defaults are accepted by `Relay::new`. Status reads stalls from the table.
    Relay::new(pool, jetstream, RelayConfig::default(), |_| {}).map_err(|_| Error::Stopped)
}

// The table a role resolves through its own search path, if it has the rights on it.
async fn outbox(connection: &mut PgConnection, rights: [&str; 2]) -> Result<i64, Error> {
    let found: (Option<i64>, Option<bool>) = sqlx::query_as(
        "SELECT to_regclass('outbox')::oid::bigint,
             has_table_privilege(to_regclass('outbox'), $1)
             AND has_table_privilege(to_regclass('outbox'), $2)",
    )
    .bind(rights[0])
    .bind(rights[1])
    .persistent(false)
    .fetch_one(connection)
    .await
    .map_err(|_| Error::Grants)?;
    match found {
        (Some(table), Some(true)) => Ok(table),
        _ => Err(Error::Grants),
    }
}

async fn check_grants(relay: &PgPool, writer: &mut PgConnection) -> Result<(), Error> {
    let written = outbox(writer, ["INSERT", "INSERT"]).await?;
    check_same_database(relay, writer).await?;
    let mut relay = relay.acquire().await.map_err(|_| Error::Connection(DATABASE))?;
    // In one database, the same id is the same table.
    if outbox(&mut relay, ["SELECT", "UPDATE"]).await? != written {
        return Err(Error::Grants);
    }
    Ok(())
}

// A copy has the same names and ids, so ask what only the same database of the same running server
// can answer: whether it sees a lock the writer holds.
async fn check_same_database(relay: &PgPool, writer: &mut PgConnection) -> Result<(), Error> {
    let writer_failed = |_| Error::Connection("node.writer");
    let key: i64 = sqlx::query_scalar("SELECT hashtextextended(gen_random_uuid()::text, 0)")
        .persistent(false)
        .fetch_one(&mut *writer)
        .await
        .map_err(writer_failed)?;
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(key)
        .persistent(false)
        .execute(&mut *writer)
        .await
        .map_err(writer_failed)?;
    let seen = find_taken(relay, key).await;
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(key)
        .persistent(false)
        .execute(writer)
        .await
        .map_err(writer_failed)?;
    seen
}

// The relay's side of that question: it must not get the lock the writer holds.
async fn find_taken(relay: &PgPool, key: i64) -> Result<(), Error> {
    // A transaction of its own, so that a pooler serves it and the lock ends with it.
    let free: Result<bool, sqlx::Error> = async {
        let mut tx = relay.begin().await?;
        let free = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
            .bind(key)
            .persistent(false)
            .fetch_one(&mut *tx)
            .await?;
        tx.rollback().await?;
        Ok(free)
    }
    .await;
    match free {
        Ok(false) => Ok(()),
        Ok(true) => Err(Error::OtherDatabase),
        Err(_) => Err(Error::Connection(DATABASE)),
    }
}

/// The stream that stores the events must take no inbound message: the node's consumer reads the
/// whole of its stream. The server decides which subjects a stream takes.
async fn check_destination(
    jetstream: &Context,
    subject: &str,
    inbound: Option<&facts_nats::Settings>,
) -> Result<(), Error> {
    let destination = jetstream.stream_by_subject(subject).await.map_err(|error| {
        if error.kind() == GetStreamByNameErrorKind::NotFound {
            Error::NoStream
        } else {
            Error::Connection(BROKER)
        }
    })?;
    let Some(inbound) = inbound else {
        return Ok(());
    };
    // The converse: the inbound stream does not take the destination.
    if inbound.stream == destination {
        return Err(Error::SharedStream);
    }
    for publisher in &inbound.publishers {
        for filter in [publisher.subject.clone(), format!("{}.>", publisher.subject)] {
            if takes(jetstream, &filter, &destination).await? {
                return Err(Error::SharedStream);
            }
        }
    }
    Ok(())
}

/// One page of the server's stream names.
#[derive(serde::Deserialize)]
struct Names {
    total: usize,
    offset: usize,
    streams: Option<Vec<String>>,
}

impl Names {
    /// Where the page after the one asked for at `asked` starts, or `None` once every name is
    /// read. A page from elsewhere, or an empty one short of the total, leaves names unread.
    fn next(&self, asked: usize) -> Result<Option<usize>, Error> {
        let count = self.streams.as_ref().map_or(0, Vec::len);
        let read = asked.saturating_add(count);
        if self.offset != asked || (count == 0 && read < self.total) {
            return Err(Error::Connection(BROKER));
        }
        Ok((read < self.total).then_some(read))
    }
}

// Whether `stream` is among those the server names for `filter`. The client's own listing takes no
// filter, so read the pages here.
async fn takes(jetstream: &Context, filter: &str, stream: &str) -> Result<bool, Error> {
    let mut offset = 0;
    loop {
        let page: Response<Names> = jetstream
            .request(
                "STREAM.NAMES",
                &serde_json::json!({ "subject": filter, "offset": offset }),
            )
            .await
            .map_err(|_| Error::Connection(BROKER))?;
        let Response::Ok(page) = page else {
            return Err(Error::Connection(BROKER));
        };
        if page.streams.iter().flatten().any(|name| name == stream) {
            return Ok(true);
        }
        match page.next(offset)? {
            Some(next) => offset = next,
            None => return Ok(false),
        }
    }
}

/// The relay's task, empty without publication. Dropping it aborts the cycle, which leaves its
/// marks uncommitted.
pub(crate) struct Task {
    stop: watch::Sender<bool>,
    task: JoinSet<()>,
}

impl Task {
    pub(crate) fn start(relay: Option<Relay>, status: watch::Sender<Status>) -> Self {
        let (stop, stopped) = watch::channel(false);
        let mut task = JoinSet::new();
        if let Some(relay) = relay {
            task.spawn(run(relay, status, stopped));
        }
        Self { stop, task }
    }

    /// Ready only if the relay ends by itself. Pending forever without publication.
    pub(crate) async fn failed(&mut self) -> Error {
        if self.task.join_next().await.is_none() {
            std::future::pending::<()>().await;
        }
        Error::Stopped
    }

    pub(crate) fn stop(&self) {
        self.stop.send_replace(true);
    }

    /// Let the current cycle finish until `deadline`, then abandon it for recovery.
    pub(crate) async fn join(&mut self, deadline: impl Future<Output = ()>) {
        tokio::select! {
            _ = self.task.join_next() => {}
            () = deadline => {}
        }
        self.task.shutdown().await;
    }
}

// Returning is a failure unless a stop was asked for.
async fn run(relay: Relay, status: watch::Sender<Status>, mut stopped: watch::Receiver<bool>) {
    let mut started = status.subscribe();
    tokio::select! {
        biased;
        _ = stopped.wait_for(|stop| *stop) => return,
        result = started.wait_for(|status| status.started) => if result.is_err() { return },
    }
    let stop = async {
        // A dropped sender also ends the run.
        let _ = stopped.wait_for(|stop| *stop).await;
    };
    tokio::select! {
        _ = relay.run(stop) => {}
        () = watch_stall(&relay, &status) => {}
    }
}

// Returns when the outbox cannot be read.
async fn watch_stall(relay: &Relay, status: &watch::Sender<Status>) {
    while let Ok(stall) = relay.stall().await {
        status.send_if_modified(|s| std::mem::replace(&mut s.publication_stall, stall) != stall);
        sleep(STALL_CHECK).await;
    }
}

#[cfg(test)]
mod tests {
    use async_nats::jetstream::stream;
    use sqlx::{Connection, Executor};

    use super::*;

    fn inbound(stream: &str, subject: &str) -> facts_nats::Settings {
        serde_json::from_value(serde_json::json!({
            "urls": ["nats://127.0.0.1:4222"], "stream": stream, "consumer": "node",
            "publishers": [{"name": "connector", "subject": subject, "source_tag": 1}],
            "ack_wait": 1000
        }))
        .unwrap()
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL with database creation"]
    async fn a_copy_of_the_writers_database_is_refused() {
        let url = std::env::var("JOURNAL_TEST_DATABASE_URL").expect("JOURNAL_TEST_DATABASE_URL");
        let mut admin = PgConnection::connect(&url).await.unwrap();
        let original = format!("relay_original_{}", std::process::id());
        let copy = format!("relay_copy_{}", std::process::id());
        let database = |name: &str| {
            let mut url = url::Url::parse(&url).unwrap();
            url.set_path(name);
            url.to_string()
        };
        let create = format!("CREATE DATABASE {original}");
        admin.execute(create.as_str()).await.unwrap();
        let mut writer = PgConnection::connect(&database(&original)).await.unwrap();
        writer.execute(sqlx::raw_sql(outbox::MIGRATION)).await.unwrap();
        // A template must have no session. The copy keeps every id.
        writer.close().await.unwrap();
        let create = format!("CREATE DATABASE {copy} TEMPLATE {original}");
        admin.execute(create.as_str()).await.unwrap();
        let mut writer = PgConnection::connect(&database(&original)).await.unwrap();

        let other = pool(&database(&copy)).await.unwrap();
        let result = check_grants(&other, &mut writer).await;
        assert!(matches!(result, Err(Error::OtherDatabase)), "{result:?}");
        let same = pool(&database(&original)).await.unwrap();
        check_grants(&same, &mut writer).await.unwrap();

        other.close().await;
        same.close().await;
        writer.close().await.unwrap();
        for name in [copy, original] {
            let drop = format!("DROP DATABASE {name} WITH (FORCE)");
            admin.execute(drop.as_str()).await.unwrap();
        }
    }

    // One database, so every name and id agrees: only the lock decides.
    #[tokio::test]
    #[ignore = "needs PostgreSQL at JOURNAL_TEST_DATABASE_URL"]
    async fn the_relay_is_refused_unless_it_finds_the_writers_lock_taken() {
        let url = std::env::var("JOURNAL_TEST_DATABASE_URL").expect("JOURNAL_TEST_DATABASE_URL");
        let mut writer = PgConnection::connect(&url).await.unwrap();
        let relay = pool(&url).await.unwrap();
        // A key no other test of this run or another uses.
        let key: i64 = sqlx::query_scalar("SELECT hashtextextended(gen_random_uuid()::text, 0)")
            .fetch_one(&mut writer)
            .await
            .unwrap();

        let result = find_taken(&relay, key).await;
        assert!(matches!(result, Err(Error::OtherDatabase)), "{result:?}");
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(key)
            .execute(&mut writer)
            .await
            .unwrap();
        find_taken(&relay, key).await.unwrap();

        relay.close().await;
        writer.close().await.unwrap();
    }

    #[test]
    fn a_listing_that_leaves_names_unread_is_an_error() {
        let next = |total, offset, count, asked| {
            let streams = Some(vec![String::new(); count]);
            Names {
                total,
                offset,
                streams,
            }
            .next(asked)
        };
        assert!(matches!(next(1025, 0, 1024, 0), Ok(Some(1024))));
        assert!(matches!(next(1025, 1024, 1, 1024), Ok(None)));
        assert!(matches!(next(0, 0, 0, 0), Ok(None)));
        // Empty short of the total, then the first page again.
        assert!(next(1025, 1024, 0, 1024).is_err());
        assert!(next(1025, 0, 1024, 1024).is_err());
        let missing: Names = serde_json::from_str(r#"{"total":1,"offset":0}"#).unwrap();
        assert!(missing.next(0).is_err());
    }

    // The server names at most 1024 streams in a page, in name order.
    #[tokio::test]
    #[ignore = "needs NATS with JetStream at OUTBOX_TEST_NATS_URL"]
    async fn a_match_on_a_later_page_of_stream_names_is_found() {
        let url = std::env::var("OUTBOX_TEST_NATS_URL").expect("OUTBOX_TEST_NATS_URL");
        let js = jetstream::new(async_nats::connect(url).await.unwrap());
        let run = format!("relay_paged_{}", std::process::id());
        let destination = format!("{run}.out");
        let mut streams: Vec<_> = (0..1024)
            .map(|n| (format!("{run}_{n:04}"), vec![format!("{run}.in.s{n}")]))
            .collect();
        // Sorts after the others.
        streams.push((
            format!("{run}_last"),
            vec![destination.clone(), format!("{run}.in.last")],
        ));
        for (name, subjects) in &streams {
            js.create_stream(stream::Config {
                name: name.clone(),
                subjects: subjects.clone(),
                storage: stream::StorageType::Memory,
                ..Default::default()
            })
            .await
            .unwrap();
        }
        let facts = inbound("facts", &format!("{run}.in"));
        let result = check_destination(&js, &destination, Some(&facts)).await;
        for (name, _) in &streams {
            js.delete_stream(name).await.unwrap();
        }
        assert!(matches!(result, Err(Error::SharedStream)), "{result:?}");
    }

    #[tokio::test]
    #[ignore = "needs NATS with JetStream at OUTBOX_TEST_NATS_URL"]
    async fn the_destination_stream_takes_no_inbound_subject() {
        let url = std::env::var("OUTBOX_TEST_NATS_URL").expect("OUTBOX_TEST_NATS_URL");
        let js = jetstream::new(async_nats::connect(url).await.unwrap());
        let _ = js.delete_stream("relay_shared").await;
        // Wildcards, so that only the server's own matching can tell.
        js.create_stream(stream::Config {
            name: "relay_shared".into(),
            subjects: vec!["relay-shared.out".into(), "relay-shared.*.venue".into()],
            ..Default::default()
        })
        .await
        .unwrap();
        let check = async |facts: Option<facts_nats::Settings>| {
            check_destination(&js, "relay-shared.out", facts.as_ref()).await
        };
        assert!(check(None).await.is_ok());
        assert!(check(Some(inbound("facts", "relay-elsewhere"))).await.is_ok());
        for (stream, subject) in [
            ("relay_shared", "relay-elsewhere"),
            // Below the publisher's subject, then the subject itself.
            ("facts", "relay-shared.in"),
            ("facts", "relay-shared.in.venue"),
        ] {
            let result = check(Some(inbound(stream, subject))).await;
            assert!(
                matches!(result, Err(Error::SharedStream)),
                "{subject}: {result:?}"
            );
        }
        assert!(matches!(
            check_destination(&js, "relay-nowhere", None).await,
            Err(Error::NoStream)
        ));
        js.delete_stream("relay_shared").await.unwrap();
    }
}
