#![allow(clippy::unwrap_used, reason = "a failed unwrap fails the test")]
#![allow(clippy::panic, reason = "a test fails by panicking")]
//! The data client against the fake connector. Everything here is made up.

use std::future::poll_fn;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clock::{Clock, RealClock, Timestamp};
use connector_client::fake::{DataScript, FakeDataConnector};
use connector_client::{
    Auth, BarsOfSetting, DataClient, DataClientSettings, DataFault, DataFaultKind, DataSources,
    DataStreamSettings, Position, RetrySettings, StartError,
};
use connector_wire::data::{ContractDetails, DailyBar, DailyBarsRequest, Session, TradingHours};
use data_engine::{BarInterval, Observation, Revision, StreamKey, StreamKind, Value};
use ids::{InstrumentId, SessionId};
use instruments::{Instrument, InstrumentSet, InstrumentSpec, PriceSign, TickTable};
use market_data::{Bar, Header, SourceTag};
use money::{Currency, Price, Size};
use node::{Input, MarketData};
use node_runtime::{Arrivals as _, External};
use rust_decimal::Decimal;
use tempfile::TempDir;
use timers::{BarIntervals, BarScheduleId, Calendar, Interval, SessionIntervals};
use tokio::sync::mpsc;

const TOKEN: &str = "made-up-token";
const CONID: i32 = 1001;
const SOURCE: SourceTag = SourceTag::new(7);

/// Real time, shifted to start close to a UTC midnight, so that two bars a few milliseconds
/// apart fall on two dates.
struct Shifted {
    real: RealClock,
    started: Timestamp,
    /// The time shown at the start, in milliseconds from midnight.
    from: i64,
}

const MIDNIGHT: &str = "2026-03-03T00:00:00Z";

fn midnight() -> Timestamp {
    let at: jiff::Timestamp = MIDNIGHT.parse().unwrap();
    Timestamp::from_unix_nanos(i64::try_from(at.as_nanosecond()).unwrap())
}

fn millis_from_midnight(millis: i64) -> Timestamp {
    let nanos = millis.checked_mul(1_000_000).unwrap();
    Timestamp::from_unix_nanos(midnight().unix_nanos().checked_add(nanos).unwrap())
}

impl Clock for Shifted {
    fn now(&self) -> Timestamp {
        millis_from_midnight(self.from).plus(self.real.now().since(self.started))
    }
}

fn clock(from: i64) -> Arc<Shifted> {
    let real = RealClock::new();
    let started = real.now();
    Arc::new(Shifted { real, started, from })
}

/// The open and close of the two bars, in milliseconds from midnight: one closes before it and
/// one after it.
const BARS: [(i64, i64); 2] = [(-90, -50), (-40, 50)];

fn open(index: usize) -> Timestamp {
    millis_from_midnight(BARS.get(index).unwrap().0)
}

fn close(index: usize) -> Timestamp {
    millis_from_midnight(BARS.get(index).unwrap().1)
}

fn calendar() -> Calendar {
    let coverage = Interval {
        start: millis_from_midnight(-86_400_000),
        end: millis_from_midnight(86_400_000),
    };
    let session = SessionId::new(1);
    Calendar::new(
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
        id: BarScheduleId::new(5),
        session,
        intervals: (0..2)
            .map(|index| Interval {
                start: open(index),
                end: close(index),
            })
            .collect(),
    }])
    .unwrap()
}

fn instrument() -> InstrumentId {
    InstrumentId::new("ACME").unwrap()
}

fn decimal(text: &str) -> Decimal {
    Decimal::from_str_exact(text).unwrap()
}

fn revisions() -> Vec<Revision> {
    let usd = Currency::new("USD", 2).unwrap();
    let spec = InstrumentSpec::new(
        decimal("0.01"),
        decimal("1"),
        Decimal::ZERO,
        usd,
        PriceSign::Positive,
    )
    .unwrap();
    let tick_table = TickTable::new(vec![(Decimal::ZERO, decimal("0.01"))]).unwrap();
    let acme = Instrument {
        id: instrument(),
        spec,
        tick_table,
    };
    vec![Revision {
        revision: 1,
        instruments: InstrumentSet::new(vec![acme]).unwrap(),
    }]
}

fn details() -> ContractDetails {
    ContractDetails {
        conid: CONID,
        symbol: "ACME".to_owned(),
        sec_type: "STK".to_owned(),
        long_name: "Acme".to_owned(),
        primary_exchange: "XNYS".to_owned(),
        currency: "USD".to_owned(),
        local_symbol: "ACME".to_owned(),
        trading_class: "ACME".to_owned(),
        min_tick: decimal("0.01"),
        valid_exchanges: vec!["SMART".to_owned()],
        time_zone: "UTC".to_owned(),
        trading_hours: String::new(),
        liquid_hours: String::new(),
    }
}

fn daily(date: &str, close: &str) -> DailyBar {
    DailyBar {
        date: date.parse().unwrap(),
        open: decimal("10.01"),
        high: decimal("10.99"),
        low: decimal("9.98"),
        close: decimal(close),
        volume: decimal("1234.5"),
    }
}

/// Hours that list each of `dates` as closed.
fn hours(closed: &[&str]) -> TradingHours {
    TradingHours {
        conid: CONID,
        time_zone: "UTC".to_owned(),
        sessions: closed
            .iter()
            .map(|date| Session::Closed {
                date: date.parse().unwrap(),
            })
            .collect(),
    }
}

