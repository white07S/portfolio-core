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
use std::time::Duration;

use clock::{Clock, RealClock, SimulatedClock, Timestamp};
use connector_client::{DataFault, DataFaultKind};
use connector_wire::data::DailyBarsRequest;
use data_engine::Defects;
use journal::{Disposition, StreamId};
use node::{Code, DataFact, Fact, OutputData, Reason, Scope, Severity};
use node_app::{InputFault, Roles, migrate};
use projections_postgres::{Verification, verify_audit_log};
use sqlx::{Connection, Executor, PgConnection};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Timing {
    BeforeClose,
    EarlyAttachLateStart,
    AttachDuringGrace,
    BothAfterGrace,
}

#[tokio::test]
#[ignore = "needs JOURNAL_TEST_DATABASE_URL with schema and role creation"]
async fn history_gap_and_recovery_with_only_postgres() {
    check_run(Timing::BeforeClose, true).await;
}

#[tokio::test]
#[ignore = "needs JOURNAL_TEST_DATABASE_URL with schema and role creation"]
async fn client_attaches_before_close_but_start_follows_grace() {
    check_run(Timing::EarlyAttachLateStart, true).await;
}

#[tokio::test]
#[ignore = "needs JOURNAL_TEST_DATABASE_URL with schema and role creation"]
async fn client_attaches_and_start_commits_during_grace() {
    check_run(Timing::AttachDuringGrace, true).await;
}

#[tokio::test]
#[ignore = "needs JOURNAL_TEST_DATABASE_URL with schema and role creation"]
async fn start_after_the_deadline_reports_one_miss_and_resumes_the_notice() {
    check_run(Timing::BothAfterGrace, true).await;
}

#[tokio::test]
#[ignore = "needs JOURNAL_TEST_DATABASE_URL with schema and role creation"]
async fn restart_while_the_bar_is_still_missing_keeps_the_hold_and_retries_the_same_notice() {
    check_run(Timing::BothAfterGrace, false).await;
}

