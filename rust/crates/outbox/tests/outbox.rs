#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test fails by panicking"
)]

//! The outbox against a real Postgres and a real nats-server with JetStream.
//!
//! They are `#[ignore]`d so `cargo test` needs no services. To run them:
//!
//! ```sh
//! docker run -d --rm -p 127.0.0.1:55433:5432 -e POSTGRES_PASSWORD=test postgres:17
//! docker run -d --rm -p 127.0.0.1:54222:4222 nats:2 -js
//! OUTBOX_TEST_DATABASE_URL=postgres://postgres:test@127.0.0.1:55433/postgres \
//! OUTBOX_TEST_NATS_URL=127.0.0.1:54222 cargo test -p outbox -- --ignored --test-threads=1
//! ```

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_nats::jetstream::{self, Context, stream};
use contracts::{Envelope, Event, EventId, GatewayLoginChanged, LoginState, Source, Subject};
use outbox::{MIGRATION, Relay, RelayConfig, StuckEvent, insert};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Executor, PgPool};

struct Env {
    pool: PgPool,
    js: Context,
    stream: stream::Stream,
    subject: String,
}

/// A fresh schema and a fresh stream, named after the test so tests do not see each other.
async fn setup(name: &str) -> Env {
    let url = std::env::var("OUTBOX_TEST_DATABASE_URL").expect("OUTBOX_TEST_DATABASE_URL");
    let nats = std::env::var("OUTBOX_TEST_NATS_URL").expect("OUTBOX_TEST_NATS_URL");
    let schema = format!("outbox_{name}");
    let options: PgConnectOptions = url
        .parse::<PgConnectOptions>()
        .unwrap()
        .statement_cache_capacity(0);
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .unwrap();
    admin
        .execute(format!("DROP SCHEMA IF EXISTS {schema} CASCADE").as_str())
        .await
        .unwrap();
    admin
        .execute(format!("CREATE SCHEMA {schema}").as_str())
        .await
        .unwrap();
    // The migration runs as the connecting role; the service and relay then run as a role that is
    // neither superuser nor owner, because row-level security does not apply to those.
    let search_path = format!("SET search_path = {schema}");
    let owner = PgPoolOptions::new()
        .max_connections(1)
        .after_connect({
            let search_path = search_path.clone();
            move |conn, _| {
                let search_path = search_path.clone();
                Box::pin(async move {
                    conn.execute(search_path.as_str()).await?;
                    Ok(())
                })
            }
        })
        .connect_with(options.clone())
        .await
        .unwrap();
    owner.execute(sqlx::raw_sql(MIGRATION)).await.unwrap();
    let _ = admin.execute("CREATE ROLE outbox_test_app NOSUPERUSER").await; // exists after the first run
    admin
        .execute(format!("GRANT USAGE ON SCHEMA {schema} TO outbox_test_app").as_str())
        .await
        .unwrap();
    admin
        .execute(
            format!("GRANT SELECT, INSERT, UPDATE ON ALL TABLES IN SCHEMA {schema} TO outbox_test_app")
                .as_str(),
        )
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .after_connect(move |conn, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                conn.execute(search_path.as_str()).await?;
                conn.execute("SET ROLE outbox_test_app").await?;
                Ok(())
            })
        })
        .connect_with(options)
        .await
        .unwrap();

    let js = jetstream::new(async_nats::connect(nats).await.unwrap());
    let subject = format!("outbox-test.{name}");
    let _ = js.delete_stream(name).await;
    let stream = js
        .create_stream(stream::Config {
            name: name.to_owned(),
            subjects: vec![format!("{subject}.>")],
            ..Default::default()
        })
        .await
        .unwrap();
    Env {
        pool,
        js,
        stream,
        subject,
    }
}

fn envelope(id: &str, subject: &str) -> Envelope {
    Envelope {
        id: EventId::new(id).unwrap(),
        occurred_at_ms: 1_700_000_000_000,
        source: Source::new("svc").unwrap(),
        subject: Subject::new(subject).unwrap(),
        event: Event::GatewayLoginChanged(GatewayLoginChanged {
            state: LoginState::LoggedIn,
        }),
    }
}

fn fast() -> RelayConfig {
    RelayConfig {
        backoff_base: Duration::ZERO,
        backoff_max: Duration::ZERO,
        ack_timeout: Duration::from_secs(2),
        ..RelayConfig::default()
    }
}