async fn connector() -> FakeDataConnector {
    let connector = FakeDataConnector::start(TOKEN).await.unwrap();
    connector.contract(details()).await;
    connector.hours(hours(&[])).await;
    connector.bar(CONID, daily("2026-03-02", "10.07")).await;
    connector.bar(CONID, daily("2026-03-03", "10.08")).await;
    connector
}

fn stream_key() -> StreamKey {
    StreamKey {
        source: SOURCE,
        instrument: instrument(),
        kind: StreamKind::Bar(BarInterval(1)),
    }
}

fn settings(connector: &FakeDataConnector, dir: &TempDir) -> DataClientSettings {
    let path = dir.path().join("token");
    std::fs::write(&path, TOKEN).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    DataClientSettings {
        endpoint: connector.endpoint().to_owned(),
        auth: Auth {
            token_file: path.to_str().unwrap().to_owned(),
        },
        request_timeout: 500,
        deadline: 3000,
        retry: RetrySettings {
            max_attempts: 2,
            min_backoff: 10,
            max_backoff: 20,
        },
        streams: vec![DataStreamSettings {
            source: SOURCE.get(),
            instrument: instrument(),
            revision: 1,
            bar_interval: 1,
            bar_schedule: 5,
            delay: 0,
            conid: CONID,
            symbol: "ACME".to_owned(),
            exchange: "SMART".to_owned(),
            bars_of: BarsOfSetting::Trades,
            date_offset_minutes: 0,
            history: 0,
        }],
    }
}

fn position(sequence: u64, last_close: Option<Timestamp>) -> Position {
    Position {
        stream: stream_key(),
        generation: 3,
        sequence,
        last_close,
    }
}

fn start(
    settings: &DataClientSettings,
    position: Position,
) -> Result<(DataClient, mpsc::Receiver<DataFault>), StartError> {
    start_at(-100, settings, position)
}

fn start_at(
    from: i64,
    settings: &DataClientSettings,
    position: Position,
) -> Result<(DataClient, mpsc::Receiver<DataFault>), StartError> {
    let (revisions, calendar) = (revisions(), calendar());
    DataClient::start(
        settings,
        DataSources {
            revisions: &revisions,
            calendar: &calendar,
            clock: clock(from),
            positions: &[position],
        },
    )
}

async fn next(client: &mut DataClient) -> External {
    let input = poll_fn(|context| client.poll_input(context));
    tokio::time::timeout(Duration::from_secs(10), input)
        .await
        .unwrap()
}

async fn fault(faults: &mut mpsc::Receiver<DataFault>) -> DataFault {
    tokio::time::timeout(Duration::from_secs(10), faults.recv())
        .await
        .unwrap()
        .unwrap()
}

/// The input expected for bar `index`, with the receive time the client gave `got`.
fn expected(got: &External, index: usize, sequence: u64, close_price: &str) -> External {
    let price = |text| Price::from_decimal(decimal(text)).unwrap();
    let make = |received| {
        let header = Header::new(instrument(), SOURCE, close(index), received);
        let bar = Bar::new(
            header,
            open(index),
            price("10.01"),
            price("10.99"),
            price("9.98"),
            price(close_price),
            Size::from_decimal(decimal("1234.5")).unwrap(),
        );
        let observation = Observation {
            value: Value::Bar(bar, BarInterval(1)),
            revision: 1,
            generation: 3,
            sequence,
        };
        External::new(SOURCE, None, Input::Market(MarketData::Observation(observation))).unwrap()
    };
    let received = received_time(got);
    assert!(received >= close(index), "{received:?}");
    make(received)
}

fn received_time(external: &External) -> Timestamp {
    let Input::Market(MarketData::Observation(observation)) = external.input() else {
        panic!("not an observation");
    };
    observation.value.header().receive_time
}

#[tokio::test]
async fn each_expected_bar_arrives_exactly_and_is_numbered_by_the_client() {
    let connector = connector().await;
    let dir = TempDir::new().unwrap();
    let (mut client, mut faults) = start(&settings(&connector, &dir), position(41, None)).unwrap();
    let first = next(&mut client).await;
    assert_eq!(first, expected(&first, 0, 42, "10.07"));
    let second = next(&mut client).await;
    assert_eq!(second, expected(&second, 1, 43, "10.08"));
    // Every expected bar has been asked for: the stream's task ends, with no fault before that.
    assert_eq!(fault(&mut faults).await, ended());
    assert_eq!(faults.recv().await, None);
}

#[tokio::test]
async fn a_busy_connector_is_waited_for_as_long_as_it_asks() {
    let connector = connector().await;
    for _ in 0..3 {
        connector.script(DataScript::Busy(100)).await;
    }
    let dir = TempDir::new().unwrap();
    let (mut client, mut faults) = start(&settings(&connector, &dir), position(0, None)).unwrap();
    let first = next(&mut client).await;
    // Three waits, more than the two attempts, none of them cut short.
    assert!(received_time(&first) >= close(0).plus(Duration::from_millis(300)));
    assert_eq!(first, expected(&first, 0, 1, "10.07"));
    assert!(faults.try_recv().is_err());
}

#[tokio::test]
async fn a_silent_connector_gives_one_fault_and_the_next_bar_takes_the_next_number() {
    let connector = connector().await;
    connector.script(DataScript::Silent).await;
    connector.script(DataScript::Silent).await;
    let dir = TempDir::new().unwrap();
    let mut settings = settings(&connector, &dir);
    settings.request_timeout = 100;
    let (mut client, mut faults) = start(&settings, position(41, None)).unwrap();
    let second = next(&mut client).await;
    assert_eq!(second, expected(&second, 1, 42, "10.08"));
    let missed = fault(&mut faults).await;
    assert_eq!(
        (missed.close, missed.kind),
        (Some(close(0)), DataFaultKind::Unavailable)
    );
    // The one fault of a bar; then the stream has asked for its last.
    assert_eq!(fault(&mut faults).await, ended());
    assert_eq!(faults.recv().await, None);
}

