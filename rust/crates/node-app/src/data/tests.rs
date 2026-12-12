use std::fs;
use std::future::poll_fn;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use clock::{SimulatedClock, Timestamp};
use closes_file::ClosesFaultKind;
use connector_client::{DataFaultKind, LivenessStartError};
use controls_engine::{Reason, SOURCE_DIVERGENCE};
use ids::{InstrumentId, SessionId};
use instruments::{Instrument, InstrumentSet, InstrumentSpec, PriceSign, TickTable};
use journal::Disposition;
use node::{Input, VenueFact};
use node_runtime::{Arrivals, Turned};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sqlx::{Connection, Executor, PgConnection};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::mpsc;
use tokio::time::timeout;
use url::Url;

use super::*;
use crate::{Config, config::chain::NoStrategy, runner::Driver};
use node::SourceTag;

const LIMIT: Duration = Duration::from_secs(10);
const LAST: i64 = 230_400_000_000_000;

fn document(token: &Path) -> Value {
    let mut doc: Value = serde_json::from_str(include_str!("../../examples/minimal.json")).unwrap();
    for key in ["writer", "current", "audit"] {
        doc["node"][key] = json!({"file": token});
    }
    doc["data_client"]["auth"]["token_file"] = json!(token);
    doc["data_client"]["streams"][0]["delay"] = json!(0);
    doc["data"]["streams"][0]["generation"] = json!(7);
    doc["data"]["streams"][0]["baseline_sequence"] = json!(40);
    doc
}

fn with_closes(doc: &mut Value, path: &Path) {
    doc["closes"] = json!({"path": path, "source_tag": 2, "field": "close",
        "max_rows": 10, "instruments": {"ACME": "ACME"}});
    let mut second = doc["data"]["streams"][0].clone();
    second["source"] = json!(2);
    doc["data"]["streams"].as_array_mut().unwrap().push(second);
    doc["controls"]["register"].as_array_mut().unwrap().push(json!({
        "id": 21, "risk": 4, "kind": "detective", "owner": 7, "enforcer": "controls",
        "trigger": "on_fact", "evidence_schema": 4, "evidence_version": 1, "version": 1,
        "required": false
    }));
    doc["controls"]["detectors"] = json!([{
        "id": 21, "implementation": "cross_source_price", "scopes": [{"scope": "node"}],
        "subscriptions": ["data"], "state_schema_version": 1, "restriction": "halt",
        "release": "operator", "capacity": {"max_findings": 4, "pending_comparisons": 4},
        "price_comparison": {"sources": [2, 1], "instrument": "ACME", "bar_interval": 1,
                             "field": "close", "threshold": "0.05", "grace": 60000000000_u64}
    }]);
}

fn config(doc: &Value) -> Config {
    Config::from_document(&serde_json::to_vec(doc).unwrap()).unwrap()
}

fn clock(now: i64) -> SharedClock {
    SharedClock(Arc::new(SimulatedClock::new(Timestamp::from_unix_nanos(now))))
}

