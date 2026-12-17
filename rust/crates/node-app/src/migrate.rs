//! Offline installation and upgrade of one dedicated PostgreSQL schema.

use std::collections::BTreeSet;

use sqlx::{Connection, Executor, PgConnection};

/// Existing PostgreSQL role names, as stored in the catalog (without SQL quoting).
pub struct Roles<'a> {
    pub writer: &'a str,
    pub current: &'a str,
    pub audit: &'a str,
    /// Supply only for a publishing journal.
    pub relay: Option<&'a str>,
}

#[derive(Debug, thiserror::Error)]
pub enum MigrationError {
    #[error("use a dedicated schema owned and writable only by the migration role")]
    Schema,
    #[error("expected distinct, existing, unprivileged runtime roles")]
    Roles,
    #[error("unknown migration history or tables inconsistent with it")]
    History,
    #[error("schema version inconsistent with migration history")]
    Version,
    #[error("database operation failed during migration")]
    Database(#[from] sqlx::Error),
    #[error("migration commit outcome unknown; rerun the migration to check")]
    Commit(#[source] sqlx::Error),
}

type Result<T> = std::result::Result<T, MigrationError>;

// Append only. The table inventory and both version records describe the state
// immediately after each step. Zero means the version table does not exist yet.
struct Step {
    sql: &'static str,
    tables: &'static [&'static str],
    versions: (i32, i32),
}

const STEPS: &[Step] = &[
    Step {
        sql: inbox::MIGRATION,
        tables: &["inbox_receipt", "inbox_poison"],
        versions: (0, 0),
    },
    Step {
        sql: journal_postgres::MIGRATION,
        tables: &["journal_schema", "journal_stream", "journal_turn"],
        versions: (1, 0),
    },
    Step {
        sql: journal_postgres::SNAPSHOT_MIGRATION,
        tables: &["journal_snapshot"],
        versions: (2, 0),
    },
    Step {
        sql: journal_postgres::DELIVERY_MIGRATION,
        tables: &["journal_obligation"],
        versions: (3, 0),
    },
    Step {
        sql: outbox::MIGRATION,
        tables: &["outbox"],
        versions: (3, 0),
    },
    Step {
        sql: projections_postgres::MIGRATION,
        tables: &[
            "projection_schema",
            "projection_cursor",
            "projection_position",
            "projection_order",
            "projection_execution",
            "projection_hold",
        ],
        versions: (3, 1),
    },
    Step {
        sql: projections_postgres::FEE_MIGRATION,
        tables: &["projection_fee"],
        versions: (3, 2),
    },
    Step {
        sql: projections_postgres::AUDIT_MIGRATION,
        tables: &["projection_audit", "projection_audit_head"],
        versions: (3, 3),
    },
    Step {
        sql: projections_postgres::STRATEGY_RECORD_MIGRATION,
        tables: &["projection_strategy_record"],
        versions: (3, 4),
    },
];

/// Apply pending migrations and refresh grants in the owner's current schema.
/// Stop all users of the schema first. Use an idle owner connection. Changes
/// commit together with synchronous_commit on. Rerunning is safe after a lost reply.
pub async fn migrate(owner: &mut PgConnection, roles: &Roles<'_>) -> Result<()> {
    let mut tx = owner.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    if let Err(error) = install(&mut tx, roles).await {
        // A lost connection can also break rollback. Keep the installation error.
        let _ = tx.rollback().await;
        return Err(error);
    }
    tx.commit().await.map_err(MigrationError::Commit)
}

async fn install(db: &mut PgConnection, roles: &Roles<'_>) -> Result<()> {
    db.execute("SET LOCAL synchronous_commit = on; SET LOCAL statement_timeout = '60s'")
        .await?;
    // Keep pg_catalog implicitly first and put temporary objects last. The
    // shipped SQL uses unqualified names, including for version updates.
    let schema: String = sqlx::query_scalar(
        "SELECT pg_catalog.quote_ident(nspname) FROM pg_catalog.pg_namespace n
         WHERE nspname = pg_catalog.current_schema()
           AND nspowner = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = current_user)
           AND nspname !~ '^pg_' AND nspname <> 'information_schema'
           AND NOT EXISTS (SELECT FROM pg_catalog.aclexplode(n.nspacl)
                           WHERE privilege_type = 'CREATE' AND grantee <> n.nspowner)",
    )
    .fetch_optional(&mut *db)
    .await?
    .ok_or(MigrationError::Schema)?;
    db.execute(format!("SET LOCAL search_path = {schema}, pg_temp").as_str())
        .await?;
    db.execute("SELECT pg_advisory_xact_lock(hashtextextended(current_schema(), 0))")
        .await?;