#[tokio::test]
async fn the_deadline_ends_a_wait_that_would_outlast_it() {
    let connector = connector().await;
    connector.script(DataScript::Busy(60_000)).await;
    let dir = TempDir::new().unwrap();
    let mut settings = settings(&connector, &dir);
    settings.deadline = 200;
    let (mut client, mut faults) = start(&settings, position(0, None)).unwrap();
    let second = next(&mut client).await;
    assert_eq!(second, expected(&second, 1, 1, "10.08"));
    assert_eq!(fault(&mut faults).await.kind, DataFaultKind::Unavailable);
}

#[tokio::test]
async fn an_answer_that_cannot_be_trusted_is_refused_and_not_asked_again() {
    let raw = |status, body: String| DataScript::Raw { status, body };
    let extra = serde_json::to_value([details()]).unwrap();
    let mut extra = extra.as_array().unwrap().clone();
    extra[0]["extra"] = serde_json::json!(1);
    let other = |change: fn(&mut ContractDetails)| {
        let mut details = details();
        change(&mut details);
        raw(200, serde_json::to_string(&[details]).unwrap())
    };
    let cases = [
        (raw(200, "not json".to_owned()), DataFaultKind::BadAnswer),
        (
            raw(200, serde_json::to_string(&extra).unwrap()),
            DataFaultKind::BadAnswer,
        ),
        (raw(200, "x".repeat(100_000)), DataFaultKind::BadAnswer),
        (
            raw(400, r#"{"error":"bad_request","message":"no"}"#.to_owned()),
            DataFaultKind::Refused,
        ),
        (
            other(|d| d.currency = "EUR".to_owned()),
            DataFaultKind::ContractMismatch,
        ),
        (
            other(|d| d.symbol = "OTHER".to_owned()),
            DataFaultKind::ContractMismatch,
        ),
        (
            other(|d| d.min_tick = decimal("0.05")),
            DataFaultKind::ContractMismatch,
        ),
    ];
    for (script, kind) in cases {
        let connector = connector().await;
        connector.script(script.clone()).await;
        let dir = TempDir::new().unwrap();
        let (mut client, mut faults) = start(&settings(&connector, &dir), position(0, None)).unwrap();
        assert_eq!(fault(&mut faults).await.kind, kind, "{script:?}");
        let second = next(&mut client).await;
        assert_eq!(second, expected(&second, 1, 1, "10.08"));
        // One call for the refused bar, three for the next one.
        assert_eq!(connector.requests().await.len(), 4, "{script:?}");
    }
}

#[tokio::test]
async fn a_date_the_connector_says_is_closed_is_a_fault_and_its_bar_is_not_asked() {
    let connector = connector().await;
    connector.hours(hours(&["2026-03-02"])).await;
    let dir = TempDir::new().unwrap();
    let (mut client, mut faults) = start(&settings(&connector, &dir), position(0, None)).unwrap();
    assert_eq!(fault(&mut faults).await.kind, DataFaultKind::HoursMismatch);
    let second = next(&mut client).await;
    assert_eq!(second, expected(&second, 1, 1, "10.08"));
    let asked: Vec<String> = connector
        .requests()
        .await
        .into_iter()
        .map(|(path, _)| path)
        .collect();
    assert_eq!(
        asked,
        [
            "/v1/contract-details",
            "/v1/trading-hours",
            "/v1/contract-details",
            "/v1/trading-hours",
            "/v1/daily-bars",
        ]
    );
}

#[tokio::test]
async fn a_bar_the_connector_does_not_have_is_never_made_up() {
    let connector = FakeDataConnector::start(TOKEN).await.unwrap();
    connector.contract(details()).await;
    connector.hours(hours(&[])).await;
    connector.bar(CONID, daily("2026-03-03", "10.08")).await;
    let dir = TempDir::new().unwrap();
    let (mut client, mut faults) = start(&settings(&connector, &dir), position(0, None)).unwrap();
    assert_eq!(fault(&mut faults).await.kind, DataFaultKind::NoBar);
    let second = next(&mut client).await;
    assert_eq!(second, expected(&second, 1, 1, "10.08"));
}

#[tokio::test]
async fn a_restart_resumes_the_schedule_after_the_last_bar_the_node_took() {
    let connector = connector().await;
    let dir = TempDir::new().unwrap();
    let (mut client, _faults) = start(&settings(&connector, &dir), position(42, Some(close(0)))).unwrap();
    let second = next(&mut client).await;
    assert_eq!(second, expected(&second, 1, 43, "10.08"));
    let asked = connector.requests().await;
    assert!(
        asked.iter().all(|(_, body)| !body.contains("2026-03-02")),
        "{asked:?}"
    );
}

#[tokio::test]
async fn a_bar_still_within_its_delay_at_the_start_is_asked_for() {
    let connector = connector().await;
    let dir = TempDir::new().unwrap();
    let mut settings = settings(&connector, &dir);
    settings.streams[0].delay = 200;
    // The first bar closed 30 ms ago and is due in 170 ms.
    let (mut client, _faults) = start_at(-20, &settings, position(0, None)).unwrap();
    let first = next(&mut client).await;
    assert_eq!(first, expected(&first, 0, 1, "10.07"));
    assert!(received_time(&first) >= close(0).plus(Duration::from_millis(200)));
    // With the delay over, it is left out.
    settings.streams[0].delay = 10;
    let (mut client, _faults) = start_at(-20, &settings, position(0, None)).unwrap();
    let second = next(&mut client).await;
    assert_eq!(second, expected(&second, 1, 1, "10.08"));
}

#[tokio::test]
async fn start_is_refused_for_each_bad_setting() {
    let connector = connector().await;
    let dir = TempDir::new().unwrap();
    let good = settings(&connector, &dir);
    let with = |change: fn(&mut DataClientSettings)| {
        let mut settings = good.clone();
        change(&mut settings);
        settings
    };
    let cases = [
        (
            with(|s| s.endpoint = "http://connector.example.com".to_owned()),
            StartError::PlaintextNotLoopback,
        ),
        (with(|s| s.request_timeout = 0), StartError::ZeroTimeout),
        (with(|s| s.deadline = 0), StartError::ZeroTimeout),
        (with(|s| s.retry.max_attempts = 0), StartError::BadRetry),
        (with(|s| s.retry.min_backoff = 30), StartError::BadRetry),
        (with(|s| s.streams.clear()), StartError::NoStreams),
        (
            with(|s| s.streams.push(s.streams[0].clone())),
            StartError::DuplicateStream(1),
        ),
        (
            with(|s| s.streams[0].revision = 2),
            StartError::UnknownDefinition(0),
        ),
        (
            with(|s| s.streams[0].bar_schedule = 6),
            StartError::UnknownSchedule(0),
        ),
        // A day earlier by the offset, both bars are of one date.
        (
            with(|s| s.streams[0].date_offset_minutes = 720),
            StartError::NotDaily(0),
        ),
        (with(|s| s.streams[0].source = 8), StartError::NoPosition(0)),
    ];
    for (settings, expected) in cases {
        assert_eq!(start(&settings, position(0, None)).unwrap_err(), expected);
    }
}

fn ended() -> DataFault {
    DataFault {
        source: SOURCE,
        instrument: instrument(),
        close: None,
        kind: DataFaultKind::TaskEnded,
    }
}

#[test]
fn a_stream_task_dropped_with_its_runtime_is_one_fault_and_a_dropped_client_none() {
    for keep_client in [true, false] {
        let dir = TempDir::new().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (client, mut faults) = runtime.block_on(async {
            let connector = connector().await;
            let (client, faults) = start(&settings(&connector, &dir), position(0, None)).unwrap();
            (keep_client.then_some(client), faults)
        });
        drop(runtime);
        assert_eq!(faults.try_recv().ok(), client.is_some().then(ended));
        assert!(faults.try_recv().is_err());
    }
}

/// [`Shifted`] until told to panic.
struct Failing {
    shifted: Arc<Shifted>,
    fail: AtomicBool,
}

impl Clock for Failing {
    fn now(&self) -> Timestamp {
        assert!(!self.fail.load(Ordering::SeqCst), "made up");
        self.shifted.now()
    }
}

#[tokio::test]
async fn a_stream_task_that_panics_after_a_bar_is_one_fault() {
    let connector = connector().await;
    let dir = TempDir::new().unwrap();
    let clock = Arc::new(Failing {
        shifted: clock(-100),
        fail: AtomicBool::new(false),
    });
    let (revisions, calendar) = (revisions(), calendar());
    let (mut client, mut faults) = DataClient::start(
        &settings(&connector, &dir),
        DataSources {
            revisions: &revisions,
            calendar: &calendar,
            clock: clock.clone(),
            positions: &[position(0, None)],
        },
    )
    .unwrap();
    next(&mut client).await;
    clock.fail.store(true, Ordering::SeqCst);
    assert_eq!(fault(&mut faults).await, ended());
    // The channel closes with the task: nothing more is reported.
    assert_eq!(faults.recv().await, None);
}

// A catch-up: the bars a stream lacks, fetched at its start and after a missed bar.

/// A clock that shows one time.
struct Fixed(Timestamp);

impl Clock for Fixed {
    fn now(&self) -> Timestamp {
        self.0
    }
}

fn at(text: &str) -> Timestamp {
    let at: jiff::Timestamp = text.parse().unwrap();
    Timestamp::from_unix_nanos(i64::try_from(at.as_nanosecond()).unwrap())
}

/// One bar a day from 2026-02-23 to 2026-03-03, skipping 28 February, each open from 14:30 to
/// 21:00 UTC, so that the connector's date of a bar is the date of its close.
const DAYS: [&str; 8] = [
    "2026-02-23",
    "2026-02-24",
    "2026-02-25",
    "2026-02-26",
    "2026-02-27",
    "2026-03-01",
    "2026-03-02",
    "2026-03-03",
];

fn day_open(date: &str) -> Timestamp {
    at(&format!("{date}T14:30:00Z"))
}

fn day_close(date: &str) -> Timestamp {
    at(&format!("{date}T21:00:00Z"))
}

fn daily_calendar() -> Calendar {
    calendar_of(&DAYS)
}

/// A bar on each of `dates`, which ascend.
fn calendar_of(dates: &[&str]) -> Calendar {
    let coverage = Interval {
        start: day_open(dates.first().unwrap()),
        end: day_close(dates.last().unwrap()),
    };
    let session = SessionId::new(1);
    Calendar::new(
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
        id: BarScheduleId::new(5),
        session,
        intervals: dates
            .iter()
            .map(|date| Interval {
                start: day_open(date),
                end: day_close(date),
            })
            .collect(),
    }])
    .unwrap()
}

