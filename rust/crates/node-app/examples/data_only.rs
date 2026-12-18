//! Run the data-only guide twice on one stream. PostgreSQL is the only service.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use clock::{Clock, Timestamp};
use connector_client::{DataFaultKind, fake::FakeDataConnector};
use connector_wire::data::DailyBar;
use node::{Code, CommandData, DataFact, Fact, Notice, OutputData, Reason};
use node_app::{Config, Error, InputFault, NoticePoster, Status, start_with_poster};
use notify_http::{NoticeAt, PostError, Posted, notice_id};
use serde_json::{Value, json};
use session::{CompId, HeartbeatRange, PeerSet, Role, Timeouts};
use session_uds::{AppCodec, AppDecodeError, AppMsgType, Endpoint, TransportConfig};
use sqlx::{Connection, Executor, PgConnection};
use tokio::sync::{Mutex, watch};
use tokio::time::timeout;

// The session carries liveness only. Flag any attempt at an application message.
struct Liveness(watch::Sender<bool>);

impl AppCodec for Liveness {
    type Msg = Infallible;

    fn msg_type(&self, message: &Infallible) -> AppMsgType {
        match *message {}
    }

    fn encode(&self, message: &Infallible) -> String {
        match *message {}
    }

    fn decode(&self, _: &AppMsgType, _: &str) -> std::result::Result<Infallible, AppDecodeError> {
        self.0.send_replace(true);
        Err(AppDecodeError::InvalidPayload)
    }
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const TOKEN: &str = "example";
pub(crate) const BAR_DURATION: Duration = Duration::from_secs(5);
pub(crate) const GRACE: Duration = Duration::from_millis(100);
const LIMIT: Duration = Duration::from_secs(30);
// The holds control in minimal.json records an ingress gap as finding 3.
pub(crate) const GAP: Reason = Reason::Finding {
    control: 4,
    number: Some(3),
};

#[derive(Default)]
pub(crate) struct Received {
    pub(crate) attempts: Vec<String>,
    pub(crate) notices: BTreeMap<String, Notice>,
}

struct Recorder {
    received: Arc<Mutex<Received>>,
    lose_reply: bool,
}

impl NoticePoster for Recorder {
    async fn post(&self, at: NoticeAt, notice: &Notice) -> std::result::Result<Posted, PostError> {
        let id = notice_id(at.stream, at.seq);
        let mut received = self.received.lock().await;
        received.attempts.push(id.clone());
        received.notices.entry(id).or_insert(*notice);
        if self.lose_reply && notice.code == Code::HoldPlaced && notice.hold_reason == Some(GAP) {
            Err(PostError::Transport)
        } else {
            Ok(Posted::Delivered)
        }
    }
}

async fn add_bar(connector: &FakeDataConnector, date: &str) -> Result<()> {
    let bar: DailyBar = serde_json::from_value(json!({
        "date": date, "open": "10", "high": "11", "low": "9", "close": "10", "volume": "5"
    }))?;
    connector.bar(1001, bar).await;
    Ok(())
}

async fn history() -> Result<FakeDataConnector> {
    let connector = FakeDataConnector::start(TOKEN).await?;
    connector
        .contract(serde_json::from_value(json!({
            "conid": 1001, "symbol": "ACME", "sec_type": "STK", "long_name": "Acme",
            "primary_exchange": "XNAS", "currency": "USD", "local_symbol": "ACME",
            "trading_class": "ACME", "min_tick": "0.01", "valid_exchanges": ["SMART"],
            "time_zone": "UTC", "trading_hours": "", "liquid_hours": ""
        }))?)
        .await;
    connector
        .hours(serde_json::from_value(json!({
            "conid": 1001, "time_zone": "UTC", "sessions": []
        }))?)
        .await;
    add_bar(&connector, "1970-01-01").await?;
    add_bar(&connector, "1970-01-02").await?;
    Ok(connector)
}

fn secret(path: &Path, contents: &str) -> std::io::Result<()> {
    fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?
        .write_all(contents.as_bytes())
}

// Keep the first two dates from minimal.json. The third bar may already
// have closed by Start. A fourth keeps the reader alive after recovery.
#[allow(
    clippy::indexing_slicing,
    reason = "only indexes the checked-in JSON examples"
)]
fn document(
    dir: &Path,
    endpoint: &str,
    urls: [&str; 3],
    scenario: &Scenario<'_>,
) -> Result<(Vec<u8>, String, Timestamp)> {
    let mut doc: Value = serde_json::from_str(include_str!("minimal.json"))?;
    doc.as_object_mut().ok_or("expected an object")?.remove("notify");
    for (role, url) in ["writer", "current", "audit"].into_iter().zip(urls) {
        let path = dir.join(role);
        secret(&path, url)?;
        doc["node"][role] = json!({"file": path});
    }
    let token = dir.join("token");
    secret(&token, TOKEN)?;
    doc["session"]["endpoint"] = json!(dir.join("session.sock"));
    doc["data_client"]["auth"]["token_file"] = json!(token);
    doc["data_client"]["endpoint"] = json!(endpoint);
    doc["data_client"]["retry"]["max_attempts"] = json!(1);
    doc["data_client"]["streams"][0]["delay"] = json!(0);
    doc["data_client"]["streams"][0]["date_offset_minutes"] = json!(0);
    doc["node"]["shutdown_secs"] = json!(scenario.shutdown_secs);

    let now = scenario.calendar_clock.now();
    let close = now.plus(BAR_DURATION);
    let tomorrow = close.plus(Duration::from_secs(86400));
    let date = jiff::Timestamp::from_nanosecond(i128::from(close.unix_nanos()))?
        .to_zoned(jiff::tz::TimeZone::UTC)
        .date()
        .to_string();
    let calendar = &mut doc["node"]["calendars"][0];
    calendar["coverage"]["end"] = json!(tomorrow.unix_nanos());
    let bars = calendar["schedules"][0]["bars"]
        .as_array_mut()
        .ok_or("missing schedule")?;
    bars.truncate(2);
    bars.push(json!({"start": now.unix_nanos(), "end": close.unix_nanos()}));
    bars.push(
        json!({"start": close.plus(Duration::from_secs(1)).unix_nanos(), "end": tomorrow.unix_nanos()}),
    );
    doc["data"]["streams"][0]["bar_grace"] = json!(scenario.grace.as_nanos());

    let file = dir.join("closes.csv");
    fs::write(&file, format!("instrument,date,close\nACME,{date},10\n"))?;
    doc["closes"] = json!({"path": file, "source_tag": 2, "field": "close", "poll_interval": 100,
        "max_rows": 10, "instruments": {"ACME": "ACME"}});
    let mut second = doc["data"]["streams"][0].clone();
    second["source"] = json!(2);
    doc["data"]["streams"]
        .as_array_mut()
        .ok_or("missing streams")?
        .push(second);
    // Use the built-in comparison and its control registration from the reference.
    let reference: Value =
        serde_json::from_str(include_str!("../../../../docs/guides/example-manifest.json"))?;
    let comparison = |field: &str| {
        reference["controls"][field]
            .as_array()
            .and_then(|entries| entries.iter().find(|entry| entry["id"] == 21))
            .ok_or("missing comparison control")
    };
    doc["controls"]["register"]
        .as_array_mut()
        .ok_or("missing register")?
        .push(comparison("register")?.clone());
    doc["controls"]["detectors"] = json!([comparison("detectors")?]);
    Ok((serde_json::to_vec(&doc)?, date, close))
}

