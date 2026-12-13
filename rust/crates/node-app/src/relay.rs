//! Delivery of a publishing node's outbox: checked at startup, run after `Start`.

use std::str::FromStr;
use std::time::Duration;

use async_nats::jetstream::context::GetStreamByNameErrorKind;
use async_nats::jetstream::{self, Context, response::Response};
use outbox::{Relay, RelayConfig};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Connection, PgConnection, PgPool};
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

/// Check both roles and the destination, and give the relay a pool and a client of its own.
pub(crate) async fn connect(settings: Settings<'_>, writer: &str) -> Result<Relay, Error> {
    let options = PgConnectOptions::from_str(settings.database.trim())
        .map_err(|_| Error::Connection(DATABASE))?
        // The outbox supports a transaction pooler, which keeps no statements.
        .statement_cache_capacity(0);
    let pool = PgPoolOptions::new()
        // One for the cycle and one to read what holds it back.
        .max_connections(2)
        .acquire_timeout(CONNECT)
        .connect_with(options)
        .await
        .map_err(|_| Error::Connection(DATABASE))?;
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

// The table each role resolves through its own search path, and whether it has the rights.
async fn outbox(connection: &mut PgConnection, rights: [&str; 2]) -> Result<(String, i64), Error> {
    let found: (String, Option<i64>, Option<bool>) = sqlx::query_as(
        "SELECT current_database()::text, to_regclass('outbox')::oid::bigint,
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
        (database, Some(table), Some(true)) => Ok((database, table)),
        _ => Err(Error::Grants),
    }
}

async fn check_grants(relay: &PgPool, writer: &str) -> Result<(), Error> {
    let mut writer = timeout(CONNECT, PgConnection::connect(writer.trim()))
        .await
        .map_err(|_| Error::Connection("node.writer"))?
        .map_err(|_| Error::Connection("node.writer"))?;
    let written = outbox(&mut writer, ["INSERT", "INSERT"]).await?;
    // The check is done; a failed goodbye changes nothing.
    let _ = writer.close().await;
    let mut relay = relay.acquire().await.map_err(|_| Error::Connection(DATABASE))?;
    if outbox(&mut relay, ["SELECT", "UPDATE"]).await? != written {
        return Err(Error::Grants);
    }
    Ok(())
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
            #[derive(serde::Deserialize)]
            struct Names {
                streams: Option<Vec<String>>,
            }
            let names: Response<Names> = jetstream
                .request("STREAM.NAMES", &serde_json::json!({ "subject": filter }))
                .await
                .map_err(|_| Error::Connection(BROKER))?;
            let Response::Ok(names) = names else {
                return Err(Error::Connection(BROKER));
            };
            if names.streams.unwrap_or_default().contains(&destination) {
                return Err(Error::SharedStream);
            }
        }
    }
    Ok(())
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
