//! The services around the node: a schema in PostgreSQL, a stream in NATS, a receiver of
//! notices, and the credential files the adapters read.

use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;

use async_nats::jetstream::{self, stream};
use http_body_util::{BodyExt as _, Empty};
use hyper::body::{Bytes, Incoming};
use journal::{BuildId, Codec, Limits, Manifest, ManifestData, ManifestId, StreamId};
use sqlx::postgres::PgConnectOptions;
use sqlx::{Connection, Executor, PgConnection};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::task::JoinSet;

pub(crate) const STREAM: StreamId = StreamId::new([1; 16]);
pub(crate) const MANIFEST: ManifestId = ManifestId::new([2; 16]);
const SCHEMA: &str = "adapter_acceptance";
const FACTS: &str = "adapter_acceptance";
pub(crate) const CONNECTOR_SUBJECT: &str = "adapter_acceptance.connector";
pub(crate) const APPROVALS_SUBJECT: &str = "adapter_acceptance.approvals";

pub(crate) fn limits() -> Limits {
    Limits::new(32, 4096, 1 << 16).unwrap()
}

pub(crate) fn codec() -> Codec {
    Codec::new(limits())
}

pub(crate) fn manifest() -> Manifest<u32, (), (), (), ()> {
    let id = BuildId::new("example").unwrap();
    let data = ManifestData {
        configuration: 1,
        definitions: (),
        calendar: (),
        initial_balances: (),
        strategy_id: id,
        build_id: id,
        initial_counters: (),
    };
    Manifest::new(STREAM, MANIFEST, data)
}

/// An empty schema of this run with every migration applied.
pub(crate) struct Database {
    options: PgConnectOptions,
}

impl Database {
    pub(crate) async fn create() -> Self {
        let options: PgConnectOptions = std::env::var("ACCEPTANCE_TEST_DATABASE_URL")
            .expect("ACCEPTANCE_TEST_DATABASE_URL")
            .parse()
            .unwrap();
        let mut admin = PgConnection::connect_with(&options).await.unwrap();
        for statement in [
            format!("DROP SCHEMA IF EXISTS {SCHEMA} CASCADE"),
            format!("CREATE SCHEMA {SCHEMA}"),
        ] {
            admin.execute(statement.as_str()).await.unwrap();
        }
        let database = Self {
            options: options.options([("search_path", SCHEMA)]),
        };
        let mut connection = database.connect().await;
        let mut tx = connection.begin().await.unwrap();
        for migration in [
            inbox::MIGRATION,
            journal_postgres::MIGRATION,
            journal_postgres::SNAPSHOT_MIGRATION,
            journal_postgres::DELIVERY_MIGRATION,
            outbox::MIGRATION,
            projections_postgres::MIGRATION,
            projections_postgres::FEE_MIGRATION,
            projections_postgres::AUDIT_MIGRATION,
            projections_postgres::STRATEGY_RECORD_MIGRATION,
        ] {
            tx.execute(sqlx::raw_sql(migration)).await.unwrap();
        }
        tx.commit().await.unwrap();
        database
    }

    pub(crate) async fn connect(&self) -> PgConnection {
        PgConnection::connect_with(&self.options).await.unwrap()
    }
}

/// An empty stream of this run; returns the broker's address and a client to publish with.
pub(crate) async fn broker() -> (String, jetstream::Context) {
    let url = std::env::var("ACCEPTANCE_TEST_NATS_URL").expect("ACCEPTANCE_TEST_NATS_URL");
    let js = jetstream::new(async_nats::connect(&url).await.unwrap());
    let _ = js.delete_stream(FACTS).await;
    js.create_stream(stream::Config {
        name: FACTS.to_owned(),
        subjects: vec![format!("{FACTS}.>")],
        ..Default::default()
    })
    .await
    .unwrap();
    (url, js)
}

pub(crate) fn facts_settings(url: &str) -> facts_nats::Settings {
    let publisher = |name: &str, subject: &str, source_tag| facts_nats::Publisher {
        name: name.to_owned(),
        subject: subject.to_owned(),
        source_tag,
    };
    facts_nats::Settings {
        urls: vec![url.to_owned()],
        stream: FACTS.to_owned(),
        consumer: "node".to_owned(),
        publishers: vec![
            publisher("connector", CONNECTOR_SUBJECT, crate::CONNECTOR.get()),
            publisher("approvals", APPROVALS_SUBJECT, crate::APPROVALS.get()),
        ],
        unknown_source_tag: 0,
        max_deliveries: 5,
        ack_wait: 5000,
        user: None,
        secret_file: None,
        inbox_prefix: None,
    }
}

/// A file of `contents` in `directory` with `mode`; returns its path.
pub(crate) fn file(directory: &tempfile::TempDir, name: &str, contents: &str, mode: u32) -> String {
    let path = directory.path().join(name);
    std::fs::write(&path, contents).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    path.to_str().unwrap().to_owned()
}

/// A local receiver of notices that keeps each body. Dropping it stops it.
pub(crate) struct Notices {
    pub(crate) url: String,
    pub(crate) bodies: Arc<Mutex<Vec<serde_json::Value>>>,
    _task: JoinSet<()>,
}

pub(crate) async fn notices() -> Notices {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/notices", listener.local_addr().unwrap());
    let bodies: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
    let kept = Arc::clone(&bodies);
    let mut task = JoinSet::new();
    task.spawn(async move {
        let mut connections = JoinSet::new();
        while let Ok((socket, _)) = listener.accept().await {
            let kept = Arc::clone(&kept);
            let service = hyper::service::service_fn(move |request: hyper::Request<Incoming>| {
                let kept = Arc::clone(&kept);
                async move {
                    let body = request.into_body().collect().await?.to_bytes();
                    kept.lock().await.push(serde_json::from_slice(&body).unwrap());
                    Ok::<_, hyper::Error>(hyper::Response::new(Empty::<Bytes>::new()))
                }
            });
            connections.spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(socket), service)
                    .await;
            });
        }
    });
    Notices {
        url,
        bodies,
        _task: task,
    }
}
