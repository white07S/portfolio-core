//! Delivery projection and progress, with fake destinations in place of a broker and a venue.

use std::collections::BTreeMap;

use contracts::{Envelope, Event, GatewayLoginChanged, LoginState, Source, Subject};
use journal::test_support::{self, *};
use journal::*;
use journal_postgres::{Error, PostgresJournal, Publication, event_id};
use sqlx::{Connection, Executor};

use super::Env;

fn publication(destination: Destination) -> Publication {
    Publication::new(destination, Source::new("example-node").unwrap(), |record| {
        // A payload the schema does not know is not published.
        let state = match record.payload().as_str()? {
            "unknown" => return None,
            "out" => LoginState::LoggedOut,
            _ => LoginState::LoggedIn,
        };
        Some((
            Subject::new(format!("events.example.{}", record.seq().get())).unwrap(),
            Event::GatewayLoginChanged(GatewayLoginChanged { state }),
        ))
    })
}

async fn publishing(env: &Env) -> PostgresJournal {
    PostgresJournal::open_publishing(env.connection().await, codec(), &manifest(), publication(PUBLISH))
        .await
        .unwrap()
}

/// Turns, obligations, outbox rows and the committed end.
async fn counts(env: &mut Env) -> (i64, i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM journal_turn), (SELECT count(*) FROM journal_obligation), \
         (SELECT count(*) FROM outbox), (SELECT coalesce(max(committed_end), 0) FROM journal_stream)",
    )
    .fetch_one(&mut env.admin)
    .await
    .unwrap()
}

/// A receiver that applies each event id once.
#[derive(Default)]
struct Receiver {
    attempts: usize,
    applied: BTreeMap<String, String>,
}

impl Receiver {
    fn accept(&mut self, id: String, payload: String) {
        self.attempts = self.attempts.saturating_add(1);
        let first = self.applied.entry(id).or_insert_with(|| payload.clone());
        assert_eq!(*first, payload, "an id names one event");
    }
}

