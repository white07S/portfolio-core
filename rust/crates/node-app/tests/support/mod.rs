use sqlx::{Connection, Executor, PgConnection};
use url::Url;

use super::{Roles, migrate};

pub(crate) struct Database {
    pub(crate) owner: PgConnection,
    url: Url,
    pub(crate) schema: String,
}

impl Database {
    pub(crate) async fn new() -> Self {
        let url = Url::parse(&std::env::var("JOURNAL_TEST_DATABASE_URL").unwrap()).unwrap();
        let mut owner = PgConnection::connect(url.as_str()).await.unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut owner)
            .await
            .unwrap();
        let schema = format!("audit_test_{pid}");
        let mut db = Self { owner, url, schema };
        let (writer, schema) = (db.writer(), &db.schema);
        let setup = format!(
            "CREATE SCHEMA {schema}; SET search_path = {schema};
             CREATE ROLE {writer}; CREATE ROLE {schema}_current; CREATE ROLE {schema}_audit;
             CREATE ROLE {schema}_relay"
        );
        db.owner.execute(setup.as_str()).await.unwrap();
        migrate(
            &mut db.owner,
            &Roles {
                writer: &writer,
                current: &format!("{schema}_current"),
                audit: &format!("{schema}_audit"),
                relay: Some(&format!("{schema}_relay")),
            },
        )
        .await
        .unwrap();
        db
    }

    pub(crate) fn writer(&self) -> String {
        format!("{}_writer", self.schema)
    }

    pub(crate) fn url(&self, role: &str) -> Url {
        let mut url = self.url.clone();
        let schema = &self.schema;
        url.query_pairs_mut().append_pair(
            "options",
            &format!("-c role={schema}_{role} -c search_path={schema}"),
        );
        url
    }

    pub(crate) async fn close(mut self) {
        let (writer, schema) = (self.writer(), self.schema);
        let cleanup = format!(
            "DROP SCHEMA {schema} CASCADE; DROP ROLE {writer}, {schema}_current, {schema}_audit, {schema}_relay"
        );
        self.owner.execute(cleanup.as_str()).await.unwrap();
    }
}