pub(crate) async fn journal(db: &mut PgConnection) -> Result<Vec<node::DurableTurn<CommandData>>> {
    let mut tx = db.begin().await?;
    tx.execute("SET LOCAL journal.writer = 'on'").await?;
    let documents: Vec<Vec<u8>> = sqlx::query_scalar("SELECT document FROM journal_turn ORDER BY first_seq")
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    let codec = journal::Codec::new(journal::Limits::new(256, 1, 1)?);
    documents
        .into_iter()
        .map(|bytes| Ok(node::decode_turn(codec, &bytes, &mut vec![0; bytes.len()])?))
        .collect()
}

pub(crate) struct Scenario<'a> {
    pub(crate) calendar_clock: &'a dyn Clock,
    pub(crate) grace: Duration,
    pub(crate) shutdown_secs: u64,
    pub(crate) start_at: Option<Timestamp>,
    pub(crate) supply_bar: bool,
}

pub(crate) struct Report {
    #[cfg(test)]
    pub(crate) restart_status: (bool, Option<InputFault>),
    #[cfg(test)]
    pub(crate) config: Config,
    pub(crate) received: Received,
    pub(crate) requests: Vec<(String, String)>,
    pub(crate) reads_before_restart: usize,
    pub(crate) attempts_before_restart: usize,
}

