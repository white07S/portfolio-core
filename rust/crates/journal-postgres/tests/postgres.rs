#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "integration fixtures and assertions fail by panicking"
)]
//! Real PostgreSQL tests; see the crate README for the disposable database command.

#[path = "postgres/delivery.rs"]
mod delivery;

use contracts::{EventId, Source};
use inbox::{Delivery, ReceiptRef};
use journal::test_support::{self, *};
use journal::*;
use journal_postgres::{Error, InputReceipt, OpenReaderError, PostgresJournal, PostgresReader, source_key};
use sqlx::postgres::PgConnectOptions;
use sqlx::{Connection, Executor, PgConnection};

struct Env {
    options: PgConnectOptions,
    schema: String,
    admin: PgConnection,
}

impl Env {
    async fn new(name: &str) -> Self {
        let mut env = Self::without_snapshots(name).await;
        env.migrate_snapshots().await;
        env.migrate_delivery().await;
        env
    }

    async fn migrate_delivery(&mut self) {
        let mut tx = self.admin.begin().await.unwrap();
        for migration in [journal_postgres::DELIVERY_MIGRATION, outbox::MIGRATION] {
            tx.execute(sqlx::raw_sql(migration)).await.unwrap();
        }
        tx.commit().await.unwrap();
        for grant in [
            "GRANT SELECT, INSERT ON journal_obligation TO journal_test_app",
            "GRANT UPDATE (acknowledged, suppressed_by) ON journal_obligation TO journal_test_app",
            "GRANT UPDATE (publication) ON journal_stream TO journal_test_app",
            "GRANT INSERT ON outbox TO journal_test_app",
        ] {
            self.admin.execute(grant).await.unwrap();
        }
    }

    async fn migrate_snapshots(&mut self) {
        let mut tx = self.admin.begin().await.unwrap();
        tx.execute(sqlx::raw_sql(journal_postgres::SNAPSHOT_MIGRATION))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        self.admin
            .execute("GRANT SELECT, INSERT ON journal_snapshot TO journal_test_app")
            .await
            .unwrap();
    }

    async fn without_snapshots(name: &str) -> Self {
        let options: PgConnectOptions = std::env::var("JOURNAL_TEST_DATABASE_URL")
            .expect("JOURNAL_TEST_DATABASE_URL")
            .parse()
            .unwrap();
        let mut admin = PgConnection::connect_with(&options).await.unwrap();
        let schema = format!("journal_test_{name}");
        admin
            .execute(format!("DROP SCHEMA IF EXISTS {schema} CASCADE").as_str())
            .await
            .unwrap();
        admin
            .execute(format!("CREATE SCHEMA {schema}").as_str())
            .await
            .unwrap();
        admin
            .execute(format!("SET search_path = {schema}").as_str())
            .await
            .unwrap();
        let mut tx = admin.begin().await.unwrap();
        tx.execute(sqlx::raw_sql(inbox::MIGRATION)).await.unwrap();
        tx.execute(sqlx::raw_sql(journal_postgres::MIGRATION))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        admin.execute("DO $$ BEGIN CREATE ROLE journal_test_app NOSUPERUSER NOBYPASSRLS; EXCEPTION WHEN duplicate_object THEN NULL; END $$").await.unwrap();
        admin
            .execute(format!("GRANT USAGE ON SCHEMA {schema} TO journal_test_app").as_str())
            .await
            .unwrap();
        admin.execute("GRANT SELECT ON journal_schema, journal_stream, journal_turn, inbox_receipt TO journal_test_app").await.unwrap();
        admin
            .execute("GRANT INSERT ON journal_stream, journal_turn, inbox_receipt TO journal_test_app")
            .await
            .unwrap();
        admin
            .execute("GRANT UPDATE (committed_end) ON journal_stream TO journal_test_app")
            .await
            .unwrap();
        admin
            .execute("GRANT USAGE ON SEQUENCE journal_stream_writer_key_seq TO journal_test_app")
            .await
            .unwrap();
        Self {
            options,
            schema,
            admin,
        }
    }

    async fn connection(&self) -> PgConnection {
        let mut connection = PgConnection::connect_with(&self.options).await.unwrap();
        connection
            .execute(format!("SET search_path = {}", self.schema).as_str())
            .await
            .unwrap();
        connection.execute("SET ROLE journal_test_app").await.unwrap();
        // Force the adapter to override both defaults explicitly.
        connection.execute("SET synchronous_commit = off").await.unwrap();
        connection
            .execute("SET default_transaction_isolation = 'repeatable read'")
            .await
            .unwrap();
        connection
    }

    async fn open(&self) -> PostgresJournal {
        PostgresJournal::open(self.connection().await, codec(), &manifest())
            .await
            .unwrap()
    }

    async fn counts(&mut self) -> (i64, i64, i64) {
        sqlx::query_as("SELECT (SELECT count(*) FROM journal_turn), (SELECT count(*) FROM inbox_receipt), (SELECT coalesce(max(committed_end), 0) FROM journal_stream)")
            .fetch_one(&mut self.admin).await.unwrap()
    }
}

struct Input {
    source: Source,
    id: EventId,
    payload: Vec<u8>,
    reference: ReceiptRef,
}
impl Input {
    fn new(id: &str, reference: u8, payload: &[u8]) -> Self {
        Self {
            source: Source::new("example-feed").unwrap(),
            id: EventId::new(id).unwrap(),
            payload: payload.to_vec(),
            reference: ReceiptRef([reference; 16]),
        }
    }
    fn receipt(&self, index: usize) -> InputReceipt<'_> {
        InputReceipt {
            index,
            reference: self.reference,
            delivery: Delivery {
                source: &self.source,
                delivery_id: &self.id,
                payload: &self.payload,
            },
        }
    }
    fn turn(&self, first: u64) -> Turn<String, String> {
        turn(
            first,
            Some(source_key(self.reference).unwrap().as_str()),
            "input",
            "output",
        )
    }
}