/// The close the connector gives `date`.
fn close_of(date: &str) -> String {
    format!("10.{}", date.get(8..).unwrap())
}

async fn daily_connector(dates: &[&str]) -> FakeDataConnector {
    let connector = FakeDataConnector::start(TOKEN).await.unwrap();
    connector.contract(details()).await;
    connector.hours(hours(&[])).await;
    for date in dates {
        connector.bar(CONID, daily(date, &close_of(date))).await;
    }
    connector
}

/// The input the client sends for the bar of `date`.
fn record(date: &str, received: Timestamp, generation: u32, sequence: u64, recovery: bool) -> External {
    let price = |text| Price::from_decimal(decimal(text)).unwrap();
    let header = Header::new(instrument(), SOURCE, day_close(date), received);
    let bar = Bar::new(
        header,
        day_open(date),
        price("10.01"),
        price("10.99"),
        price("9.98"),
        price(&close_of(date)),
        Size::from_decimal(decimal("1234.5")).unwrap(),
    );
    let observation = Observation {
        value: Value::Bar(bar, BarInterval(1)),
        revision: 1,
        generation,
        sequence,
    };
    let market = if recovery {
        MarketData::Recovery(observation)
    } else {
        MarketData::Observation(observation)
    };
    External::new(SOURCE, None, Input::Market(market)).unwrap()
}

