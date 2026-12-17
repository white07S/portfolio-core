#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration fixtures fail by panicking"
)]

use std::process::Command;

use node_app::{MigrationError, Roles, migrate};
use sqlx::{Connection, Executor, PgConnection};
use url::Url;

const ROLES: Roles<'static> = Roles {
    writer: "node_test_writer",
    current: "node_test_current",
    audit: "node_test_audit",
    relay: Some("node_test_relay"),
};

fn command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_node-migrate"));
    command.args(["OWNER_URL", ROLES.writer, ROLES.current, ROLES.audit]);
    command
}

#[test]
fn command_never_prints_the_owner_url() {
    let output = command()
        .env("OWNER_URL", "invalid:example-secret")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap().trim(),
        "node-migrate: cannot connect as owner"
    );
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn migrations() {
    let url = std::env::var("JOURNAL_TEST_DATABASE_URL").expect("JOURNAL_TEST_DATABASE_URL");
    let mut db = PgConnection::connect(&url).await.unwrap();
    db.execute(
        "DROP SCHEMA IF EXISTS node_test CASCADE;
         DROP ROLE IF EXISTS node_test_owner, node_test_writer, node_test_current, node_test_audit,
             node_test_relay, node_test_bypass, node_test_member, \"node_test_\"\"writer\",
             node_test_column, node_test_schema;
         CREATE ROLE node_test_owner;
         CREATE ROLE node_test_writer;
         CREATE ROLE node_test_current;
         CREATE ROLE node_test_audit;
         CREATE ROLE node_test_relay;
         CREATE ROLE node_test_column;
         CREATE ROLE node_test_schema;
         CREATE ROLE node_test_bypass BYPASSRLS;
         CREATE ROLE node_test_member IN ROLE node_test_owner;
         CREATE ROLE \"node_test_\"\"writer\";
         CREATE SCHEMA node_test AUTHORIZATION node_test_owner;
         SET search_path = node_test;
         SET ROLE node_test_owner",
    )
    .await
    .unwrap();

    for writer in [
        "node_test_missing",
        "node_test_owner",
        "node_test_current",
        "node_test_bypass",
        "node_test_member",
        "postgres",
        "pg_write_all_data",
    ] {
        assert!(matches!(
            migrate(&mut db, &Roles { writer, ..ROLES }).await,
            Err(MigrationError::Roles)
        ));
    }
    db.execute("CREATE TABLE unexplained (id integer)").await.unwrap();
    assert!(matches!(
        migrate(&mut db, &ROLES).await,
        Err(MigrationError::History)
    ));
    db.execute("DROP TABLE unexplained").await.unwrap();

    // The owner has no BYPASSRLS. Even the version updates need working policies.
    migrate(
        &mut db,
        &Roles {
            writer: "node_test_\"writer",
            ..ROLES
        },
    )
    .await
    .unwrap();
    db.execute("SET ROLE \"node_test_\"\"writer\"; SELECT version FROM journal_schema")
        .await
        .unwrap();
    db.execute(
        "SET ROLE node_test_owner;
         GRANT UPDATE (manifest) ON journal_stream TO node_test_writer, node_test_column;
         GRANT USAGE ON SCHEMA node_test TO node_test_schema",
    )
    .await
    .unwrap();
    // The command replaces the writer and omits the relay.
    check_previous_grants(&mut db, true).await;
    let mut owner = Url::parse(&url).unwrap();
    owner
        .query_pairs_mut()
        .append_pair("options", "-c role=node_test_owner -c search_path=node_test");
    let output = command().env("OWNER_URL", owner.as_str()).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    check_previous_grants(&mut db, false).await;

    db.execute("SET ROLE node_test_writer").await.unwrap();
    denied(&mut db, "UPDATE journal_stream SET manifest = 'changed'").await;
    denied(
        &mut db,
        "INSERT INTO journal_stream (stream_id, manifest) VALUES (repeat('s',16)::bytea, 'm')",
    )
    .await;
    denied(
        &mut db,
        "INSERT INTO outbox (id, subject, payload) VALUES ('1','a','a')",
    )
    .await;
    db.execute("SET ROLE node_test_relay; SET outbox.relay = 'on'")
        .await
        .unwrap();
    denied(&mut db, "SELECT * FROM node_test.outbox").await;
    db.execute("SET ROLE node_test_owner").await.unwrap();
    let mut second = PgConnection::connect(owner.as_str()).await.unwrap();
    tokio::try_join!(migrate(&mut db, &ROLES), migrate(&mut second, &ROLES)).unwrap();
    check_schema(&mut db).await;
    check_access(&mut db).await;
    check_upgrade(&mut db).await;
}