async fn stream_len(env: &mut Env) -> u64 {
    env.stream.info().await.unwrap().state.messages
}

async fn unsent(pool: &PgPool) -> i64 {
    let mut tx = pool.begin().await.unwrap();
    tx.execute("SELECT set_config('outbox.relay', 'on', true)")
        .await
        .unwrap();
    sqlx::query_scalar("SELECT count(*) FROM outbox WHERE sent_at IS NULL")
        .fetch_one(&mut *tx)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "needs Postgres and nats-server"]
async fn a_crash_between_commit_and_publish_publishes_once_after_restart() {
    let mut env = setup("crash").await;
    let subject = format!("{}.a", env.subject);

    // The service commits its state and the event, then dies before any relay ran.
    let mut tx = env.pool.begin().await.unwrap();
    insert(&mut tx, &envelope("evt-1", &subject)).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(stream_len(&mut env).await, 0);

    // An event in a rolled-back transaction is never announced.
    let mut tx = env.pool.begin().await.unwrap();
    insert(&mut tx, &envelope("evt-2", &subject)).await.unwrap();
    tx.rollback().await.unwrap();

    // After the restart a new relay publishes it, and a second one finds nothing left.
    let relay = Relay::new(env.pool.clone(), env.js.clone(), fast(), |_| {}).unwrap();
    assert_eq!(relay.run_once().await.unwrap(), 1);
    assert_eq!(relay.run_once().await.unwrap(), 0);
    assert_eq!(stream_len(&mut env).await, 1);
    assert_eq!(unsent(&env.pool).await, 0);

    let msg = env.stream.get_raw_message(1).await.unwrap();
    let decoded = Envelope::decode(&msg.payload).unwrap();
    assert_eq!(decoded.id.as_str(), "evt-1");
}

#[tokio::test]
#[ignore = "needs Postgres and nats-server"]
async fn a_lost_mark_sent_is_dropped_as_a_duplicate_by_jetstream() {
    let mut env = setup("dup").await;
    let subject = format!("{}.a", env.subject);
    let mut tx = env.pool.begin().await.unwrap();
    insert(&mut tx, &envelope("evt-1", &subject)).await.unwrap();
    tx.commit().await.unwrap();

    let relay = Relay::new(env.pool.clone(), env.js.clone(), fast(), |_| {}).unwrap();
    assert_eq!(relay.run_once().await.unwrap(), 1);

    // The mark never reached the database: the row is unsent again.
    let mut tx = env.pool.begin().await.unwrap();
    tx.execute("SELECT set_config('outbox.relay', 'on', true)")
        .await
        .unwrap();
    tx.execute("UPDATE outbox SET sent_at = NULL").await.unwrap();
    tx.commit().await.unwrap();

    assert_eq!(relay.run_once().await.unwrap(), 1, "the relay publishes it again");
    assert_eq!(stream_len(&mut env).await, 1, "JetStream dropped the duplicate");
    assert_eq!(unsent(&env.pool).await, 0);
}

#[tokio::test]
#[ignore = "needs Postgres and nats-server"]
async fn rows_are_published_in_order_and_a_failure_holds_back_later_rows() {
    let mut env = setup("order").await;
    let good = format!("{}.a", env.subject);
    let bad = "outbox-test.nowhere"; // no stream captures it, so JetStream refuses it
    let mut tx = env.pool.begin().await.unwrap();
    insert(&mut tx, &envelope("evt-1", &good)).await.unwrap();
    insert(&mut tx, &envelope("evt-2", bad)).await.unwrap();
    insert(&mut tx, &envelope("evt-3", &good)).await.unwrap();
    tx.commit().await.unwrap();

    let relay = Relay::new(env.pool.clone(), env.js.clone(), fast(), |_| {}).unwrap();
    assert_eq!(relay.run_once().await.unwrap(), 1);
    assert_eq!(
        relay.run_once().await.unwrap(),
        0,
        "evt-2 fails again and blocks evt-3"
    );
    assert_eq!(stream_len(&mut env).await, 1);
    assert_eq!(unsent(&env.pool).await, 2);
}