// Give the connector the minimal example's instrument and the bars the node expects.
fn attach(
    doc: &Value,
    node: &Node<ProductionChain>,
    clock: &SharedClock,
    faults: mpsc::Sender<Fault>,
) -> Result<(Inputs, JoinSet<()>), Error> {
    use timers::{BarIntervals, BarScheduleId, Calendar, Interval, SessionIntervals};
    let tick = Decimal::new(1, 2);
    let instrument = Instrument {
        id: InstrumentId::new("ACME").unwrap(),
        spec: InstrumentSpec::new(
            tick,
            Decimal::ONE,
            Decimal::ZERO,
            money::Currency::new("USD", 2).unwrap(),
            PriceSign::Positive,
        )
        .unwrap(),
        tick_table: TickTable::flat(tick).unwrap(),
    };
    let revision = data_engine::Revision {
        revision: 1,
        instruments: InstrumentSet::new(vec![instrument]).unwrap(),
    };
    let intervals = node.read(|s| {
        let data = s.get().views().data;
        let key = data.get().streams().next().unwrap().key;
        data.get().expected_bars(&key).unwrap().intervals().to_vec()
    });
    let session = SessionId::new(1);
    let coverage = Interval {
        start: intervals.first().unwrap().start,
        end: intervals.last().unwrap().end,
    };
    let calendar = Calendar::new(
        1,
        coverage,
        vec![SessionIntervals {
            id: session,
            intervals: vec![coverage],
        }],
        vec![],
    )
    .unwrap()
    .with_bars(vec![BarIntervals {
        id: BarScheduleId::new(1),
        session,
        intervals,
    }])
    .unwrap();
    let data = DataConfig {
        settings: serde_json::from_value(doc["data"].clone()).unwrap(),
        revisions: vec![revision].into(),
        calendar: Arc::new(calendar),
    };
    let controls: controls_engine::Settings = serde_json::from_value(doc["controls"].clone()).unwrap();
    let closes: Option<ClosesSettings> = serde_json::from_value(doc["closes"].clone()).unwrap();
    let settings = Settings {
        data: &data,
        client: &serde_json::from_value(doc["data_client"].clone()).unwrap(),
        closes: closes.as_ref(),
        detectors: &controls.detectors,
        session: &serde_json::from_value(doc["session"].clone()).unwrap(),
        session_peer_uid: serde_json::from_value(doc["node"]["session_peer_uid"].clone()).unwrap(),
    };
    start(settings, node, clock, move |fault| {
        faults.try_send(fault).unwrap()
    })
}

#[tokio::test]
async fn requires_a_comparison_to_the_right_stream_and_honours_the_peer_uid() {
    let secret = tempfile::NamedTempFile::new().unwrap();
    fs::write(secret.path(), "example").unwrap();
    let mut doc = document(secret.path());
    let clock = clock(0);
    let (tx, _rx) = mpsc::channel(4);
    doc["node"]["session_peer_uid"] = json!(u32::MAX);
    let (node, _) = config(&doc).compose::<NoStrategy>(vec![]).unwrap();
    assert!(matches!(
        attach(&doc, &node, &clock, tx.clone()),
        Err(Error::Session(LivenessStartError::BadPeerUid))
    ));
    doc["node"].as_object_mut().unwrap().remove("session_peer_uid");
    with_closes(&mut doc, secret.path());
    doc["controls"]["detectors"][0]["price_comparison"]["sources"] = json!([2, 9]);
    let (node, _) = config(&doc).compose::<NoStrategy>(vec![]).unwrap();
    assert!(matches!(attach(&doc, &node, &clock, tx), Err(Error::Comparison)));
}

#[tokio::test]
async fn session_disconnect_reaches_the_node_without_closes() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("session.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let token = tempfile::NamedTempFile::new().unwrap();
    fs::write(token.path(), "example").unwrap();
    let mut doc = document(token.path());
    doc["session"]["endpoint"] = json!(socket);
    doc["node"]["session_peer_uid"] = json!(fs::metadata(&socket).unwrap().uid());
    let (node, _) = config(&doc).compose::<NoStrategy>(vec![]).unwrap();
    let (tx, _rx) = mpsc::channel(1);
    let (mut inputs, _drains) = attach(&doc, &node, &clock(0), tx).unwrap();
    assert!(inputs.closes.is_none());
    timeout(LIMIT, async {
        let (mut peer, _) = listener.accept().await.unwrap();
        let mut line = String::new();
        BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
        let mut logon: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(logon["35"], "A");
        logon["49"] = json!("connector");
        logon["56"] = json!("node");
        peer.write_all(format!("{logon}\n").as_bytes()).await.unwrap();
        let connected = async |session: &mut LivenessClient| {
            let input = poll_fn(|cx| session.poll_input(cx)).await;
            assert_eq!(input.source(), SourceTag::new(4));
            let Input::Venue(VenueFact::SessionStatus { connected, .. }) = input.input() else {
                panic!("expected session status");
            };
            *connected
        };
        assert!(connected(&mut inputs.session).await);
        drop(peer);
        assert!(!connected(&mut inputs.session).await);
    })
    .await
    .unwrap();
}