fn start_daily(
    now: &str,
    settings: &DataClientSettings,
    position: Position,
) -> (DataClient, mpsc::Receiver<DataFault>) {
    start_daily_with(Arc::new(Fixed(at(now))), settings, position)
}

fn start_daily_with(
    clock: Arc<dyn Clock + Send + Sync>,
    settings: &DataClientSettings,
    position: Position,
) -> (DataClient, mpsc::Receiver<DataFault>) {
    let (revisions, calendar) = (revisions(), daily_calendar());
    DataClient::start(
        settings,
        DataSources {
            revisions: &revisions,
            calendar: &calendar,
            clock,
            positions: &[position],
        },
    )
    .unwrap()
}

/// A clock that shows `start` to the first reader, which is the client's start, and `later` to
/// every reader after, so that each bar after the start is due at once and nothing waits.
struct Jump {
    start: Timestamp,
    later: Timestamp,
    reads: AtomicBool,
}

fn jump(start: &str, later: &str) -> Arc<Jump> {
    Arc::new(Jump {
        start: at(start),
        later: at(later),
        reads: AtomicBool::new(false),
    })
}

impl Clock for Jump {
    fn now(&self) -> Timestamp {
        if self.reads.swap(true, Ordering::SeqCst) {
            self.later
        } else {
            self.start
        }
    }
}

fn history(settings: &mut DataClientSettings, history: u16) {
    settings.streams.first_mut().unwrap().history = history;
}

#[tokio::test]
async fn a_stream_with_history_starts_with_observations_and_one_recovery_from_one_request() {
    let dates = &DAYS[..7];
    let connector = daily_connector(dates).await;
    let dir = TempDir::new().unwrap();
    let mut settings = settings(&connector, &dir);
    history(&mut settings, 5);
    let now = "2026-03-02T22:00:00Z";
    let (mut client, mut faults) = start_daily(now, &settings, position(41, None));

    // The five bars before the next one: four observations, then the recovery of the next
    // generation, numbered after the node's last.
    for (offset, date) in dates.iter().skip(2).enumerate() {
        let got = next(&mut client).await;
        let last = offset == 4;
        let sequence = 42 + u64::try_from(offset).unwrap();
        let generation = if last { 4 } else { 3 };
        assert_eq!(got, record(date, at(now), generation, sequence, last), "{date}");
    }
    let asked = connector.requests().await;
    let ranges: Vec<&String> = asked
        .iter()
        .filter(|(path, _)| path == "/v1/daily-bars")
        .map(|(_, body)| body)
        .collect();
    assert_eq!(ranges.len(), 1, "{asked:?}");
    assert!(ranges[0].contains("2026-02-25") && ranges[0].contains("2026-03-02"));
    assert!(faults.try_recv().is_err());

    // The bar after them is asked for when it is due, and it is not yet.
    let more = tokio::time::timeout(Duration::from_millis(200), next(&mut client)).await;
    assert!(more.is_err());
}

#[tokio::test]
async fn a_restart_in_the_middle_of_a_catch_up_sends_nothing_twice() {
    let dates = &DAYS[..7];
    let connector = daily_connector(dates).await;
    let dir = TempDir::new().unwrap();
    let mut settings = settings(&connector, &dir);
    history(&mut settings, 5);
    let now = "2026-03-02T22:00:00Z";
    // The node took the first two of the five.
    let taken = Position {
        generation: 3,
        sequence: 43,
        last_close: Some(day_close("2026-02-26")),
        ..position(0, None)
    };
    let (mut client, _faults) = start_daily(now, &settings, taken);
    assert_eq!(
        next(&mut client).await,
        record("2026-02-27", at(now), 3, 44, false)
    );
    assert_eq!(
        next(&mut client).await,
        record("2026-03-01", at(now), 3, 45, false)
    );
    assert_eq!(
        next(&mut client).await,
        record("2026-03-02", at(now), 4, 46, true)
    );
}

#[tokio::test]
async fn a_catch_up_with_a_date_missing_or_closed_sends_nothing_and_is_one_fault() {
    let now = "2026-03-02T22:00:00Z";
    let newest = Some(day_close("2026-03-02"));
    // The answer lacks the middle date, then the hours list a date as closed.
    for (lacking, closed, kind) in [
        ("2026-02-27", None, DataFaultKind::NoBar),
        ("", Some("2026-02-26"), DataFaultKind::HoursMismatch),
    ] {
        let dates: Vec<&str> = DAYS[..7]
            .iter()
            .copied()
            .filter(|date| *date != lacking)
            .collect();
        let connector = daily_connector(&dates).await;
        if let Some(date) = closed {
            connector.hours(hours(&[date])).await;
        }
        let dir = TempDir::new().unwrap();
        let mut settings = settings(&connector, &dir);
        history(&mut settings, 5);
        let (mut client, mut faults) = start_daily(now, &settings, position(41, None));
        let reported = fault(&mut faults).await;
        assert_eq!((reported.close, reported.kind), (newest, kind));
        let sent = tokio::time::timeout(Duration::from_millis(300), next(&mut client)).await;
        assert!(sent.is_err(), "{kind:?}");
        assert!(faults.try_recv().is_err());
    }
}