async fn check_run(timing: Timing, supply_bar: bool) {
    let mut db = support::Database::new().await;
    let now = RealClock::new().now();
    // Move the close into the past for late attachment. Widen grace so the
    // within-grace case does not depend on fitting startup into 100 ms.
    let offset = example::BAR_DURATION.saturating_add(Duration::from_secs(1));
    let past = Timestamp::from_unix_nanos(
        now.unix_nanos()
            .saturating_sub(i64::try_from(offset.as_nanos()).unwrap()),
    );
    let bar_start = match timing {
        Timing::BeforeClose | Timing::EarlyAttachLateStart => now,
        Timing::AttachDuringGrace | Timing::BothAfterGrace => past,
    };
    let grace = if timing == Timing::AttachDuringGrace {
        Duration::from_secs(10)
    } else {
        example::GRACE
    };
    let close = bar_start.plus(example::BAR_DURATION);
    let deadline = close.plus(grace);
    let report = example::run(
        [
            db.url("writer").as_str(),
            db.url("current").as_str(),
            db.url("audit").as_str(),
        ],
        example::Scenario {
            calendar_clock: &SimulatedClock::new(bar_start),
            grace,
            // The shutdown budget first covers committing any pending turn,
            // a waiting gap and Stop. Only then does the drain run. On the first
            // run it uses all the time left because the poster never acknowledges.
            // Ten seconds allow for a slow journal write.
            shutdown_secs: 10,
            start_at: (timing == Timing::EarlyAttachLateStart).then_some(deadline),
            supply_bar,
        },
    )
    .await
    .unwrap();
    let turns = example::journal(&mut db.owner).await.unwrap();
    check_offline_reader(&mut db, &report.config, &turns).await;
    check_notices(&turns, &report);
    let start = turns[0].input().now();
    let history_before_restart = matches!(timing, Timing::BeforeClose | Timing::EarlyAttachLateStart);
    check_reads(&report, history_before_restart);
    match timing {
        Timing::BeforeClose => assert!(start < close),
        Timing::AttachDuringGrace => assert!((close..deadline).contains(&start)),
        Timing::EarlyAttachLateStart | Timing::BothAfterGrace => assert!(start >= deadline),
    }

    if !supply_bar {
        let (ready, fault) = report.restart_status;
        assert!(ready);
        assert_eq!(
            fault,
            Some(InputFault::Bars(DataFault {
                source: node::SourceTag::new(1),
                instrument: ids::InstrumentId::new("ACME").unwrap(),
                close: Some(close),
                kind: DataFaultKind::NoBar,
            }))
        );
    }
    let through = check_journal(&turns, close, deadline, history_before_restart, supply_bar);
    check_projections(&mut db.owner, through).await;
    db.close().await;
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

fn check_notices(turns: &[node::DurableTurn<node::CommandData>], report: &example::Report) {
    let mut notices = std::collections::BTreeMap::new();
    let mut gap_id = None;
    let mut audit = Vec::new();
    for turn in turns {
        for output in turn.outputs() {
            let OutputData::Notice(n) = output.payload() else {
                continue;
            };
            let id = notify_http::notice_id(STREAM, output.seq());
            if n.hold_reason == Some(Reason::AuditLog) {
                audit.push(n.code);
            } else {
                assert_eq!(
                    n.scope,
                    Scope::Instrument(ids::InstrumentId::new("ACME").unwrap())
                );
                assert_eq!(n.code, Code::HoldPlaced);
                assert_eq!(n.severity, Severity::Critical);
                assert_eq!(n.hold_reason, Some(example::GAP));
                assert_eq!(turn, &turns[0]);
                assert!(example::missed_bar(turn));
                assert!(gap_id.replace(id.clone()).is_none(), "duplicate gap notice");
            }
            assert!(notices.insert(id, *n).is_none());
        }
    }
    assert_eq!(audit, [Code::HoldPlaced, Code::HoldReleased].repeat(2));
    let received = &report.received;
    let gap_id = gap_id.expect("notice for the missed ACME bar");
    assert_eq!(received.notices, notices);
    let (before, resumed) = received.attempts.split_at(report.attempts_before_restart);
    assert!(
        before.iter().filter(|id| **id == gap_id).count() >= 2,
        "expected a retry before restart"
    );
    assert_eq!(resumed.first(), Some(&gap_id));
    assert_eq!(resumed.iter().filter(|id| **id == gap_id).count(), 1);
}

fn check_journal(
    turns: &[node::DurableTurn<node::CommandData>],
    close: Timestamp,
    deadline: Timestamp,
    history_before_restart: bool,
    supply_bar: bool,
) -> i64 {
    let mut bars = Vec::new();
    let mut closes = Vec::new();
    let mut misses = Vec::new();
    let mut recovered = None;
    let mut starts = Vec::new();
    let mut baseline = None;
    for turn in turns {
        assert_eq!(turn.footer().disposition, Disposition::Applied);
        if matches!(
            turn.input().payload().0,
            node::Input::Lifecycle(node::LifecycleInput::Start)
        ) {
            starts.push(turn);
        }
        for output in turn.outputs() {
            match output.payload() {
                OutputData::Command(_) => panic!("unexpected order command"),
                OutputData::Fact(Fact::Data(DataFact::Admitted(a))) => {
                    let obs = a.observation;
                    let header = obs.value.header();
                    if header.source.get() == 1 {
                        bars.push((starts.len(), obs.generation, obs.sequence, header.event_time));
                    } else {
                        assert_eq!(header.source.get(), 2);
                        closes.push(header.event_time);
                    }
                }
                OutputData::Fact(Fact::Data(DataFact::Quality(q)))
                    if q.stream.source.get() == 1 && q.defects.contains(Defects::MISSING_BAR) =>
                {
                    misses.push((bars.len(), turn));
                }
                OutputData::Fact(Fact::Data(DataFact::Recovered(r))) if r.stream.source.get() == 1 => {
                    // A baseline that lacks a close past its grace keeps the miss open.
                    let overdue = starts.len() == 1 && turn.input().now() >= deadline;
                    assert_eq!(r.cleared.contains(Defects::MISSING_BAR), !overdue);
                    if starts.len() == 1 {
                        assert_eq!((r.generation, r.sequence), (2, 2));
                        assert!(baseline.replace(turn.input().now()).is_none());
                    } else {
                        assert_eq!((r.generation, r.sequence), (bars[2].1, 3));
                        assert!(recovered.replace(turn.footer().end.get()).is_none());
                    }
                }
                OutputData::Fact(_)
                | OutputData::StrategyRecord(_)
                | OutputData::HoldRequest(_)
                | OutputData::Notice(_) => {}
            }
        }
    }
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[0], &turns[0]);
    assert_eq!(closes, [close]);
    assert_eq!(baseline.is_some(), history_before_restart);
    assert_eq!(misses.first(), Some(&(0, starts[0])));
    let first = Timestamp::from_unix_nanos(57_600_000_000_000);
    let second = Timestamp::from_unix_nanos(144_000_000_000_000);
    if let Some(at) = baseline {
        assert_eq!(bars, [(1, 1, 1, first), (1, 2, 2, second), (2, 3, 3, close)]);
        if at < deadline {
            assert_eq!(misses.len(), 2);
            assert_eq!(misses[1].0, 2);
            assert!(matches!(misses[1].1.input().payload().0,
                node::Input::Timer(fired) if fired.scheduled_at == deadline));
        } else {
            // The miss recorded at Start stays open through the late history.
            assert_eq!(misses.len(), 1, "a second miss while one was open");
        }
    } else {
        assert_eq!(misses.len(), 1, "restart repeated an uncleared miss");
        if supply_bar {
            assert_eq!(bars, [(2, 1, 1, first), (2, 1, 2, second), (2, 2, 3, close)]);
        } else {
            assert!(bars.is_empty());
            assert!(recovered.is_none());
        }
    }

    let through = if supply_bar {
        recovered.expect("committed recovery")
    } else {
        starts[1].footer().end.get()
    };
    i64::try_from(through).unwrap()
}

async fn check_projections(db: &mut sqlx::PgConnection, through: i64) {
    let (cursor, head, held, pending, published): (i64, i64, bool, i64, i64) = sqlx::query_as(
        "SELECT c.applied_end, a.applied_end,
           EXISTS(SELECT FROM projection_hold WHERE reason='startup' AND placed AND state='halted')
           AND EXISTS(SELECT FROM projection_hold WHERE scope='instrument:ACME'
                      AND reason='finding:4:3' AND placed AND state='halted'),
           (SELECT count(*) FROM journal_obligation WHERE NOT acknowledged),
           (SELECT count(*) FROM outbox)
         FROM projection_cursor c JOIN projection_audit_head a USING (stream_id)",
    )
    .fetch_one(&mut *db)
    .await
    .unwrap();
    assert!(cursor >= through && head >= through);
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