    let runtime = roles.check(db).await?;
    let applied = history(db).await?;
    for (number, step) in (1_i32..).zip(STEPS).skip(applied) {
        db.execute(sqlx::raw_sql(step.sql)).await?;
        for table in step.tables {
            if *table == "journal_schema" {
                db.execute(
                    "CREATE POLICY node_upgrade ON journal_schema FOR UPDATE TO CURRENT_USER
                     USING (true) WITH CHECK (true)",
                )
                .await?;
            } else if table.starts_with("projection_") {
                force_owner_policy(db, table).await?;
            }
        }
        check_versions(db, step.versions).await?;
        sqlx::query("INSERT INTO node_migration (step, digest) VALUES ($1, sha256($2))")
            .bind(number)
            .bind(step.sql.as_bytes())
            .execute(&mut *db)
            .await?;
    }
    roles.grant(db, &schema, runtime).await
}

async fn force_owner_policy(db: &mut PgConnection, table: &str) -> Result<()> {
    let policy = format!(
        "ALTER TABLE {table} ENABLE ROW LEVEL SECURITY;
         ALTER TABLE {table} FORCE ROW LEVEL SECURITY;
         CREATE POLICY node_owner ON {table} TO CURRENT_USER USING (true) WITH CHECK (true)"
    );
    db.execute(policy.as_str()).await?;
    Ok(())
}

async fn history(db: &mut PgConnection) -> Result<usize> {
    let tables: Vec<(String, bool)> = sqlx::query_as(
        "SELECT relname::text, relkind = 'r' AND relowner = nspowner
                               AND relrowsecurity AND relforcerowsecurity
         FROM pg_class JOIN pg_namespace ON relnamespace = pg_namespace.oid
         WHERE nspname = current_schema() AND relkind IN ('r', 'p', 'f', 'v', 'm')",
    )
    .fetch_all(&mut *db)
    .await?;
    if tables.is_empty() {
        db.execute("CREATE TABLE node_migration (step integer PRIMARY KEY, digest bytea NOT NULL)")
            .await?;
        force_owner_policy(db, "node_migration").await?;
        return Ok(0);
    }
    let mut existing = BTreeSet::new();
    for (table, secured) in &tables {
        if !secured {
            return Err(MigrationError::History);
        }
        existing.insert(table.as_str());
    }
    if !existing.remove("node_migration") {
        return Err(MigrationError::History);
    }

    let scripts: Vec<_> = STEPS.iter().map(|step| step.sql.as_bytes()).collect();
    let rows: Vec<(i32, Option<bool>)> =
        sqlx::query_as("SELECT step, digest = sha256(($1::bytea[])[step]) FROM node_migration ORDER BY step")
            .bind(scripts)
            .fetch_all(&mut *db)
            .await?;
    let mut versions = (0, 0);
    for ((number, step), row) in (1_i32..).zip(STEPS).zip(&rows) {
        if *row != (number, Some(true)) || !step.tables.iter().all(|table| existing.remove(table)) {
            return Err(MigrationError::History);
        }
        versions = step.versions;
    }
    if rows.is_empty() || rows.len() > STEPS.len() || !existing.is_empty() {
        return Err(MigrationError::History);
    }
    check_versions(db, versions).await?;
    Ok(rows.len())
}

async fn check_versions(db: &mut PgConnection, (journal, projection): (i32, i32)) -> Result<()> {
    for (table, version) in [("journal_schema", journal), ("projection_schema", projection)] {
        if version != 0 {
            let actual: Vec<i32> = sqlx::query_scalar(&format!("SELECT version FROM {table}"))
                .fetch_all(&mut *db)
                .await?;
            if actual != [version] {
                return Err(MigrationError::Version);
            }
        }
    }
    Ok(())
}