// Both adapters read the clock synchronously at startup and again on their
// tasks. Lose both tasks before the runner takes any input.
#[tokio::test]
async fn terminal_faults_are_drained_even_while_the_runner_is_idle() {
    use std::sync::atomic::{AtomicBool, Ordering};
    struct Stopped(AtomicBool);
    impl clock::Clock for Stopped {
        fn now(&self) -> Timestamp {
            assert!(!self.0.load(Ordering::SeqCst), "injected source failure");
            Timestamp::from_unix_nanos(0)
        }
    }

    let token = tempfile::NamedTempFile::new().unwrap();
    fs::write(token.path(), "example").unwrap();
    let mut doc = document(token.path());
    let file = tempfile::NamedTempFile::new().unwrap();
    fs::write(file.path(), "instrument,date,close\n").unwrap();
    with_closes(&mut doc, file.path());
    let (node, _) = config(&doc).compose::<NoStrategy>(vec![]).unwrap();
    let stopped = Arc::new(Stopped(AtomicBool::new(false)));
    let (tx, mut rx) = mpsc::channel(4);
    let (_inputs, drains) = attach(&doc, &node, &SharedClock(stopped.clone()), tx).unwrap();
    stopped.0.store(true, Ordering::SeqCst);
    timeout(LIMIT, drains.join_all()).await.unwrap();
    let faults = [rx.try_recv().unwrap(), rx.try_recv().unwrap()];
    assert!(faults.iter().any(|f| matches!(
        f,
        Fault::Bars(DataFault {
            kind: DataFaultKind::TaskEnded,
            close: None,
            ..
        })
    )));
    assert!(faults.iter().any(|f| matches!(
        f,
        Fault::Closes(ClosesFault {
            kind: ClosesFaultKind::TaskEnded,
            row: None,
            ..
        })
    )));
    assert_eq!(rx.recv().await, None);
}

// One connection per read. Return a fixed sequence of responses without
// interpreting requests. A restarted read gets only the dates still owed.
async fn history(listener: &TcpListener, dates: &[&str]) {
    let bars: Vec<_> = dates
        .iter()
        .map(|date| {
            json!({
                "date": date, "open": "10", "high": "11", "low": "9", "close": "10", "volume": "5"
            })
        })
        .collect();
    let details = json!([{
        "conid": 1001, "symbol": "ACME", "sec_type": "STK", "long_name": "Acme",
        "primary_exchange": "XNAS", "currency": "USD", "local_symbol": "ACME",
        "trading_class": "ACME", "min_tick": "0.01", "valid_exchanges": ["SMART"],
        "time_zone": "UTC", "trading_hours": "", "liquid_hours": ""
    }]);
    let hours = json!({"conid":1001, "time_zone":"UTC", "sessions":[]});
    for body in [details, hours, json!({"conid":1001, "bars":bars})] {
        let (mut stream, _) = listener.accept().await.unwrap();
        stream.readable().await.unwrap();
        let reply = format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.to_string().len()
        );
        stream.write_all(reply.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
        tokio::io::copy(&mut stream, &mut tokio::io::sink())
            .await
            .unwrap();
    }
}

async fn commit(driver: &mut Driver, input: &mut impl Arrivals, tag: u16) {
    driver.runner.wait(input).await;
    let turn = driver.runner.turn(input).await.unwrap();
    assert!(
        matches!(turn, Turned::Committed {source, disposition: Disposition::Applied, ..}
        if source == SourceTag::new(tag)),
        "{turn:?}"
    );
}