/// A relay cycle to a fake broker. Without `mark`, it dies after the publish.
async fn relay(env: &mut Env, broker: &mut Receiver, mark: bool) {
    let mut tx = env.admin.begin().await.unwrap();
    tx.execute("SET LOCAL outbox.relay = 'on'").await.unwrap();
    let rows: Vec<(i64, String, String)> =
        sqlx::query_as("SELECT seq, id, payload FROM outbox WHERE sent_at IS NULL ORDER BY seq")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
    for (seq, id, payload) in rows {
        broker.accept(id, payload);
        sqlx::query("UPDATE outbox SET sent_at = now() WHERE seq = $1")
            .bind(seq)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    if mark {
        tx.commit().await.unwrap();
    } else {
        tx.rollback().await.unwrap();
    }
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn shared_delivery_contract() {
    let env = Env::new("delivery_contract").await;
    test_support::deliveries(env.open().await).await;
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn pending_output_finds_its_whole_turn_and_rejects_a_gap() {
    let mut env = Env::new("output_turn").await;
    let codec = Codec::new(Limits::new(3, 4096, 4096).unwrap());
    let mut store = PostgresJournal::open(env.connection().await, codec, &manifest())
        .await
        .unwrap();
    let input = turn(3, None, "in", "out").input().clone();
    let outputs = (0..3)
        .map(|index| Record::output(&input, index, input.source(), format!("out-{index}")).unwrap())
        .collect();
    let middle = Turn::new(MANIFEST, input, outputs, Disposition::Applied).unwrap();
    let turns = [turn(1, None, "a", "b"), middle, turn(7, None, "c", "d")];
    append(&mut store, 0, &turns, &[owed(5, ORDERS)]).await.unwrap();

    let positions = pending(&mut store, ORDERS).await;
    assert_eq!(positions, [seq(5)]);
    let document = store.turn_for_output(positions[0]).await.unwrap();
    let decoded: Turn<String, String> = codec.decode_turn(&document).unwrap();
    assert_eq!(decoded, turns[1]);
    assert_eq!(store.turn_for_output(seq(6)).await.unwrap(), document);
    for at in [0, 3, 9] {
        assert!(matches!(
            store.turn_for_output(seq(at)).await,
            Err(StoreError::Corrupt)
        ));
    }

    env.admin
        .execute("DELETE FROM journal_turn WHERE first_seq = 3")
        .await
        .unwrap();
    assert!(matches!(
        store.turn_for_output(seq(5)).await,
        Err(StoreError::Corrupt)
    ));
    assert_eq!(pending(&mut store, ORDERS).await, positions);
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn output_lookup_rejects_uncommitted_mismatched_and_corrupt_turns() {
    let mut env = Env::new("corrupt_output").await;
    let mut store = env.open().await;
    let turns = [turn(1, None, "a", "b"), turn(3, None, "c", "d")];
    append(&mut store, 0, &turns, &[owed(4, ORDERS)]).await.unwrap();
    for statement in [
        "UPDATE journal_stream SET committed_end = 3",
        "UPDATE journal_stream SET committed_end = 4; \
         UPDATE journal_turn SET document = (SELECT document FROM journal_turn WHERE first_seq = 1) \
         WHERE first_seq = 3",
        "UPDATE journal_turn SET document = repeat('x', 100000)::bytea WHERE first_seq = 3",
    ] {
        env.admin.execute(sqlx::raw_sql(statement)).await.unwrap();
        assert!(matches!(
            store.turn_for_output(seq(4)).await,
            Err(StoreError::Corrupt)
        ));
    }
    env.admin
        .execute("UPDATE journal_turn SET document = ''::bytea WHERE first_seq = 3")
        .await
        .unwrap();
    assert!(matches!(
        store.turn_for_output(seq(4)).await,
        Err(StoreError::Codec(_))
    ));
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn projection_commits_with_its_turn_under_stable_ids() {
    let mut env = Env::new("projection").await;
    let mut store = publishing(&env).await;
    let turns = [turn(1, None, "in", "out"), turn(3, None, "in", "unknown")];
    let obligations = [owed(1, PUBLISH), owed(2, PUBLISH), owed(2, ORDERS)];

    // A record the schema refuses rolls back the whole batch.
    let refused = [owed(1, PUBLISH), owed(4, PUBLISH)];
    assert!(matches!(
        append(&mut store, 0, &turns, &refused).await,
        Err(StoreError::InvalidObligations)
    ));
    assert_eq!(counts(&mut env).await, (0, 0, 0, 0));
    // So does a failed outbox insert.
    env.admin
        .execute("REVOKE INSERT ON outbox FROM journal_test_app")
        .await
        .unwrap();
    assert!(matches!(
        append(&mut store, 0, &turns, &obligations).await,
        Err(StoreError::Unavailable)
    ));
    assert_eq!(counts(&mut env).await, (0, 0, 0, 0));
    env.admin
        .execute("GRANT INSERT ON outbox TO journal_test_app")
        .await
        .unwrap();

    assert_eq!(
        append(&mut store, 0, &turns, &obligations).await.unwrap(),
        Appended::Committed { end: seq(4) }
    );
    assert_eq!(counts(&mut env).await, (2, 3, 2, 4));
    // Replay of the same append creates nothing; other obligations are another history.
    store.close().await.unwrap();
    let mut store = publishing(&env).await;
    assert_eq!(
        append(&mut store, 0, &turns, &obligations).await.unwrap(),
        Appended::Retried { end: seq(4) }
    );
    for other in [
        &obligations[..2],
        &[owed(1, PUBLISH), owed(2, PUBLISH), owed(4, ORDERS)],
    ] {
        assert!(matches!(
            append(&mut store, 0, &turns, other).await,
            Err(StoreError::PositionConflict { .. })
        ));
    }
    assert_eq!(counts(&mut env).await, (2, 3, 2, 4));

    let mut tx = env.admin.begin().await.unwrap();
    tx.execute("SET LOCAL outbox.relay = 'on'").await.unwrap();
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT id, payload FROM outbox ORDER BY seq")
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(rows.len(), 2);
    for ((id, payload), at) in rows.iter().zip([1, 2]) {
        let envelope = Envelope::decode(payload.as_bytes()).unwrap();
        assert_eq!(*id, format!("01010101010101010101010101010101-{at}"));
        assert_eq!(envelope.id, event_id(STREAM, seq(at)).unwrap());
        assert_eq!(envelope.subject.as_str(), format!("events.example.{at}"));
        assert_eq!(envelope.occurred_at_ms, 0);
    }
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn destinations_progress_apart_and_survive_publish_mark_crashes() {
    let mut env = Env::new("progress").await;
    let mut store = publishing(&env).await;
    let turns = [turn(1, None, "in", "out")];
    append(&mut store, 0, &turns, &[owed(2, PUBLISH), owed(2, ORDERS)])
        .await
        .unwrap();
    // The published record belongs to the relay, so no second publisher can take it.
    assert_eq!(pending(&mut store, PUBLISH).await, []);
    assert!(matches!(
        store.settle(owed(2, PUBLISH), Progress::Acknowledged).await,
        Err(StoreError::UnknownObligation)
    ));

    // Broker: published, died before the mark, published again under the same id.
    let mut broker = Receiver::default();
    relay(&mut env, &mut broker, false).await;
    relay(&mut env, &mut broker, true).await;
    relay(&mut env, &mut broker, true).await;
    assert_eq!((broker.attempts, broker.applied.len()), (2, 1));
    // The venue destination has not moved.
    assert_eq!(pending(&mut store, ORDERS).await, [seq(2)]);

    // Venue: sent, then the mark failed to commit and the process stopped.
    let mut venue = Receiver::default();
    venue.accept("command-2".into(), "place".into());
    env.admin.execute(sqlx::raw_sql("CREATE FUNCTION fail_mark() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected commit failure'; END $$; CREATE CONSTRAINT TRIGGER fail_mark AFTER UPDATE ON journal_obligation DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION fail_mark();")).await.unwrap();
    assert!(matches!(
        store.settle(owed(2, ORDERS), Progress::Acknowledged).await,
        Err(StoreError::UnknownOutcome)
    ));
    store.close().await.unwrap();
    env.admin
        .execute("DROP TRIGGER fail_mark ON journal_obligation")
        .await
        .unwrap();
    let mut store = publishing(&env).await;
    assert_eq!(pending(&mut store, ORDERS).await, [seq(2)]);
    venue.accept("command-2".into(), "place".into());
    store
        .settle(owed(2, ORDERS), Progress::Acknowledged)
        .await
        .unwrap();
    assert_eq!(pending(&mut store, ORDERS).await, []);
    assert_eq!((venue.attempts, venue.applied.len()), (2, 1));
    assert_eq!(counts(&mut env).await, (1, 2, 1, 2));
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn the_publication_destination_is_fixed_and_progress_is_guarded() {
    let env = Env::new("publication").await;
    publishing(&env).await.close().await.unwrap();
    let other = publication(ORDERS);
    assert!(matches!(
        PostgresJournal::open_publishing(env.connection().await, codec(), &manifest(), other).await,
        Err(Error::PublicationChanged)
    ));
    assert!(matches!(
        PostgresJournal::open(env.connection().await, codec(), &manifest()).await,
        Err(Error::PublicationChanged)
    ));
    publishing(&env).await.close().await.unwrap();
    let mut app = env.connection().await;
    for statement in [
        "DELETE FROM journal_obligation",
        "UPDATE journal_obligation SET projected = false",
    ] {
        assert!(app.execute(statement).await.is_err());
    }
}