#[tokio::test]
async fn a_catch_up_whose_bar_the_node_cannot_represent_sends_nothing() {
    let dates = &DAYS[..7];
    let connector = daily_connector(&dates[..6]).await;
    // A volume below zero is not a size.
    let mut bad = daily(dates[6], "10.02");
    bad.volume = decimal("-1");
    connector.bar(CONID, bad).await;
    let dir = TempDir::new().unwrap();
    let mut settings = settings(&connector, &dir);
    history(&mut settings, 5);
    let (mut client, mut faults) = start_daily("2026-03-02T22:00:00Z", &settings, position(41, None));
    assert_eq!(fault(&mut faults).await.kind, DataFaultKind::BadRecord);
    let sent = tokio::time::timeout(Duration::from_millis(300), next(&mut client)).await;
    assert!(sent.is_err());
}

#[tokio::test]
async fn a_failed_live_bar_is_repaired_before_the_next_one_as_a_recovery() {
    let connector = connector().await;
    connector.script(DataScript::Silent).await;
    connector.script(DataScript::Silent).await;
    let dir = TempDir::new().unwrap();
    let mut settings = settings(&connector, &dir);
    settings.request_timeout = 100;
    history(&mut settings, 3);
    let (mut client, mut faults) = start(&settings, position(41, None)).unwrap();

    // The first bar failed; before the second, it comes back as the baseline of the next
    // generation, and the second follows in it.
    let first = next(&mut client).await;
    let second = next(&mut client).await;
    let missed = fault(&mut faults).await;
    assert_eq!(
        (missed.close, missed.kind),
        (Some(close(0)), DataFaultKind::Unavailable)
    );
    let Input::Market(MarketData::Recovery(baseline)) = first.input() else {
        panic!("not a recovery: {first:?}");
    };
    assert_eq!((baseline.generation, baseline.sequence), (4, 42));
    assert_eq!(baseline.value.header().event_time, close(0));
    let Input::Market(MarketData::Observation(later)) = second.input() else {
        panic!("not an observation: {second:?}");
    };
    assert_eq!((later.generation, later.sequence), (4, 43));
    assert_eq!(later.value.header().event_time, close(1));
}

#[tokio::test]
async fn a_catch_up_that_fails_again_holds_the_next_bar_back() {
    let connector = connector().await;
    // Two attempts each: the first bar's read, then the catch-up before the second bar.
    for _ in 0..4 {
        connector.script(DataScript::Silent).await;
    }
    let dir = TempDir::new().unwrap();
    let mut settings = settings(&connector, &dir);
    settings.request_timeout = 100;
    history(&mut settings, 3);
    let (mut client, mut faults) = start(&settings, position(41, None)).unwrap();
    for _ in 0..2 {
        let missed = fault(&mut faults).await;
        assert_eq!(
            (missed.close, missed.kind),
            (Some(close(0)), DataFaultKind::Unavailable)
        );
    }
    // The second bar is not sent past the gap; the stream has no further bar to try before.
    assert_eq!(fault(&mut faults).await, ended());
    let sent = tokio::time::timeout(Duration::from_millis(200), next(&mut client)).await;
    assert!(sent.is_err());
}

#[tokio::test]
async fn a_history_above_the_bound_is_refused() {
    let connector = connector().await;
    let dir = TempDir::new().unwrap();
    let mut settings = settings(&connector, &dir);
    history(&mut settings, 500);
    assert!(start(&settings, position(0, None)).is_ok());
    history(&mut settings, 501);
    assert_eq!(
        start(&settings, position(0, None)).unwrap_err(),
        StartError::HistoryTooLong(0)
    );
}

#[tokio::test]
async fn a_date_the_connector_never_answers_holds_back_every_bar_until_it_leaves_the_range() {
    // Every day but 26 February is answered.
    let dates: Vec<&str> = DAYS
        .iter()
        .copied()
        .filter(|date| *date != "2026-02-26")
        .collect();
    let connector = daily_connector(&dates).await;
    let dir = TempDir::new().unwrap();
    let mut settings = settings(&connector, &dir);
    history(&mut settings, 2);
    let later = "2026-03-04T00:00:00Z";
    // The client starts after 25 February closed, so 26 February is its first live bar.
    let clock = jump("2026-02-25T22:00:00Z", later);
    let (mut client, mut faults) = start_daily_with(clock, &settings, position(41, None));

    // The start's catch-up sends 24 and 25 February. The first live bar, 26 February, is then
    // missed; 27 February is held back because the repair of 26 February fails, and so is
    // 1 March, whose repair asks for both and still lacks 26 February.
    let received = at(later);
    assert_eq!(
        next(&mut client).await,
        record("2026-02-24", received, 3, 42, false)
    );
    assert_eq!(
        next(&mut client).await,
        record("2026-02-25", received, 4, 43, true)
    );
    for close in ["2026-02-26", "2026-02-26", "2026-02-27"] {
        let missed = fault(&mut faults).await;
        assert_eq!(
            (missed.close, missed.kind),
            (Some(day_close(close)), DataFaultKind::NoBar)
        );
    }
    // 26 February has left the two newest expected bars before 2 March: the catch-up repairs the
    // stream past it, and the bars after it follow in the new generation.
    assert_eq!(
        next(&mut client).await,
        record("2026-02-27", received, 4, 44, false)
    );
    assert_eq!(
        next(&mut client).await,
        record("2026-03-01", received, 5, 45, true)
    );
    assert_eq!(
        next(&mut client).await,
        record("2026-03-02", received, 5, 46, false)
    );
    assert_eq!(
        next(&mut client).await,
        record("2026-03-03", received, 5, 47, false)
    );
    assert_eq!(fault(&mut faults).await, ended());
}