fn position(driver: &Driver, source: u16) -> (u32, u64, i64) {
    driver.runner.node().read(|s| {
        let data = s.get().views().data;
        let stream = data
            .get()
            .streams()
            .find(|s| s.key.source == SourceTag::new(source))
            .unwrap();
        let entry = stream.entry;
        (
            entry.generation,
            entry.sequence,
            entry
                .latest
                .expect("bar must be admitted")
                .value
                .header()
                .event_time
                .unix_nanos(),
        )
    })
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn resume_interrupted_history_and_compare_the_last_close() {
    let url = std::env::var("JOURNAL_TEST_DATABASE_URL").unwrap();
    let mut db = PgConnection::connect(&url).await.unwrap();
    db.execute(
        "DROP SCHEMA IF EXISTS input_test CASCADE;
        DROP ROLE IF EXISTS input_writer, input_current, input_audit;
        CREATE SCHEMA input_test; SET search_path = input_test;
        CREATE ROLE input_writer; CREATE ROLE input_current; CREATE ROLE input_audit",
    )
    .await
    .unwrap();
    crate::migrate(
        &mut db,
        &crate::Roles {
            writer: "input_writer",
            current: "input_current",
            audit: "input_audit",
            relay: None,
        },
    )
    .await
    .unwrap();
    let mut writer = Url::parse(&url).unwrap();
    writer
        .query_pairs_mut()
        .append_pair("options", "-c role=input_writer -c search_path=input_test");
    let secret = tempfile::NamedTempFile::new().unwrap();
    fs::write(secret.path(), writer.as_str()).unwrap();
    let token = tempfile::NamedTempFile::new().unwrap();
    fs::write(token.path(), "example").unwrap();
    let file = tempfile::NamedTempFile::new().unwrap();
    fs::write(file.path(), "instrument,date,close\nACME,1970-01-03,12\n").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut doc = document(token.path());
    doc["node"]["writer"] = json!({"file": secret.path()});
    doc["data_client"]["endpoint"] = json!(format!("http://{}", listener.local_addr().unwrap()));
    // The file supplies only the newest close. Keep earlier bars within grace.
    doc["data"]["streams"][0]["bar_grace"] = json!(200_000_000_000_000_u64);
    with_closes(&mut doc, file.path());
    let config = config(&doc);
    let clock = clock(LAST);
    let mut idle = crate::runner::Sources::default();
    let (tx, _first_faults) = mpsc::channel(4);

    let mut driver = Driver::restore(&config, clock.clone()).await.unwrap();
    let (mut inputs, drains) = attach(&doc, driver.runner.node(), &clock, tx).unwrap();
    timeout(LIMIT, async {
        commit(&mut driver, &mut idle, 10).await;
        commit(&mut driver, inputs.closes.as_mut().unwrap(), 2).await;
        assert_eq!(position(&driver, 2), (7, 41, LAST));
        history(&listener, &["1970-01-01", "1970-01-02", "1970-01-03"]).await;
        commit(&mut driver, &mut inputs.bars, 1).await;
        assert_eq!(position(&driver, 1), (7, 41, 57_600_000_000_000));
    })
    .await
    .unwrap();
    drop((inputs, drains));
    driver.runner.into_journal().close().await.unwrap();

    let mut driver = Driver::restore(&config, clock.clone()).await.unwrap();
    // A changed file cannot replace the close already committed.
    fs::write(file.path(), "instrument,date,close\nACME,1970-01-03,10\n").unwrap();
    let (tx, mut rx) = mpsc::channel(4);
    let (mut inputs, drains) = attach(&doc, driver.runner.node(), &clock, tx).unwrap();
    timeout(LIMIT, async {
        commit(&mut driver, &mut idle, 10).await;
        assert!(matches!(
            rx.recv().await,
            Some(Fault::Closes(ClosesFault {
                kind: ClosesFaultKind::Conflict,
                ..
            }))
        ));
        history(&listener, &["1970-01-02", "1970-01-03"]).await;
        commit(&mut driver, &mut inputs.bars, 1).await;
        assert_eq!(position(&driver, 1), (7, 42, 144_000_000_000_000));
        commit(&mut driver, &mut inputs.bars, 1).await;
        assert_eq!(position(&driver, 1), (8, 43, LAST));
        assert_eq!(position(&driver, 2), (7, 41, LAST));
        driver.runner.node().read(|s| {
            let controls = s.get().views().controls;
            for reason in [
                Reason::Finding(SOURCE_DIVERGENCE),
                Reason::Startup,
                Reason::AuditLog,
            ] {
                assert!(
                    controls.get().holds().any(|h| h.key.reason() == reason),
                    "{reason:?}"
                );
            }
        });
        assert!(matches!(
            rx.recv().await,
            Some(Fault::Bars(DataFault {
                kind: DataFaultKind::TaskEnded,
                ..
            }))
        ));
        drop(inputs);
        drains.join_all().await;
    })
    .await
    .unwrap();
    driver.runner.into_journal().close().await.unwrap();
    db.execute("DROP SCHEMA input_test CASCADE; DROP ROLE input_writer, input_current, input_audit")
        .await
        .unwrap();
}