impl Roles<'_> {
    async fn check(&self, db: &mut PgConnection) -> Result<Vec<String>> {
        let names: Vec<_> = [self.writer, self.current, self.audit]
            .into_iter()
            .chain(self.relay)
            .collect();
        // Dedicated roles cannot inherit or SET ROLE into another writer,
        // maintenance role or a predefined role with database-wide privileges.
        let valid: Vec<String> = sqlx::query_scalar(
            "SELECT rolname::text FROM pg_roles r
             WHERE rolname::text = ANY($1) AND rolname <> current_user AND rolname !~ '^pg_'
               AND NOT rolsuper AND NOT rolbypassrls AND NOT rolcreaterole
               AND NOT EXISTS (SELECT FROM pg_auth_members WHERE member = r.oid)",
        )
        .bind(&names)
        .fetch_all(&mut *db)
        .await?;
        if valid.len() != names.len() {
            return Err(MigrationError::Roles);
        }
        Ok(valid)
    }

    async fn grant(&self, db: &mut PgConnection, schema: &str, runtime: Vec<String>) -> Result<()> {
        // Include roles with only schema or column grants and those granted
        // access by ALTER DEFAULT PRIVILEGES. REVOKE on a table covers its columns.
        let previous: Vec<String> = sqlx::query_scalar(
            "WITH target AS (
                 SELECT oid, nspacl FROM pg_namespace WHERE nspname = current_schema()
             ), relations AS (
                 SELECT oid, relacl FROM pg_class
                 WHERE relnamespace = (SELECT oid FROM target) AND relkind IN ('r', 'S')
             ), grants AS (
                 SELECT nspacl AS acl FROM target
                 UNION ALL SELECT relacl FROM relations
                 UNION ALL SELECT attacl FROM pg_attribute JOIN relations ON attrelid = relations.oid
             )
             SELECT DISTINCT r.rolname::text FROM grants
             CROSS JOIN LATERAL aclexplode(grants.acl) privilege
             JOIN pg_roles r ON r.oid = privilege.grantee
             WHERE r.rolname <> current_user",
        )
        .fetch_all(&mut *db)
        .await?;
        let mut revoke = String::from("PUBLIC");
        for role in previous.into_iter().chain(runtime).collect::<BTreeSet<_>>() {
            revoke.push_str(", ");
            revoke.push_str(&identifier(&role));
        }
        let writer = identifier(self.writer);
        let current = identifier(self.current);
        let audit = identifier(self.audit);
        let grants = format!(
            "REVOKE USAGE ON SCHEMA {schema} FROM {revoke};
             REVOKE ALL ON ALL TABLES IN SCHEMA {schema} FROM {revoke};
             REVOKE ALL ON ALL SEQUENCES IN SCHEMA {schema} FROM {revoke};
             GRANT USAGE ON SCHEMA {schema} TO {writer}, {current}, {audit};
             GRANT SELECT ON journal_schema TO {writer};
             GRANT SELECT, INSERT ON journal_stream, journal_turn, journal_snapshot,
                 journal_obligation, inbox_receipt, inbox_poison TO {writer};
             GRANT UPDATE (committed_end, publication) ON journal_stream TO {writer};
             GRANT UPDATE (acknowledged, suppressed_by) ON journal_obligation TO {writer};
             GRANT UPDATE (alerted_at) ON inbox_poison TO {writer};
             GRANT USAGE ON SEQUENCE journal_stream_writer_key_seq, inbox_poison_id_seq TO {writer};
             GRANT SELECT ON journal_stream, journal_turn, projection_schema TO {current}, {audit};
             DROP POLICY IF EXISTS node_version ON projection_schema;
             CREATE POLICY node_version ON projection_schema FOR SELECT TO {current}, {audit} USING (true)"
        );
        db.execute(grants.as_str()).await?;

        for table in [
            "projection_cursor",
            "projection_position",
            "projection_order",
            "projection_execution",
            "projection_hold",
            "projection_fee",
        ] {
            projector(db, table, &current, true).await?;
        }
        projector(db, "projection_strategy_record", &current, false).await?;
        projector(db, "projection_audit", &audit, false).await?;
        projector(db, "projection_audit_head", &audit, true).await?;

        if let Some(relay) = self.relay {
            let relay = identifier(relay);
            let publication = format!(
                "GRANT USAGE ON SCHEMA {schema} TO {relay};
                 GRANT INSERT ON outbox TO {writer};
                 GRANT SELECT, UPDATE ON outbox TO {relay}"
            );
            db.execute(publication.as_str()).await?;
        }
        Ok(())
    }
}

async fn projector(db: &mut PgConnection, table: &str, role: &str, update: bool) -> Result<()> {
    let access = format!(
        "GRANT SELECT, INSERT ON {table} TO {role};
         DROP POLICY IF EXISTS node_read ON {table};
         CREATE POLICY node_read ON {table} FOR SELECT TO {role} USING (true);
         DROP POLICY IF EXISTS node_insert ON {table};
         CREATE POLICY node_insert ON {table} FOR INSERT TO {role} WITH CHECK (true)"
    );
    db.execute(access.as_str()).await?;
    if update {
        let advance = format!(
            "GRANT UPDATE ON {table} TO {role};
             DROP POLICY IF EXISTS node_update ON {table};
             CREATE POLICY node_update ON {table} FOR UPDATE TO {role} USING (true) WITH CHECK (true)"
        );
        db.execute(advance.as_str()).await?;
    }
    Ok(())
}

// Always quote, including role names that have special meaning in GRANT.
fn identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}