#[tokio::test]
async fn a_catch_up_that_fails_at_the_start_is_tried_again_before_the_next_bar() {
    let dates = &DAYS[..3];
    let connector = daily_connector(dates).await;
    // Two attempts: the start's catch-up is not answered.
    connector.script(DataScript::Silent).await;
    connector.script(DataScript::Silent).await;
    let dir = TempDir::new().unwrap();
    let mut settings = settings(&connector, &dir);
    settings.request_timeout = 100;
    history(&mut settings, 3);
    let clock = jump("2026-02-24T22:00:00Z", "2026-02-25T22:00:00Z");
    let (mut client, mut faults) = start_daily_with(clock, &settings, position(41, None));

    let missed = fault(&mut faults).await;
    assert_eq!(
        (missed.close, missed.kind),
        (Some(day_close("2026-02-24")), DataFaultKind::Unavailable)
    );
    // Before 25 February the owed bars come as observations and a recovery, and 25 February is
    // then asked for on its own, in the new generation.
    let received = at("2026-02-25T22:00:00Z");
    assert_eq!(
        next(&mut client).await,
        record("2026-02-23", received, 3, 42, false)
    );
    assert_eq!(
        next(&mut client).await,
        record("2026-02-24", received, 4, 43, true)
    );
    assert_eq!(
        next(&mut client).await,
        record("2026-02-25", received, 4, 44, false)
    );
}

#[tokio::test]
async fn a_restart_after_the_recovery_was_sent_sends_and_asks_for_nothing() {
    let dates = &DAYS[..7];
    let connector = daily_connector(dates).await;
    let dir = TempDir::new().unwrap();
    let mut settings = settings(&connector, &dir);
    history(&mut settings, 5);
    // The node took all five, the recovery last.
    let taken = Position {
        generation: 4,
        sequence: 46,
        last_close: Some(day_close("2026-03-02")),
        ..position(0, None)
    };
    let (mut client, mut faults) = start_daily("2026-03-02T22:00:00Z", &settings, taken);
    let sent = tokio::time::timeout(Duration::from_millis(300), next(&mut client)).await;
    assert!(sent.is_err());
    assert!(faults.try_recv().is_err());
    assert_eq!(connector.requests().await, []);
}

/// Answers the next three reads, of the contract, the hours and the bars, as a connector that
/// holds all of `DAYS` but sends `bars` for the range.
async fn answer_bars(connector: &FakeDataConnector, bars: Vec<DailyBar>) {
    let raw = |body: String| DataScript::Raw { status: 200, body };
    connector
        .script(raw(serde_json::to_string(&[details()]).unwrap()))
        .await;
    connector
        .script(raw(serde_json::to_string(&hours(&[])).unwrap()))
        .await;
    let answer = connector_wire::data::DailyBars { conid: CONID, bars };
    connector
        .script(raw(serde_json::to_string(&answer).unwrap()))
        .await;
}

#[tokio::test]
async fn a_catch_up_answer_out_of_order_twice_or_out_of_range_sends_nothing() {
    let now = "2026-03-02T22:00:00Z";
    // The five owed days, 25 February to 2 March, as the connector would send them.
    let owed: Vec<DailyBar> = DAYS[2..7]
        .iter()
        .map(|date| daily(date, &close_of(date)))
        .collect();
    let mut swapped = owed.clone();
    swapped.swap(1, 2);
    let mut twice = owed.clone();
    twice.insert(2, owed[1].clone());
    let mut outside = owed.clone();
    outside.push(daily("2026-03-05", "10.05"));
    for (answer, what) in [
        (swapped, "out of order"),
        (twice, "a date twice"),
        (outside, "a bar out of the range"),
    ] {
        let connector = daily_connector(&[]).await;
        answer_bars(&connector, answer).await;
        let dir = TempDir::new().unwrap();
        let mut settings = settings(&connector, &dir);
        history(&mut settings, 5);
        let (mut client, mut faults) = start_daily(now, &settings, position(41, None));
        let reported = fault(&mut faults).await;
        assert_eq!(
            (reported.close, reported.kind),
            (Some(day_close("2026-03-02")), DataFaultKind::BadAnswer),
            "{what}"
        );
        let sent = tokio::time::timeout(Duration::from_millis(300), next(&mut client)).await;
        assert!(sent.is_err(), "{what}");
    }
}

#[tokio::test]
async fn a_bar_in_the_range_that_was_not_asked_for_is_left_out() {
    // The connector has a bar on a day the calendar does not expect, inside the range.
    let mut dates = DAYS[..7].to_vec();
    dates.insert(5, "2026-02-28");
    let connector = daily_connector(&dates).await;
    let dir = TempDir::new().unwrap();
    let mut settings = settings(&connector, &dir);
    history(&mut settings, 5);
    let now = "2026-03-02T22:00:00Z";
    let (mut client, mut faults) = start_daily(now, &settings, position(41, None));
    for (offset, date) in DAYS[2..7].iter().enumerate() {
        let last = offset == 4;
        let sequence = 42 + u64::try_from(offset).unwrap();
        let generation = if last { 4 } else { 3 };
        assert_eq!(
            next(&mut client).await,
            record(date, at(now), generation, sequence, last)
        );
    }
    assert!(faults.try_recv().is_err());
}