async fn check_previous_grants(db: &mut PgConnection, expected: bool) {
    // Check object privileges as the owner so missing schema access cannot mask a stale grant.
    for sql in [
        "SELECT has_schema_privilege('node_test_relay', 'node_test', 'USAGE')",
        "SELECT has_table_privilege('node_test_relay', 'outbox', 'SELECT')",
        "SELECT has_table_privilege('node_test_relay', 'outbox', 'UPDATE')",
        "SELECT has_sequence_privilege('node_test_\"writer', 'journal_stream_writer_key_seq', 'USAGE')",
        "SELECT has_column_privilege('node_test_column', 'journal_stream', 'manifest', 'UPDATE')",
        "SELECT has_schema_privilege('node_test_schema', 'node_test', 'USAGE')",
    ] {
        let granted: bool = sqlx::query_scalar(sql).fetch_one(&mut *db).await.unwrap();
        assert_eq!(granted, expected, "{sql}");
    }
}

async fn check_schema(db: &mut PgConnection) {
    let state: (i32, i32, i64, i64, bool) = sqlx::query_as(
        "SELECT (SELECT version FROM journal_schema), (SELECT version FROM projection_schema),
            (SELECT count(*) FROM node_migration), count(*), bool_and(relrowsecurity AND relforcerowsecurity)
         FROM pg_class WHERE relnamespace = 'node_test'::regnamespace AND relkind = 'r'",
    )
    .fetch_one(&mut *db)
    .await
    .unwrap();
    assert_eq!(state, (3, 4, 9, 19, true));
}

async fn denied(db: &mut PgConnection, sql: &str) {
    let error = db.execute(sql).await.unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("42501"),
        "{sql}"
    );
}