pub(crate) async fn run(urls: [&str; 3], scenario: Scenario<'_>) -> Result<Report> {
    let [_, current, audit] = urls;
    let mut reader = PgConnection::connect(current)
        .await
        .map_err(|_| "cannot connect as current")?;
    let mut verifier = PgConnection::connect(audit)
        .await
        .map_err(|_| "cannot connect as audit")?;
    let dir = tempfile::tempdir_in("/tmp")?;
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
    let role = Role::Acceptor {
        peers: PeerSet::new([CompId::new("node")?])?,
        heartbeats: HeartbeatRange::default(),
    };
    let (unexpected, mut messages) = watch::channel(false);
    let endpoint = Endpoint {
        socket: dir.path().join("session.sock"),
        session: session::Config::new(CompId::new("connector")?, role, Timeouts::default())?,
        transport: TransportConfig::default(),
        codec: Liveness(unexpected),
    };
    let (_, outgoing) = watch::channel(None);
    let (_stop, stopped) = watch::channel(false);
    let acceptor = session_uds::accept(endpoint, outgoing, Arc::new(|_| {}), stopped);
    tokio::select! {
        result = acceptor => {
            result?;
            Err("session acceptor stopped".into())
        },
        _ = messages.changed() => Err("unexpected session message".into()),
        result = run_twice(dir.path(), urls, &scenario, &mut reader, &mut verifier) => result,
    }
}

async fn run_twice(
    dir: &Path,
    urls: [&str; 3],
    scenario: &Scenario<'_>,
    reader: &mut PgConnection,
    verifier: &mut PgConnection,
) -> Result<Report> {
    let connector = history().await?;
    let (bytes, date, close) = document(dir, connector.endpoint(), urls, scenario)?;
    let received = Arc::new(Mutex::new(Received::default()));
    let poster = |lose_reply| Recorder {
        received: received.clone(),
        lose_reply,
    };

    let running = start_with_poster(Config::from_document(&bytes)?, vec![], poster(true)).await?;
    let mut status = running.status();
    // The client has selected its history range. Start runs on the first poll of run_until.
    if let Some(at) = scenario.start_at {
        tokio::time::sleep(at.since(clock::RealClock::new().now())).await;
    }
    let mut observation = Ok(());
    let shutdown = async {
        observation = wait_for_miss(&mut status, reader, &received, close, scenario.grace).await;
    };
    let result = timeout(LIMIT, running.run_until(shutdown)).await?;
    observation?;
    match result {
        Err(Error::DrainDeadline) => println!("Missing bar for {date}. Notice still pending at shutdown."),
        Err(error) => return Err(error.into()),
        Ok(()) => return Err("expected an unacknowledged notice".into()),
    }
    let reads_before_restart = connector.requests().await.len();
    let attempts_before_restart = received.lock().await.attempts.len();
    if scenario.supply_bar {
        add_bar(&connector, &date).await?;
    }
    let running = start_with_poster(Config::from_document(&bytes)?, vec![], poster(false)).await?;
    let mut status = running.status();
    let mut observation = Ok(());
    #[cfg(test)]
    let mut restart_status = (false, None);
    let shutdown = async {
        let recovery_date = scenario.supply_bar.then_some(date.as_str());
        observation = wait_for_projections(&mut status, reader, verifier, recovery_date).await;
        #[cfg(test)]
        {
            let current = status.borrow();
            restart_status = (current.ready(), current.last_input_fault);
        }
    };
    timeout(LIMIT, running.run_until(shutdown)).await??;
    observation?;
    let received = std::mem::take(&mut *received.lock().await);
    Ok(Report {
        #[cfg(test)]
        restart_status,
        #[cfg(test)]
        config: Config::from_document(&bytes)?,
        received,
        requests: connector.requests().await,
        reads_before_restart,
        attempts_before_restart,
    })
}