async fn received(
    store: &mut PostgresJournal,
    end: u64,
    turns: &[Turn<String, String>],
    receipts: &[InputReceipt<'_>],
) -> Result<Appended, Error> {
    store
        .append_with_receipts(
            Append {
                expected_end: seq(end),
                turns,
                obligations: &[],
            },
            receipts,
        )
        .await
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn shared_append_read_contract() {
    let env = Env::new("contract").await;
    let mut store = env.open().await;
    let first = Input::new("event-1", 1, b"first");
    let different = Input::new("event-1", 1, b"different");
    let receipts = [first.receipt(0), different.receipt(1)];
    test_support::framing_before_receipts(source_key(first.reference).unwrap().as_str(), async |append| {
        store
            .append_with_receipts(append, &receipts)
            .await
            .map_err(Into::into)
    })
    .await;
    test_support::append_and_read(store).await;
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn retries_redeliveries_conflicts_and_reopen() {
    let mut env = Env::new("receipts").await;
    let mut store = env.open().await;
    let first = Input::new("event-1", 1, br#"{"value":1}"#);
    // Include a zero-output NotApplied turn: acknowledgement retains the reconciliation result.
    let input = first.turn(1).input().clone();
    let first_turn = Turn::new(MANIFEST, input, vec![], Disposition::NotApplied).unwrap();
    let second = Input::new("event-2", 2, b"second");
    let batch = [first_turn, second.turn(2)];
    assert_eq!(
        received(&mut store, 0, &batch, &[first.receipt(0), second.receipt(1)])
            .await
            .unwrap(),
        Appended::Committed { end: seq(3) }
    );
    store.close().await.unwrap();
    let mut store = env.open().await;
    assert_eq!(read(&mut store, 0).await, (batch.to_vec(), seq(3)));
    assert_eq!(
        received(&mut store, 0, &batch, &[first.receipt(0), second.receipt(1)])
            .await
            .unwrap(),
        Appended::Retried { end: seq(3) }
    );

    let redelivery = Input::new("event-1", 3, br#"{"value":1}"#);
    for (end, at) in [(3, 4), (1, 2), (10, 11)] {
        assert_eq!(
            received(&mut store, end, &[redelivery.turn(at)], &[redelivery.receipt(0)])
                .await
                .unwrap(),
            Appended::AlreadyRecorded {
                index: 0,
                original: TurnId::new(seq(1)).unwrap(),
                end: seq(1)
            }
        );
    }
    // Exact bytes are authoritative: even JSON whitespace changes are a conflict.
    let conflict = Input::new("event-1", 4, br#"{ "value": 1 }"#);
    assert!(matches!(
        received(&mut store, 10, &[conflict.turn(11)], &[conflict.receipt(0)]).await,
        Err(Error::Store(StoreError::ReceiptConflict { index: 0 }))
    ));
    let changed = turn(
        1,
        Some(source_key(first.reference).unwrap().as_str()),
        "input",
        "changed",
    );
    assert!(
        matches!(received(&mut store, 0, &[changed], &[first.receipt(0)]).await,
        Err(Error::Store(StoreError::PositionConflict { committed_end })) if committed_end == seq(3))
    );
    assert!(matches!(
        append(&mut store, 8, &[turn(9, None, "new", "output")], &[]).await,
        Err(StoreError::PositionConflict { .. })
    ));
    assert_eq!(env.counts().await, (2, 2, 3));
    let result: Vec<u8> =
        sqlx::query_scalar("SELECT result FROM inbox_receipt WHERE delivery_id = 'event-1'")
            .fetch_one(&mut env.admin)
            .await
            .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&result).unwrap()["disposition"],
        "not_applied"
    );
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn duplicate_batches_roll_back_new_receipts_and_conflicts_win() {
    let mut env = Env::new("batch").await;
    let mut store = env.open().await;
    let first = Input::new("first", 1, b"original");
    received(&mut store, 0, &[first.turn(1)], &[first.receipt(0)])
        .await
        .unwrap();
    let fresh = Input::new("fresh", 2, b"new");
    let again = Input::new("first", 3, b"original");
    assert_eq!(
        received(
            &mut store,
            2,
            &[fresh.turn(3), again.turn(5)],
            &[fresh.receipt(0), again.receipt(1)]
        )
        .await
        .unwrap(),
        Appended::AlreadyRecorded {
            index: 1,
            original: TurnId::new(seq(1)).unwrap(),
            end: seq(2)
        }
    );
    assert_eq!(env.counts().await, (1, 1, 2));
    let conflict = Input::new("first", 4, b"changed");
    assert!(matches!(
        received(
            &mut store,
            2,
            &[fresh.turn(3), conflict.turn(5)],
            &[fresh.receipt(0), conflict.receipt(1)]
        )
        .await,
        Err(Error::Store(StoreError::ReceiptConflict { index: 1 }))
    ));
    assert_eq!(env.counts().await, (1, 1, 2));
    for payload in [b"new".as_slice(), b"changed"] {
        let repeated = Input::new("fresh", 5, payload);
        assert!(
            received(
                &mut store,
                2,
                &[fresh.turn(3), repeated.turn(5)],
                &[fresh.receipt(0), repeated.receipt(1)]
            )
            .await
            .is_err()
        );
    }
    // A reference collision must not look like a duplicate delivery.
    let collision = Input::new("different-event", 1, b"original");
    assert!(matches!(
        received(&mut store, 2, &[collision.turn(3)], &[collision.receipt(0)]).await,
        Err(Error::Database(_))
    ));
    received(&mut store, 2, &[fresh.turn(3)], &[fresh.receipt(0)])
        .await
        .unwrap();
    assert_eq!(env.counts().await, (2, 2, 4));
    // External identities exceed the fixed source key and remain byte-for-byte durable.
    let mut scoped = Input::new(&"e".repeat(256), 6, b"new source");
    scoped.source = Source::new("s".repeat(256)).unwrap();
    received(&mut store, 4, &[scoped.turn(5)], &[scoped.receipt(0)])
        .await
        .unwrap();
    let identity: (String, String, Vec<u8>) =
        sqlx::query_as("SELECT source, delivery_id, payload FROM inbox_receipt WHERE reference = $1")
            .bind(scoped.reference.0.as_slice())
            .fetch_one(&mut env.admin)
            .await
            .unwrap();
    assert_eq!(
        identity,
        (
            scoped.source.as_str().to_owned(),
            scoped.id.as_str().to_owned(),
            scoped.payload
        )
    );
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn failed_statements_and_failed_commit_leave_no_partial_batch() {
    let mut env = Env::new("rollback").await;
    let mut store = env.open().await;
    let first = Input::new("first", 1, b"first");
    let second = Input::new("second", 2, b"second");
    let batch = [first.turn(1), second.turn(3)];
    env.admin
        .execute("ALTER TABLE journal_turn ADD CONSTRAINT inject_failure CHECK (end_seq < 4)")
        .await
        .unwrap();
    assert!(matches!(
        received(&mut store, 0, &batch, &[first.receipt(0), second.receipt(1)]).await,
        Err(Error::Database(_))
    ));
    assert_eq!(env.counts().await, (0, 0, 0));
    env.admin
        .execute("ALTER TABLE journal_turn DROP CONSTRAINT inject_failure")
        .await
        .unwrap();
    // A deferred trigger fails only during COMMIT, after all candidate writes succeeded.
    env.admin.execute(sqlx::raw_sql("CREATE FUNCTION fail_commit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected commit failure'; END $$; CREATE CONSTRAINT TRIGGER fail_commit AFTER INSERT ON journal_turn DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION fail_commit();")).await.unwrap();
    assert!(matches!(
        received(&mut store, 0, &batch, &[first.receipt(0), second.receipt(1)]).await,
        Err(Error::Store(StoreError::UnknownOutcome))
    ));
    store.close().await.unwrap();
    assert_eq!(env.counts().await, (0, 0, 0));
    env.admin
        .execute("DROP TRIGGER fail_commit ON journal_turn")
        .await
        .unwrap();
    let mut store = env.open().await;
    received(&mut store, 0, &batch, &[first.receipt(0), second.receipt(1)])
        .await
        .unwrap();
    // Simulate process death after commit but before the caller retains/acknowledges its result.
    store.close().await.unwrap();
    let mut reopened = env.open().await;
    assert_eq!(
        received(&mut reopened, 0, &batch, &[first.receipt(0), second.receipt(1)])
            .await
            .unwrap(),
        Appended::Retried { end: seq(4) }
    );
    assert_eq!(env.counts().await, (2, 2, 4));
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn exclusive_writer_manifest_and_dead_session() {
    let mut env = Env::new("ownership").await;
    let left = env.connection().await;
    let right = env.connection().await;
    let initial = manifest();
    let (a, b) = tokio::join!(
        PostgresJournal::open(left, codec(), &initial),
        PostgresJournal::open(right, codec(), &initial)
    );
    let owner = match (a, b) {
        (Ok(owner), Err(Error::WriterBusy)) | (Err(Error::WriterBusy), Ok(owner)) => owner,
        outcomes => panic!("expected one exclusive owner, got {outcomes:?}"),
    };
    owner.close().await.unwrap();
    let mut connection = env.connection().await;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut connection)
        .await
        .unwrap();
    let mut owner = PostgresJournal::open(connection, codec(), &manifest())
        .await
        .unwrap();
    append(&mut owner, 0, &[turn(1, None, "first", "output")], &[])
        .await
        .unwrap();
    let killed: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, 5000)")
        .bind(pid)
        .fetch_one(&mut env.admin)
        .await
        .unwrap();
    assert!(killed);
    assert!(
        append(&mut owner, 2, &[turn(3, None, "stale", "output")], &[])
            .await
            .is_err()
    );
    let mut replacement = env.open().await;
    assert_eq!(read(&mut replacement, 0).await.1, seq(2));
    replacement.close().await.unwrap();
    let wrong = Manifest::new(STREAM, ManifestId::new([9; 16]), manifest().data().clone());
    assert!(matches!(
        PostgresJournal::open(env.connection().await, codec(), &wrong).await,
        Err(Error::Store(StoreError::WrongStream))
    ));
    env.admin
        .execute("UPDATE journal_schema SET version = 4")
        .await
        .unwrap();
    assert!(matches!(
        PostgresJournal::open(env.connection().await, codec(), &manifest()).await,
        Err(Error::SchemaVersion)
    ));
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn reader_requires_an_existing_stream_and_exact_manifest() {
    let mut env = Env::new("reader_open").await;
    assert!(matches!(
        PostgresReader::open(env.connection().await, codec(), &manifest()).await,
        Err(OpenReaderError::NoSuchStream)
    ));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM journal_stream")
        .fetch_one(&mut env.admin)
        .await
        .unwrap();
    assert_eq!(count, 0);

    env.open().await.close().await.unwrap();
    let mut changed = manifest().data().clone();
    changed.build_id = BuildId::new("build-v2").unwrap();
    let wrong = Manifest::new(STREAM, MANIFEST, changed);
    assert!(matches!(
        PostgresReader::open(env.connection().await, codec(), &wrong).await,
        Err(OpenReaderError::Journal(Error::Store(StoreError::WrongStream)))
    ));
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn reader_and_writer_exclude_each_other_across_pages() {
    let env = Env::new("reader_lock").await;
    let mut writer = env.open().await;
    let turns = [turn(1, None, "a", "b"), turn(3, None, "c", "d")];
    append(&mut writer, 0, &turns, &[]).await.unwrap();
    assert!(matches!(
        PostgresReader::open(env.connection().await, codec(), &manifest()).await,
        Err(OpenReaderError::Journal(Error::WriterBusy))
    ));
    writer.close().await.unwrap();

    let mut reader = PostgresReader::open(env.connection().await, codec(), &manifest())
        .await
        .unwrap();
    let mut bytes = vec![0; codec().limits().turn_bytes()];
    let mut frames = [Frame::default()];
    let mut after = RecordSeq::BEFORE_FIRST;
    for turn in turns {
        let page = reader.read(after, &mut bytes, &mut frames).await.unwrap();
        assert_eq!(
            page,
            Page {
                turns: 1,
                committed_end: seq(4)
            }
        );
        assert_eq!(frames[0].end, turn.footer().end);
        assert_eq!(codec().decode_turn(&bytes[..frames[0].len]).unwrap(), turn);
        after = frames[0].end;
        assert!(matches!(
            PostgresJournal::open(env.connection().await, codec(), &manifest()).await,
            Err(Error::WriterBusy)
        ));
    }
    reader.close().await.unwrap();
    env.open().await.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn reader_with_only_select_in_read_only_transactions() {
    let mut env = Env::new("reader_grants").await;
    let mut writer = env.open().await;
    append(&mut writer, 0, &[turn(1, None, "in", "out")], &[])
        .await
        .unwrap();
    let mut expected = vec![0; codec().limits().turn_bytes()];
    let mut expected_frames = [Frame::default()];
    let page = writer
        .read(seq(0), &mut expected, &mut expected_frames)
        .await
        .unwrap();
    writer.close().await.unwrap();

    // Restrict the existing non-owner role in this test's schema alone.
    for statement in [
        format!(
            "REVOKE ALL ON ALL TABLES IN SCHEMA {} FROM journal_test_app",
            env.schema
        ),
        format!(
            "REVOKE ALL ON ALL SEQUENCES IN SCHEMA {} FROM journal_test_app",
            env.schema
        ),
        "GRANT SELECT ON journal_schema, journal_stream, journal_turn TO journal_test_app".to_owned(),
    ] {
        env.admin.execute(statement.as_str()).await.unwrap();
    }
    let mut connection = env.connection().await;
    connection
        .execute("SET default_transaction_read_only = on")
        .await
        .unwrap();
    let mut reader = PostgresReader::open(connection, codec(), &manifest())
        .await
        .unwrap();
    let mut bytes = vec![0; expected.len()];
    let mut frames = [Frame::default()];
    assert!(matches!(
        reader.read(seq(1), &mut bytes, &mut frames).await,
        Err(StoreError::NotATurnEnd)
    ));
    assert_eq!(reader.read(seq(0), &mut bytes, &mut frames).await.unwrap(), page);
    assert_eq!(frames, expected_frames);
    assert_eq!(bytes, expected);
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn rls_grants_and_sync() {
    let mut env = Env::new("guards").await;
    // Abort if the adapter fails to force sync durability inside its write transaction.
    env.admin.execute(sqlx::raw_sql("CREATE FUNCTION check_sync() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF current_setting('synchronous_commit') <> 'on' THEN RAISE EXCEPTION 'async write'; END IF; RETURN NEW; END $$; CREATE TRIGGER check_sync BEFORE INSERT ON journal_turn FOR EACH ROW EXECUTE FUNCTION check_sync();")).await.unwrap();
    let mut store = env.open().await;
    let first = Input::new("first", 1, b"wire");
    assert!(matches!(
        store
            .append(Append {
                expected_end: seq(0),
                turns: &[first.turn(1)],
                obligations: &[]
            })
            .await,
        Err(StoreError::InvalidBatch)
    ));
    received(&mut store, 0, &[first.turn(1)], &[first.receipt(0)])
        .await
        .unwrap();
    let mut app = env.connection().await;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM journal_turn")
        .fetch_one(&mut app)
        .await
        .unwrap();
    assert_eq!(count, 0);
    for statement in [
        "UPDATE journal_turn SET document = ''::bytea",
        "DELETE FROM journal_turn",
        "UPDATE journal_stream SET manifest = ''::bytea",
        "UPDATE inbox_receipt SET payload = ''::bytea",
        "DELETE FROM inbox_receipt",
    ] {
        assert!(app.execute(statement).await.is_err());
    }
    assert_eq!(env.counts().await, (1, 1, 2));
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn gaps_corrupt_frames_and_oversized_messages_stop_recovery() {
    let mut env = Env::new("corruption").await;
    let mut store = env.open().await;
    let oversized = turn(1, None, &"x".repeat(MAX_MESSAGE_BYTES), "output");
    assert!(matches!(
        append(&mut store, 0, &[oversized], &[]).await,
        Err(StoreError::Codec(_))
    ));
    let batch = [turn(1, None, "a", "b"), turn(3, None, "c", "d")];
    append(&mut store, 0, &batch, &[]).await.unwrap();
    env.admin
        .execute("DELETE FROM journal_turn WHERE first_seq = 1")
        .await
        .unwrap();
    let mut bytes = vec![0; 65536];
    let mut frames = [Frame::default(); 2];
    assert!(matches!(
        store.read(seq(0), &mut bytes, &mut frames).await,
        Err(StoreError::Corrupt)
    ));
    env.admin
        .execute("UPDATE journal_turn SET document = convert_to('{\"format_version\":2}', 'UTF8')")
        .await
        .unwrap();
    assert!(store.read(seq(0), &mut bytes, &mut frames).await.is_err());
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn competing_receipts_across_streams_have_one_original() {
    let mut env = Env::new("competing_receipts").await;
    let mut left = env.open().await;
    let other_stream = StreamId::new([8; 16]);
    let other_manifest = Manifest::new(other_stream, MANIFEST, manifest().data().clone());
    let mut right = PostgresJournal::open(env.connection().await, codec(), &other_manifest)
        .await
        .unwrap();
    let a = Input::new("same-event", 1, b"same bytes");
    let b = Input::new("same-event", 2, b"same bytes");
    let other_input = Record::input(
        other_stream,
        seq(1),
        clock::Timestamp::from_unix_nanos(1),
        market_data::SourceTag::new(7),
        Some(source_key(b.reference).unwrap()),
        "input".to_owned(),
    )
    .unwrap();
    let other_output = Record::output(
        &other_input,
        0,
        market_data::SourceTag::new(0),
        "output".to_owned(),
    )
    .unwrap();
    let other_turn = Turn::new(MANIFEST, other_input, vec![other_output], Disposition::Applied).unwrap();
    let left_turns = [a.turn(1)];
    let right_turns = [other_turn];
    let left_receipts = [a.receipt(0)];
    let right_receipts = [b.receipt(0)];
    let (a, b) = tokio::join!(
        received(&mut left, 0, &left_turns, &left_receipts),
        received(&mut right, 0, &right_turns, &right_receipts),
    );
    assert!(matches!(
        (a, b),
        (
            Ok(Appended::Committed { .. }),
            Err(Error::Store(StoreError::WrongStream))
        ) | (
            Err(Error::Store(StoreError::WrongStream)),
            Ok(Appended::Committed { .. })
        )
    ));
    assert_eq!(env.counts().await, (1, 1, 2));
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn cancellation_after_receipt_insert_rolls_back_before_reuse() {
    let mut env = Env::new("cancel").await;
    let mut connection = env.connection().await;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut connection)
        .await
        .unwrap();
    let mut store = PostgresJournal::open(connection, codec(), &manifest())
        .await
        .unwrap();
    let mut monitor = PgConnection::connect_with(&env.options).await.unwrap();
    let mut blocker = env.admin.begin().await.unwrap();
    blocker
        .execute("LOCK TABLE journal_turn IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let input = Input::new("cancelled", 1, b"input");
    let turns = [input.turn(1)];
    let receipts = [input.receipt(0)];
    {
        let pending = received(&mut store, 0, &turns, &receipts);
        tokio::pin!(pending);
        tokio::select! {
            result = &mut pending => panic!("append should be blocked before inserting the turn: {result:?}"),
            () = async {
                wait_for_lock(&mut monitor, pid).await;
            } => {}
        }
        // Dropping the append queues SQLx's rollback on the still-owned session.
    }
    blocker.rollback().await.unwrap();
    assert_eq!(read(&mut store, 0).await, (vec![], seq(0)));
    assert_eq!(env.counts().await, (0, 0, 0));
    received(&mut store, 0, &turns, &receipts).await.unwrap();
    assert_eq!(env.counts().await, (1, 1, 2));
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn shared_snapshot_contract() {
    let env = Env::new("snapshot_contract").await;
    test_support::snapshots(env.open().await).await;
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn snapshot_reopen_bounds_and_failed_writes_preserve_previous() {
    let mut env = Env::new("snapshot_writes").await;
    let mut store = env.open().await;
    let turns = [turn(1, None, "a", "b"), turn(3, None, "c", "d")];
    append(&mut store, 0, &turns, &[]).await.unwrap();
    let first = Snapshot::new(STREAM, MANIFEST, seq(2), 20_u32).unwrap();
    let second = Snapshot::new(STREAM, MANIFEST, seq(4), 40_u32).unwrap();
    // The write must override the session's asynchronous commit default.
    env.admin.execute(sqlx::raw_sql("CREATE FUNCTION check_snapshot_sync() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF current_setting('synchronous_commit') <> 'on' THEN RAISE EXCEPTION 'async write'; END IF; RETURN NEW; END $$; CREATE TRIGGER check_snapshot_sync BEFORE INSERT ON journal_snapshot FOR EACH ROW EXECUTE FUNCTION check_snapshot_sync();")).await.unwrap();
    store.store_snapshot(&first).await.unwrap();
    store.close().await.unwrap();
    let mut store = env.open().await;
    let mut out = vec![0; 4096];
    let saved = store.latest_snapshot(&mut out).await.unwrap().unwrap();
    assert_eq!(codec().decode_snapshot::<u32>(&out[..saved.len]).unwrap(), first);
    assert!(matches!(
        store.latest_snapshot(&mut out[..saved.len - 1]).await,
        Err(StoreError::BufferTooSmall { required }) if required == saved.len
    ));
    let wrong = Snapshot::new(STREAM, ManifestId::new([9; 16]), seq(4), 40).unwrap();
    assert!(matches!(
        store.store_snapshot(&wrong).await,
        Err(StoreError::WrongStream)
    ));
    let huge = Snapshot::new(STREAM, MANIFEST, seq(4), "x".repeat(4096)).unwrap();
    assert!(matches!(
        store.store_snapshot(&huge).await,
        Err(StoreError::Codec(_))
    ));
    env.admin
        .execute("ALTER TABLE journal_snapshot ADD CONSTRAINT inject_failure CHECK (at_seq < 4)")
        .await
        .unwrap();
    assert!(matches!(
        store.store_snapshot(&second).await,
        Err(StoreError::Unavailable)
    ));
    assert_eq!(store.latest_snapshot(&mut out).await.unwrap().unwrap(), saved);
    env.admin
        .execute("ALTER TABLE journal_snapshot DROP CONSTRAINT inject_failure")
        .await
        .unwrap();
    env.admin.execute(sqlx::raw_sql("CREATE FUNCTION fail_snapshot_commit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected commit failure'; END $$; CREATE CONSTRAINT TRIGGER fail_snapshot_commit AFTER INSERT ON journal_snapshot DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION fail_snapshot_commit();")).await.unwrap();
    assert!(matches!(
        store.store_snapshot(&second).await,
        Err(StoreError::UnknownOutcome)
    ));
    store.close().await.unwrap();
    let mut store = env.open().await;
    assert_eq!(store.latest_snapshot(&mut out).await.unwrap().unwrap(), saved);
    env.admin
        .execute("DROP TRIGGER fail_snapshot_commit ON journal_snapshot")
        .await
        .unwrap();
    store.store_snapshot(&second).await.unwrap();
    // A lost successful result is resolved by reopening and retrying the same document.
    store.close().await.unwrap();
    let mut store = env.open().await;
    store.store_snapshot(&second).await.unwrap();
    let saved = store.latest_snapshot(&mut out).await.unwrap().unwrap();
    assert_eq!(codec().decode_snapshot::<u32>(&out[..saved.len]).unwrap(), second);
    assert_eq!(read(&mut store, 0).await, (turns.to_vec(), seq(4)));
    assert_eq!(read(&mut store, 2).await, (turns[1..].to_vec(), seq(4)));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM journal_snapshot")
        .fetch_one(&mut env.admin)
        .await
        .unwrap();
    assert_eq!(count, 2);
    let mut app = env.connection().await;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM journal_snapshot")
        .fetch_one(&mut app)
        .await
        .unwrap();
    assert_eq!(count, 0);
    for query in [
        "UPDATE journal_snapshot SET document = ''::bytea",
        "DELETE FROM journal_snapshot",
    ] {
        assert!(app.execute(query).await.is_err());
    }
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn invalid_snapshots_fall_back_without_changing_history() {
    let mut env = Env::new("snapshot_invalid").await;
    let mut store = env.open().await;
    let turns = [turn(1, None, "a", "b"), turn(3, None, "c", "d")];
    append(&mut store, 0, &turns, &[]).await.unwrap();
    let first = Snapshot::new(STREAM, MANIFEST, seq(2), 20_u32).unwrap();
    let second = Snapshot::new(STREAM, MANIFEST, seq(4), 40_u32).unwrap();
    store.store_snapshot(&first).await.unwrap();
    store.store_snapshot(&second).await.unwrap();
    let original = serde_json::to_value(&second).unwrap();
    let mut damaged = vec![b"{".to_vec(), vec![b'x'; 4097]];
    for (field, value) in [
        ("format_version", serde_json::json!(2)),
        ("state_version", serde_json::json!(2)),
        ("kind", serde_json::json!("turn")),
        ("stream_id", serde_json::json!(vec![9; 16])),
        ("manifest_id", serde_json::json!(vec![9; 16])),
        ("at", serde_json::json!(2)),
        ("at", serde_json::json!(0)),
        ("extra", serde_json::json!(true)),
    ] {
        let mut document = original.clone();
        document[field] = value;
        damaged.push(serde_json::to_vec(&document).unwrap());
    }
    let mut missing = original;
    missing.as_object_mut().unwrap().remove("state");
    damaged.push(serde_json::to_vec(&missing).unwrap());
    for document in damaged {
        sqlx::query("UPDATE journal_snapshot SET document = $1 WHERE at_seq = 4")
            .bind(document)
            .execute(&mut env.admin)
            .await
            .unwrap();
        store.close().await.unwrap();
        store = env.open().await;
        let mut out = vec![0; 4096];
        let saved = store.latest_snapshot(&mut out).await.unwrap().unwrap();
        assert_eq!(saved.at, seq(2));
        assert_eq!(codec().decode_snapshot::<u32>(&out[..saved.len]).unwrap(), first);
        assert_eq!(
            read(&mut store, saved.at.get()).await,
            (turns[1..].to_vec(), seq(4))
        );
    }
    env.admin
        .execute("UPDATE journal_snapshot SET document = ''::bytea")
        .await
        .unwrap();
    assert_eq!(store.latest_snapshot(&mut [0; 4096]).await.unwrap(), None);
    assert_eq!(read(&mut store, 0).await, (turns.to_vec(), seq(4)));
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn snapshot_migration_preserves_existing_journal() {
    let mut env = Env::without_snapshots("snapshot_migration").await;
    assert!(matches!(
        PostgresJournal::open(env.connection().await, codec(), &manifest()).await,
        Err(Error::SchemaVersion)
    ));
    let original = turn(1, None, "a", "b");
    sqlx::query("INSERT INTO journal_stream (stream_id, manifest, committed_end) VALUES ($1, $2, 2)")
        .bind(STREAM.bytes().as_slice())
        .bind(serde_json::to_vec(&manifest()).unwrap())
        .execute(&mut env.admin)
        .await
        .unwrap();
    sqlx::query("INSERT INTO journal_turn (stream_id, first_seq, end_seq, document) VALUES ($1, 1, 2, $2)")
        .bind(STREAM.bytes().as_slice())
        .bind(serde_json::to_vec(&original).unwrap())
        .execute(&mut env.admin)
        .await
        .unwrap();
    env.migrate_snapshots().await;
    env.migrate_delivery().await;
    let mut store = env.open().await;
    assert_eq!(read(&mut store, 0).await, (vec![original], seq(2)));
    assert_eq!(store.latest_snapshot(&mut [0; 4096]).await.unwrap(), None);
    store
        .store_snapshot(&Snapshot::new(STREAM, MANIFEST, seq(2), ()).unwrap())
        .await
        .unwrap();
}

// Observe a database lock instead of sleeping or guessing when a statement has reached it.
#[allow(
    clippy::panic,
    reason = "test synchronization fails if the expected SQL lock is not observed"
)]
async fn wait_for_lock(monitor: &mut PgConnection, pid: i32) {
    for _ in 0..1000 {
        let waiting: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_locks WHERE pid = $1 AND NOT granted)")
                .bind(pid)
                .fetch_one(&mut *monitor)
                .await
                .unwrap();
        if waiting {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("statement never reached the expected lock");
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn snapshot_is_invisible_until_commit_and_cancellation_rolls_back() {
    let mut env = Env::new("snapshot_atomic").await;
    let mut connection = env.connection().await;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut connection)
        .await
        .unwrap();
    let mut store = PostgresJournal::open(connection, codec(), &manifest())
        .await
        .unwrap();
    append(
        &mut store,
        0,
        &[turn(1, None, "a", "b"), turn(3, None, "c", "d")],
        &[],
    )
    .await
    .unwrap();
    let first = Snapshot::new(STREAM, MANIFEST, seq(2), 20_u32).unwrap();
    let second = Snapshot::new(STREAM, MANIFEST, seq(4), 40_u32).unwrap();
    store.store_snapshot(&first).await.unwrap();
    env.admin.execute(sqlx::raw_sql("CREATE FUNCTION pause_snapshot() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_advisory_xact_lock(850018); RETURN NEW; END $$; CREATE TRIGGER pause_snapshot AFTER INSERT ON journal_snapshot FOR EACH ROW EXECUTE FUNCTION pause_snapshot();")).await.unwrap();
    let mut monitor = PgConnection::connect_with(&env.options).await.unwrap();
    let mut blocker = PgConnection::connect_with(&env.options).await.unwrap();
    for cancel in [true, false] {
        let mut lock = blocker.begin().await.unwrap();
        lock.execute("SELECT pg_advisory_xact_lock(850018)")
            .await
            .unwrap();
        {
            let pending = store.store_snapshot(&second);
            tokio::pin!(pending);
            tokio::select! {
                result = &mut pending => panic!("snapshot should wait after insert: {result:?}"),
                () = wait_for_lock(&mut monitor, pid) => {}
            }
            let visible: Vec<Vec<u8>> =
                sqlx::query_scalar("SELECT document FROM journal_snapshot ORDER BY at_seq")
                    .fetch_all(&mut env.admin)
                    .await
                    .unwrap();
            assert_eq!(visible, vec![serde_json::to_vec(&first).unwrap()]);
            lock.rollback().await.unwrap();
            if !cancel {
                pending.await.unwrap();
            }
        }
        let mut out = vec![0; 4096];
        let saved = store.latest_snapshot(&mut out).await.unwrap().unwrap();
        assert_eq!(
            codec().decode_snapshot::<u32>(&out[..saved.len]).unwrap(),
            if cancel { first.clone() } else { second.clone() }
        );
    }
    store.close().await.unwrap();
    let mut reopened = env.open().await;
    assert_eq!(
        reopened
            .latest_snapshot(&mut [0; 4096])
            .await
            .unwrap()
            .unwrap()
            .at,
        seq(4)
    );
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn snapshots_are_scoped_to_the_owned_stream() {
    let env = Env::new("snapshot_streams").await;
    let mut store = env.open().await;
    append(&mut store, 0, &[turn(1, None, "a", "b")], &[])
        .await
        .unwrap();
    let snapshot = Snapshot::new(STREAM, MANIFEST, seq(2), 20_u32).unwrap();
    store.store_snapshot(&snapshot).await.unwrap();
    let other_manifest = Manifest::new(StreamId::new([8; 16]), MANIFEST, manifest().data().clone());
    let mut other = PostgresJournal::open(env.connection().await, codec(), &other_manifest)
        .await
        .unwrap();
    assert_eq!(other.latest_snapshot(&mut [0; 4096]).await.unwrap(), None);
    assert!(matches!(
        other.store_snapshot(&snapshot).await,
        Err(StoreError::WrongStream)
    ));
    assert_eq!(
        store.latest_snapshot(&mut [0; 4096]).await.unwrap().unwrap().at,
        seq(2)
    );
}

fn local_turn(key: SourceKey) -> Turn<String, String> {
    let input = Record::input(
        STREAM,
        seq(1),
        clock::Timestamp::from_unix_nanos(1),
        market_data::SourceTag::new(8),
        Some(key),
        "local".to_owned(),
    )
    .unwrap();
    Turn::new(MANIFEST, input, vec![], Disposition::Applied).unwrap()
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn a_held_receipt_belongs_to_the_turn_with_its_source_and_key() {
    use inbox::{InboxStore, Lookup};

    let mut env = Env::new("held_source").await;
    let mut store = env.open().await;
    let first = Input::new("event-1", 1, b"original");
    let delivery = first.receipt(0).delivery;
    let key = store.hold(7, first.reference, delivery).unwrap();
    let local = local_turn(key);
    assert_eq!(
        append(&mut store, 0, &[local], &[]).await.unwrap(),
        Appended::Committed { end: seq(1) }
    );
    assert_eq!(store.lookup(7, delivery).await.unwrap(), Lookup::New);
    assert_eq!(env.counts().await, (1, 0, 1));

    let original = first.turn(2);
    let turn = original.input().turn_id();
    assert_eq!(
        append(&mut store, 1, &[original], &[]).await.unwrap(),
        Appended::Committed { end: seq(3) }
    );
    store.close().await.unwrap();
    let mut store = env.open().await;
    assert_eq!(
        store.lookup(7, delivery).await.unwrap(),
        Lookup::Duplicate((turn, seq(3)))
    );
    let again = Input::new("event-1", 2, b"original");
    store.hold(7, again.reference, again.receipt(0).delivery).unwrap();
    assert_eq!(
        append(&mut store, 3, &[again.turn(4)], &[]).await.unwrap(),
        Appended::AlreadyRecorded {
            index: 0,
            original: turn,
            end: seq(3),
        }
    );
    assert_eq!(env.counts().await, (2, 1, 3));
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn a_receipt_already_bound_to_another_source_cannot_acknowledge_a_delivery() {
    use inbox::InboxStore;

    let mut env = Env::new("wrong_source").await;
    let mut store = env.open().await;
    let first = Input::new("event-1", 1, b"original");
    let delivery = first.receipt(0).delivery;
    // Reproduce an older writer's binding to tag 8 when the publisher maps to tag 7.
    let local = local_turn(source_key(first.reference).unwrap());
    received(&mut store, 0, &[local], &[first.receipt(0)])
        .await
        .unwrap();
    assert!(matches!(store.lookup(7, delivery).await, Err(Error::Corrupt)));
    store.hold(7, first.reference, delivery).unwrap();
    assert!(matches!(
        append(&mut store, 1, &[first.turn(2)], &[]).await,
        Err(StoreError::Corrupt)
    ));
    assert_eq!(env.counts().await, (1, 1, 1));
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn held_deliveries_and_parked_inputs_serve_the_admission_bridge() {
    use inbox::{InboxStore, Lookup, Parked, PoisonHandler, PoisonReason};
    let mut env = Env::new("bridge").await;
    for grant in [
        "GRANT SELECT, INSERT ON inbox_poison TO journal_test_app",
        "GRANT UPDATE (alerted_at) ON inbox_poison TO journal_test_app",
    ] {
        env.admin.execute(grant).await.unwrap();
    }
    let mut store = env.open().await;

    // The port's append records the held delivery, and a retry still has it.
    assert_eq!(
        store
            .lookup(7, Input::new("event-1", 1, b"original").receipt(0).delivery)
            .await
            .unwrap(),
        Lookup::New
    );
    let first = Input::new("event-1", 1, b"original");
    let delivery = first.receipt(0).delivery;
    assert_eq!(
        store.hold(7, first.reference, delivery).unwrap(),
        source_key(first.reference).unwrap()
    );
    let turns = [first.turn(1)];
    for expected in [
        Appended::Committed { end: seq(2) },
        Appended::Retried { end: seq(2) },
    ] {
        assert_eq!(append(&mut store, 0, &turns, &[]).await.unwrap(), expected);
    }
    // Inputs without a source key need no delivery; one that names another is refused.
    append(&mut store, 2, &[turn(3, None, "timer", "output")], &[])
        .await
        .unwrap();
    let other = Input::new("event-2", 2, b"other");
    assert!(matches!(
        append(&mut store, 4, &[other.turn(5)], &[]).await,
        Err(StoreError::InvalidBatch)
    ));
    store.hold(7, first.reference, delivery).unwrap();
    assert!(matches!(
        append(&mut store, 4, &[first.turn(5)], &[]).await,
        Ok(Appended::AlreadyRecorded { end, .. }) if end == seq(2)
    ));
    let conflicting = Input::new("event-1", 3, b"changed");
    store
        .hold(7, conflicting.reference, conflicting.receipt(0).delivery)
        .unwrap();
    assert!(matches!(
        append(&mut store, 4, &[conflicting.turn(5)], &[]).await,
        Err(StoreError::ReceiptConflict { index: 0 })
    ));
    assert_eq!(env.counts().await, (2, 1, 4));
    // A receipt is found by identity and compared by bytes.
    assert!(matches!(
        store.lookup(7, delivery).await.unwrap(),
        Lookup::Duplicate((_, end)) if end == seq(2)
    ));
    assert_eq!(
        store.lookup(7, conflicting.receipt(0).delivery).await.unwrap(),
        Lookup::Conflict
    );
    assert_eq!(
        store.lookup(7, other.receipt(0).delivery).await.unwrap(),
        Lookup::New
    );

    let poison = inbox::Poison {
        delivery: conflicting.receipt(0).delivery,
        reason: PoisonReason::ConflictingDuplicate,
    };
    store.park(poison).await.unwrap();
    store.park(poison).await.unwrap();
    store.close().await.unwrap();
    let mut store = env.open().await;
    let parked = Parked {
        source: conflicting.source.clone(),
        delivery_id: conflicting.id.clone(),
        payload: conflicting.payload.clone(),
        reason: PoisonReason::ConflictingDuplicate,
    };
    assert_eq!(store.unresolved().await.unwrap(), Some(parked.clone()));
    assert!(!store.resolved(parked.poison().delivery).await.unwrap());
    store.alert(parked.poison()).await.unwrap();
    assert_eq!(store.unresolved().await.unwrap(), None);
    assert!(store.resolved(parked.poison().delivery).await.unwrap());
    // The original bytes under the same identity were never parked.
    assert!(!store.resolved(delivery).await.unwrap());
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM inbox_poison")
        .fetch_one(&mut env.admin)
        .await
        .unwrap();
    assert_eq!(rows, 1);
}
