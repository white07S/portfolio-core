//! Exercise the Cargo example against a disposable PostgreSQL schema.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration fixtures fail by panicking"
)]

#[path = "../crates/node-app/examples/data_only.rs"]
mod example;
#[path = "../crates/node-app/tests/support/mod.rs"]
mod support;

use std::num::NonZeroU32;

use clock::{Clock, RealClock, SimulatedClock, Timestamp};
use connector_wire::data::DailyBarsRequest;
use data_engine::Defects;
use journal::{Disposition, StreamId};
use node::{Code, DataFact, Fact, OutputData, Reason, Scope, Severity};
use node_app::{Roles, migrate};
use projections_postgres::{Verification, verify_audit_log};
use sqlx::{Connection, Executor, PgConnection};

#[tokio::test]
#[ignore = "needs JOURNAL_TEST_DATABASE_URL with schema and role creation"]
async fn history_gap_and_recovery_with_only_postgres() {
    check_run(&RealClock::new()).await;
}

#[tokio::test]
#[ignore = "needs JOURNAL_TEST_DATABASE_URL with schema and role creation"]
async fn start_after_the_deadline_reports_one_miss_and_resumes_the_notice() {
    // Put the five-second bar in the past without sleeping or changing the node clock.
    let now = RealClock::new().now();
    let bar_start = Timestamp::from_unix_nanos(now.unix_nanos().saturating_sub(8_000_000_000));
    let turns = check_run(&SimulatedClock::new(bar_start)).await;
    let start = &turns[0];
    assert!(matches!(
        start.input().payload().0,
        node::Input::Lifecycle(node::LifecycleInput::Start)
    ));
    assert!(start.input().now() > bar_start.plus(example::BAR_DURATION).plus(example::GRACE));
    assert!(example::missed_bar(start));
    assert_eq!(turns.iter().filter(|turn| example::missed_bar(turn)).count(), 1);
}

async fn check_run(calendar_clock: &impl Clock) -> Vec<node::DurableTurn<node::CommandData>> {
    let mut db = support::Database::new().await;
    let report = example::run(
        [
            db.url("writer").as_str(),
            db.url("current").as_str(),
            db.url("audit").as_str(),
        ],
        calendar_clock,
    )
    .await
    .unwrap();
    let turns = example::journal(&mut db.owner).await.unwrap();
    check_offline_reader(&mut db, &report.config, &turns).await;
    let recovered = check_journal(&turns, report);
    check_projections(&mut db.owner, recovered).await;
    db.close().await;
    turns
}

async fn check_offline_reader(
    db: &mut support::Database,
    config: &node_app::Config,
    expected: &[node::DurableTurn<node::CommandData>],
) {
    // The example has stopped and removed its temporary credentials.
    let schema = &db.schema;
    let grants = format!(
        "CREATE ROLE {schema}_reader;
         GRANT USAGE ON SCHEMA {schema} TO {schema}_reader;
         GRANT SELECT ON journal_schema, journal_stream, journal_turn TO {schema}_reader"
    );
    db.owner.execute(grants.as_str()).await.unwrap();
    let mut connection = PgConnection::connect(db.url("reader").as_str()).await.unwrap();
    connection
        .execute("SET default_transaction_read_only = on")
        .await
        .unwrap();
    let mut reader = config.open_reader(connection).await.unwrap();
    let mut actual = Vec::new();
    let mut pages = 0_usize;
    while let Some(page) = reader.next_page().await.unwrap() {
        assert!(!page.is_empty());
        actual.extend(page);
        assert!(actual.len() <= expected.len());
        pages = pages.checked_add(1).unwrap();
    }
    assert!(pages > 1);
    assert_eq!(actual, expected);
    assert!(reader.next_page().await.unwrap().is_none());
    reader.close().await.unwrap();
    let cleanup = format!("DROP OWNED BY {schema}_reader; DROP ROLE {schema}_reader");
    db.owner.execute(cleanup.as_str()).await.unwrap();
}

fn check_reads(report: &example::Report, history_before_restart: bool) {
    let (first, second) = report.requests.split_at(report.reads_before_restart);
    let ranges = |requests: &[(String, String)]| {
        let mut bars = Vec::new();
        for (path, body) in requests {
            match path.as_str() {
                "/v1/contract-details" | "/v1/trading-hours" => {}
                "/v1/daily-bars" => {
                    let request: DailyBarsRequest = serde_json::from_str(body).unwrap();
                    bars.push((request.from, request.to));
                }
                _ => panic!("unexpected connector request {path}"),
            }
        }
        bars
    };
    let before = ranges(first);
    let history = ("1970-01-01".parse().unwrap(), "1970-01-02".parse().unwrap());
    if history_before_restart {
        assert_eq!(before.len(), 2);
        assert_eq!(before[0], history);
        assert_eq!(before[1].0, before[1].1);
        assert!(before[1].0 > history.1);
    } else {
        // A late catch-up requests all three bars and delivers none until the range is complete.
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].0, history.0);
        assert!(before[0].1 > history.1);
    }
    assert_eq!(ranges(second), [*before.last().unwrap()]);
}

const STREAM: StreamId = StreamId::new([1; 16]);