pub(crate) fn missed_bar(turn: &node::DurableTurn<CommandData>) -> bool {
    turn.outputs().iter().any(|r| {
        matches!(r.payload(), OutputData::Fact(Fact::Data(DataFact::Quality(q)))
            if q.stream.source.get() == 1 && q.defects.contains(data_engine::Defects::MISSING_BAR))
    })
}

fn recovered_bar(turn: &node::DurableTurn<CommandData>, sequence: u64) -> bool {
    turn.outputs().iter().any(|r| {
        matches!(r.payload(), OutputData::Fact(Fact::Data(DataFact::Recovered(f)))
            if f.stream.source.get() == 1 && f.sequence == sequence)
    })
}

// Ignore the miss for overdue history before this close. Normally the grace
// timer records the next miss, but a late Start can already cover all three bars.
async fn wait_for_miss(
    status: &mut watch::Receiver<Status>,
    reader: &mut PgConnection,
    received: &Mutex<Received>,
    close: Timestamp,
    grace: Duration,
) -> Result<()> {
    status.wait_for(Status::ready).await?;
    println!("Ready for data. Trading remains halted.");
    status
        .wait_for(|s| {
            matches!(s.last_input_fault, Some(InputFault::Bars(f))
                if f.kind == DataFaultKind::NoBar && f.close == Some(close))
                && s.last_post_error.is_some()
        })
        .await?;
    loop {
        let retried = {
            let log = received.lock().await;
            log.attempts.len() > log.notices.len()
        };
        if retried {
            let turns = journal(reader).await?;
            // A history baseline committed at or after the deadline leaves the
            // initial miss open, and that one now covers this close.
            if turns
                .iter()
                .any(|t| t.input().now() >= close.plus(grace) && recovered_bar(t, 2))
            {
                println!("History arrived after the grace deadline.");
                return Ok(());
            }
            if let Some(turn) = turns.iter().find(|t| t.input().now() >= close && missed_bar(t)) {
                if matches!(turn.input().payload().0, node::Input::Timer(_)) {
                    println!("The grace timer recorded the miss.");
                } else {
                    println!("The miss was recorded without a timer turn.");
                }
                return Ok(());
            }
        }
        status.changed().await?;
    }
}

// Stop only after both projectors have caught up after restart. Stop itself
// adds another turn, which a projector may pick up on the next run.
async fn wait_for_projections(
    status: &mut watch::Receiver<Status>,
    reader: &mut PgConnection,
    verifier: &mut PgConnection,
    recovery_date: Option<&str>,
) -> Result<()> {
    status
        .wait_for(|s| s.ready() && (recovery_date.is_some() || s.last_input_fault.is_some()))
        .await?;
    println!("Ready again. Checking the journal and projections.");
    loop {
        let turns = journal(reader).await?;
        if recovery_date.is_none() || turns.iter().any(|t| recovered_bar(t, 3)) {
            let end = turns.last().ok_or("missing turns")?.footer().end.get();
            let cursor: Option<i64> = sqlx::query_scalar("SELECT applied_end FROM projection_cursor")
                .fetch_optional(&mut *reader)
                .await?;
            let head: Option<i64> = sqlx::query_scalar("SELECT applied_end FROM projection_audit_head")
                .fetch_optional(&mut *verifier)
                .await?;
            if cursor == Some(i64::try_from(end)?) && head == cursor {
                if let Some(date) = recovery_date {
                    println!("Recovered {date}. Both projections reached position {end}.");
                }
                return Ok(());
            }
        }
        status.changed().await?;
    }
}

#[cfg(not(test))]
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let connection = |name| std::env::var(name).map_err(|_| format!("set {name}"));
    let report = run(
        [
            &connection("JOURNAL_URL")?,
            &connection("CURRENT_URL")?,
            &connection("AUDIT_URL")?,
        ],
        Scenario {
            calendar_clock: &clock::RealClock::new(),
            grace: GRACE,
            shutdown_secs: 2,
            start_at: None,
            supply_bar: true,
        },
    )
    .await?;
    println!(
        "Stopped. {} reads ({} before restart), {} notice attempts ({} before restart), {} distinct notice IDs.",
        report.requests.len(),
        report.reads_before_restart,
        report.received.attempts.len(),
        report.attempts_before_restart,
        report.received.notices.len()
    );
    Ok(())
}