#[tokio::test]
#[ignore = "needs Postgres and nats-server"]
#[expect(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "this adapter test shares observations across runtime tasks, outside the decision turn"
)]
async fn a_row_past_its_budget_calls_the_alert_hook_once() {
    let env = setup("alert").await;
    let mut tx = env.pool.begin().await.unwrap();
    insert(&mut tx, &envelope("evt-1", "outbox-test.nowhere"))
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(std::sync::Mutex::new(Vec::<StuckEvent>::new()));
    let config = RelayConfig {
        budget: Duration::from_secs(1),
        ..fast()
    };
    let relay = Relay::new(env.pool.clone(), env.js.clone(), config, {
        let (calls, seen) = (calls.clone(), seen.clone());
        move |stuck| {
            calls.fetch_add(1, Ordering::SeqCst);
            seen.lock().unwrap().push(stuck.clone());
        }
    })
    .unwrap();

    relay.run_once().await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "within its budget");
    tokio::time::sleep(Duration::from_millis(1200)).await;
    for _ in 0..3 {
        relay.run_once().await.unwrap();
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].id, "evt-1");
    assert!(seen[0].attempts >= 1);
    assert!(seen[0].last_error.is_some());
}

#[tokio::test]
#[ignore = "needs Postgres and nats-server"]
async fn two_relays_at_once_publish_each_row_once() {
    let mut env = setup("race").await;
    let subject = format!("{}.a", env.subject);
    let mut tx = env.pool.begin().await.unwrap();
    for i in 0..20 {
        insert(&mut tx, &envelope(&format!("evt-{i}"), &subject))
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();

    let a = Relay::new(env.pool.clone(), env.js.clone(), fast(), |_| {}).unwrap();
    let b = Relay::new(env.pool.clone(), env.js.clone(), fast(), |_| {}).unwrap();
    let (x, y) = tokio::join!(a.run_once(), b.run_once());
    assert_eq!(x.unwrap().saturating_add(y.unwrap()), 20);
    assert_eq!(stream_len(&mut env).await, 20);
}

#[tokio::test]
#[ignore = "needs Postgres and nats-server"]
async fn a_duplicate_id_is_refused_and_rows_are_hidden_from_other_transactions() {
    let env = setup("rls").await;
    let subject = format!("{}.a", env.subject);
    let mut tx = env.pool.begin().await.unwrap();
    insert(&mut tx, &envelope("evt-1", &subject)).await.unwrap();
    tx.commit().await.unwrap();

    let mut tx = env.pool.begin().await.unwrap();
    assert!(insert(&mut tx, &envelope("evt-1", &subject)).await.is_err());
    drop(tx);

    // Without the relay's setting a transaction sees no rows, though they exist.
    let visible: i64 = sqlx::query_scalar("SELECT count(*) FROM outbox")
        .fetch_one(&env.pool)
        .await
        .unwrap();
    assert_eq!(visible, 0);
    assert_eq!(unsent(&env.pool).await, 1);
}

// Compile-time check that the relay is `Send`, so it can run on a multi-threaded runtime.
#[allow(dead_code, reason = "only has to compile")]
fn relay_is_send(r: Relay) {
    fn send<T: Send>(_: T) {}
    send(r);
}

#[tokio::test]
#[ignore = "needs Postgres and nats-server"]
#[expect(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "this adapter test shares observations across runtime tasks, outside the decision turn"
)]
async fn a_row_behind_a_blocked_one_is_alerted_and_a_parked_row_stops_being_retried() {
    let env = setup("parked").await;
    let mut tx = env.pool.begin().await.unwrap();
    insert(&mut tx, &envelope("evt-1", "outbox-test.nowhere"))
        .await
        .unwrap();
    insert(&mut tx, &envelope("evt-2", "outbox-test.later"))
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let ids = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let config = RelayConfig {
        budget: Duration::from_secs(1),
        max_attempts: 2,
        batch_size: 1,
        ..fast()
    };
    let relay = Relay::new(env.pool.clone(), env.js.clone(), config, {
        let ids = ids.clone();
        move |stuck| ids.lock().unwrap().push(stuck.id.clone())
    })
    .unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    for _ in 0..5 {
        relay.run_once().await.unwrap();
    }
    let mut got = ids.lock().unwrap().clone();
    got.sort();
    assert_eq!(
        got,
        ["evt-1", "evt-2"],
        "each overdue row once, even behind the blocked one"
    );
    let mut tx = env.pool.begin().await.unwrap();
    tx.execute("SELECT set_config('outbox.relay', 'on', true)")
        .await
        .unwrap();
    let attempts: i32 = sqlx::query_scalar("SELECT attempts FROM outbox WHERE id = 'evt-1'")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(attempts, 2, "parked after max_attempts");
}