async fn check_access(db: &mut PgConnection) {
    // All markers are on even for the wrong roles. Authorization must hold independently.
    db.execute(
        "SET journal.writer = 'on'; SET inbox.consumer = 'on'; SET outbox.relay = 'on';
         SET ROLE node_test_writer;
         SELECT version FROM journal_schema;
         INSERT INTO inbox_receipt VALUES (repeat('r',16)::bytea, 'a', '1', 'body', 'done');
         INSERT INTO inbox_poison (source, delivery_id, payload, reason) VALUES ('a','2','body','undecodable');
         UPDATE inbox_poison SET alerted_at = now();
         INSERT INTO journal_stream (stream_id, manifest) VALUES (repeat('s',16)::bytea, 'm');
         INSERT INTO journal_turn VALUES (repeat('s',16)::bytea, 1, 1, 'turn');
         UPDATE journal_stream SET committed_end = 1, publication = -1;
         INSERT INTO journal_snapshot VALUES (repeat('s',16)::bytea, 1, 'snapshot');
         INSERT INTO journal_obligation VALUES (repeat('s',16)::bytea, 1, 1, false);
         UPDATE journal_obligation SET acknowledged = true;
         INSERT INTO outbox (id, subject, payload) VALUES ('1','a','a')",
    ).await.unwrap();
    for sql in [
        "UPDATE journal_stream SET manifest = 'changed'",
        "UPDATE journal_turn SET document = 'changed'",
        "UPDATE inbox_receipt SET result = 'changed'",
        "UPDATE outbox SET sent_at = now()",
        "INSERT INTO projection_cursor VALUES (repeat('s',16)::bytea, 1)",
        "UPDATE journal_schema SET version = 4",
    ] {
        denied(db, sql).await;
    }

    db.execute(
        "SET ROLE node_test_current;
         INSERT INTO projection_cursor VALUES (repeat('s',16)::bytea, 0);
         UPDATE projection_cursor SET applied_end = 1;
         INSERT INTO projection_position VALUES ('s','v','a','i',1,1);
         UPDATE projection_position SET quantity = 2;
         INSERT INTO projection_strategy_record (stream_id, seq, at_ns, strategy_tag, code)
             VALUES (repeat('s',16)::bytea, 1, 2, 3, 4);
         SELECT * FROM projection_strategy_record",
    )
    .await
    .unwrap();
    denied(db, "DELETE FROM projection_cursor").await;
    denied(db, "UPDATE projection_schema SET version = 4").await;
    denied(db, "INSERT INTO projection_audit DEFAULT VALUES").await;

    db.execute(
        "SET ROLE node_test_audit;
         INSERT INTO projection_audit VALUES (repeat('s',16)::bytea,1,1,NULL,'manifest',0,1,NULL,NULL,
             'm',repeat('0',32)::bytea,repeat('1',32)::bytea);
         INSERT INTO projection_audit_head VALUES (repeat('s',16)::bytea,0,1,repeat('1',32)::bytea);
         UPDATE projection_audit_head SET applied_end = 1",
    )
    .await
    .unwrap();
    denied(db, "UPDATE projection_cursor SET applied_end = 2").await;
    db.execute("SET ROLE node_test_relay").await.unwrap();
    assert_eq!(
        db.execute("UPDATE outbox SET sent_at = now() WHERE id = '1'")
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    denied(
        db,
        "INSERT INTO outbox (id, subject, payload) VALUES ('2','a','a')",
    )
    .await;
    denied(db, "DELETE FROM outbox").await;

    for role in [ROLES.current, ROLES.audit, ROLES.relay.unwrap(), ROLES.writer] {
        db.execute(format!("SET ROLE {role}").as_str()).await.unwrap();
        denied(db, "UPDATE projection_audit SET detail = 'changed'").await;
        denied(db, "DELETE FROM projection_audit").await;
        denied(db, "UPDATE projection_strategy_record SET code = 5").await;
        denied(db, "DELETE FROM projection_strategy_record").await;
        if role != ROLES.current {
            denied(db, "INSERT INTO projection_strategy_record DEFAULT VALUES").await;
        }
        denied(db, "DELETE FROM node_migration").await;
        denied(db, "CREATE TABLE unexpected (id integer)").await;
        if role != ROLES.writer {
            denied(db, "UPDATE journal_stream SET committed_end = 2").await;
        }
        if role == ROLES.current || role == ROLES.audit {
            let read: (i32, i64) = sqlx::query_as(
                "SELECT version, (SELECT count(*) FROM journal_stream JOIN journal_turn USING (stream_id))
                 FROM projection_schema",
            )
            .fetch_one(&mut *db)
            .await
            .unwrap();
            assert_eq!(read, (4, 1));
        }
    }
    db.execute("SET ROLE node_test_owner").await.unwrap();
}

async fn check_upgrade(db: &mut PgConnection) {
    for (change, restore) in [
        (
            "UPDATE node_migration SET step = 10 WHERE step = 9",
            "UPDATE node_migration SET step = 9 WHERE step = 10",
        ),
        (
            "UPDATE node_migration SET step = 10 WHERE step = 2",
            "UPDATE node_migration SET step = 2 WHERE step = 10",
        ),
    ] {
        db.execute(change).await.unwrap();
        assert!(matches!(migrate(db, &ROLES).await, Err(MigrationError::History)));
        db.execute(restore).await.unwrap();
    }
    for (table, version) in [("journal_schema", 3), ("projection_schema", 4)] {
        db.execute(format!("UPDATE {table} SET version = 5").as_str())
            .await
            .unwrap();
        assert!(matches!(migrate(db, &ROLES).await, Err(MigrationError::Version)));
        db.execute(format!("UPDATE {table} SET version = {version}").as_str())
            .await
            .unwrap();
    }

    // Recreate the end of the base projection step. Reject the audit upgrade
    // after the fee step has reset the cursor and recorded its new version.
    db.execute(
        "DROP TABLE projection_strategy_record, projection_audit, projection_audit_head, projection_fee;
         DELETE FROM node_migration WHERE step > 6;
         UPDATE projection_schema SET version = 1;
         ALTER TABLE projection_schema ADD CONSTRAINT stop_upgrade CHECK (version < 3)",
    )
    .await
    .unwrap();
    assert!(matches!(
        migrate(db, &ROLES).await,
        Err(MigrationError::Database(_))
    ));
    let state: (i32, i64, i64, bool) = sqlx::query_as(
        "SELECT version, (SELECT count(*) FROM node_migration), (SELECT applied_end FROM projection_cursor),
                to_regclass('projection_fee') IS NULL FROM projection_schema",
    )
    .fetch_one(&mut *db)
    .await
    .unwrap();
    assert_eq!(state, (1, 6, 1, true));

    db.execute("ALTER TABLE projection_schema DROP CONSTRAINT stop_upgrade")
        .await
        .unwrap();
    migrate(db, &ROLES).await.unwrap();
    check_schema(db).await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM projection_cursor")
            .fetch_one(&mut *db)
            .await
            .unwrap(),
        0
    );
}