/// `count` days in a row from the first of January 2024.
fn many_days(count: usize) -> Vec<String> {
    let first: jiff::civil::Date = "2024-01-01".parse().unwrap();
    std::iter::successors(Some(first), |date| date.tomorrow().ok())
        .take(count)
        .map(|date| date.to_string())
        .collect()
}

/// A client whose stream owes the `history` bars before the last of `dates`, which is not due.
fn start_long(dates: &[&str], settings: &DataClientSettings) -> (DataClient, mpsc::Receiver<DataFault>) {
    let now = day_open(dates.last().unwrap());
    let (revisions, calendar) = (revisions(), calendar_of(dates));
    DataClient::start(
        settings,
        DataSources {
            revisions: &revisions,
            calendar: &calendar,
            clock: Arc::new(Fixed(now)),
            positions: &[position(41, None)],
        },
    )
    .unwrap()
}

#[tokio::test]
#[allow(clippy::arithmetic_side_effects, reason = "small made-up counts and times")]
async fn a_long_history_is_asked_for_in_bounded_ranges_and_sent_as_one_catch_up() {
    let days = many_days(505);
    let days: Vec<&str> = days.iter().map(String::as_str).collect();
    let owed_before = days.len() - 1;
    for (length, requests) in [(100_u16, 1), (101, 2), (500, 5)] {
        let connector = daily_connector(&days).await;
        let dir = TempDir::new().unwrap();
        let mut settings = settings(&connector, &dir);
        history(&mut settings, length);
        let (mut client, mut faults) = start_long(&days, &settings);

        let owed = &days[owed_before - usize::from(length)..owed_before];
        let received = day_open(days.last().unwrap());
        for (offset, date) in owed.iter().enumerate() {
            let last = offset + 1 == owed.len();
            let sequence = 42 + u64::try_from(offset).unwrap();
            let generation = if last { 4 } else { 3 };
            assert_eq!(
                next(&mut client).await,
                record(date, received, generation, sequence, last),
                "{length}: {date}"
            );
        }
        assert!(faults.try_recv().is_err());

        let ranges: Vec<DailyBarsRequest> = connector
            .requests()
            .await
            .iter()
            .filter(|(path, _)| path == "/v1/daily-bars")
            .map(|(_, body)| serde_json::from_str(body).unwrap())
            .collect();
        assert_eq!(ranges.len(), requests, "{length}");
        let asked: Vec<(String, String)> = ranges
            .iter()
            .map(|range| (range.from.to_string(), range.to.to_string()))
            .collect();
        let expected: Vec<(String, String)> = owed
            .chunks(100)
            .map(|range| (range[0].to_owned(), range[range.len() - 1].to_owned()))
            .collect();
        assert_eq!(asked, expected, "{length}");
    }
}

#[tokio::test]
async fn a_broken_second_range_sends_nothing_of_the_first() {
    let days = many_days(102);
    let days: Vec<&str> = days.iter().map(String::as_str).collect();
    let raw = |body: String| DataScript::Raw { status: 200, body };
    let first: Vec<DailyBar> = days[..100]
        .iter()
        .map(|date| daily(date, &close_of(date)))
        .collect();
    for (second, expected) in [
        // The second range's one date is missing from the connector.
        (None, DataFaultKind::NoBar),
        (Some(raw("{".to_owned())), DataFaultKind::BadAnswer),
        // The one deadline runs out while the second range is waited for.
        (Some(DataScript::Silent), DataFaultKind::Unavailable),
    ] {
        let connector = daily_connector(&days[..100]).await;
        if let Some(second) = second {
            answer_bars(&connector, first.clone()).await;
            connector.script(second).await;
        }
        let dir = TempDir::new().unwrap();
        let mut settings = settings(&connector, &dir);
        history(&mut settings, 101);
        settings.deadline = 2_000;
        settings.request_timeout = 10_000;
        let (mut client, mut faults) = start_long(&days, &settings);
        let reported = fault(&mut faults).await;
        assert_eq!(
            (reported.close, reported.kind),
            (Some(day_close(days[100])), expected)
        );
        let sent = tokio::time::timeout(Duration::from_millis(300), next(&mut client)).await;
        assert!(sent.is_err(), "{expected:?}");
    }
}

#[tokio::test]
async fn one_deadline_bounds_all_the_ranges_together() {
    let days = many_days(102);
    let days: Vec<&str> = days.iter().map(String::as_str).collect();
    let first: Vec<DailyBar> = days[..100]
        .iter()
        .map(|date| daily(date, &close_of(date)))
        .collect();
    let connector = daily_connector(&days).await;
    // Two waits, one before the first range and one before the second. Each fits in the
    // deadline alone, but not beside the other.
    connector.script(DataScript::Busy(1_200)).await;
    answer_bars(&connector, first).await;
    connector.script(DataScript::Busy(1_200)).await;
    let dir = TempDir::new().unwrap();
    let mut settings = settings(&connector, &dir);
    history(&mut settings, 101);
    settings.deadline = 2_000;
    let (mut client, mut faults) = start_long(&days, &settings);
    assert_eq!(fault(&mut faults).await.kind, DataFaultKind::Unavailable);
    let sent = tokio::time::timeout(Duration::from_millis(300), next(&mut client)).await;
    assert!(sent.is_err());
}