fn check_journal(turns: &[node::DurableTurn<node::CommandData>], report: example::Report) -> i64 {
    let mut bars = Vec::new();
    let mut closes = Vec::new();
    let mut misses = Vec::new();
    let mut recovered = None;
    let mut notices = std::collections::BTreeMap::new();
    let mut gap_id = None;
    let mut starts = 0_u8;
    for turn in turns {
        assert_eq!(turn.footer().disposition, Disposition::Applied);
        if matches!(
            turn.input().payload().0,
            node::Input::Lifecycle(node::LifecycleInput::Start)
        ) {
            starts = starts.checked_add(1).unwrap();
        }
        for output in turn.outputs() {
            match output.payload() {
                OutputData::Command(_) => panic!("unexpected order command"),
                OutputData::Notice(n) => {
                    let id = notify_http::notice_id(STREAM, output.seq());
                    if n.code == Code::HoldPlaced
                        && n.scope == Scope::Instrument(ids::InstrumentId::new("ACME").unwrap())
                    {
                        assert_eq!(n.severity, Severity::Critical);
                        assert_eq!(
                            n.hold_reason,
                            Some(Reason::Finding {
                                control: 4,
                                number: Some(3)
                            })
                        );
                        assert_eq!(starts, 1);
                        assert!(example::missed_bar(turn));
                        assert!(gap_id.replace(id.clone()).is_none(), "duplicate gap notice");
                    }
                    notices.insert(id, *n);
                }
                OutputData::Fact(Fact::Data(DataFact::Admitted(a))) => {
                    let obs = a.observation;
                    let header = obs.value.header();
                    if header.source.get() == 1 {
                        bars.push((starts, obs.generation, obs.sequence, header.event_time));
                    } else {
                        assert_eq!(header.source.get(), 2);
                        closes.push(header.event_time);
                    }
                }
                OutputData::Fact(Fact::Data(DataFact::Quality(q)))
                    if q.stream.source.get() == 1 && q.defects.contains(Defects::MISSING_BAR) =>
                {
                    assert_eq!(starts, 1, "restart repeated the miss");
                    misses.push((bars.len(), turn));
                }
                OutputData::Fact(Fact::Data(DataFact::Recovered(r)))
                    if r.stream.source.get() == 1 && starts == 2 =>
                {
                    assert!(r.cleared.contains(Defects::MISSING_BAR));
                    assert_eq!((r.generation, r.sequence), (bars[2].1, 3));
                    recovered = Some(turn.footer().end.get());
                }
                OutputData::Fact(_) | OutputData::HoldRequest(_) => {}
            }
        }
    }
    assert_eq!(starts, 2);
    assert_eq!(bars.len(), 3);
    assert_eq!(closes.len(), 1);
    assert!(closes[0] > bars[1].3);
    let first = Timestamp::from_unix_nanos(57_600_000_000_000);
    let second = Timestamp::from_unix_nanos(144_000_000_000_000);
    let history_before_restart = bars[0].0 == 1;
    check_reads(&report, history_before_restart);
    if history_before_restart {
        assert_eq!(bars, [(1, 1, 1, first), (1, 2, 2, second), (2, 3, 3, closes[0])]);
        assert_eq!(misses.len(), 2);
        assert_eq!(misses[1].0, 2);
        assert!(matches!(misses[1].1.input().payload().0,
            node::Input::Timer(fired) if fired.scheduled_at == closes[0].plus(example::GRACE)));
    } else {
        assert_eq!(bars, [(2, 1, 1, first), (2, 1, 2, second), (2, 2, 3, closes[0])]);
        assert_eq!(misses.len(), 1);
        assert!(misses[0].1.input().now() >= closes[0]);
    }

    let received = report.received;
    let gap_id = gap_id.expect("notice for the missed ACME bar");
    assert_eq!(received.notices, notices);
    let (before, resumed) = received.attempts.split_at(report.attempts_before_restart);
    assert!(
        before.iter().filter(|id| **id == gap_id).count() >= 2,
        "expected a retry before restart"
    );
    assert_eq!(resumed.first(), Some(&gap_id));
    assert_eq!(resumed.iter().filter(|id| **id == gap_id).count(), 1);

    i64::try_from(recovered.expect("committed recovery")).unwrap()
}

async fn check_projections(db: &mut sqlx::PgConnection, recovered: i64) {
    let (cursor, head, held, pending, published): (i64, i64, bool, i64, i64) = sqlx::query_as(
        "SELECT c.applied_end, a.applied_end,
           EXISTS(SELECT FROM projection_hold WHERE reason='startup' AND placed AND state='halted'),
           (SELECT count(*) FROM journal_obligation WHERE NOT acknowledged),
           (SELECT count(*) FROM outbox)
         FROM projection_cursor c JOIN projection_audit_head a USING (stream_id)",
    )
    .fetch_one(&mut *db)
    .await
    .unwrap();
    assert!(cursor >= recovered && head >= recovered);
    assert!(held);
    assert_eq!((pending, published), (0, 0));
    let snapshot: bool = sqlx::query_scalar(
        "SELECT at_seq = committed_end FROM journal_snapshot JOIN journal_stream USING (stream_id)",
    )
    .fetch_one(&mut *db)
    .await
    .unwrap();
    assert!(snapshot, "clean stop saved a snapshot");
    let chain = verify_audit_log(db, STREAM, NonZeroU32::new(10000).unwrap())
        .await
        .unwrap();
    assert!(matches!(chain, Verification::Intact { entries, .. } if entries > 0));
}
