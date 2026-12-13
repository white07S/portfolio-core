//! The node's source of bars over the connector's data interface.
//!
//! Each configured stream runs as one task: it waits for the next expected bar of its calendar
//! schedule to close, asks the connector, and hands the node one observation. What it cannot
//! get it reports as one fault and leaves out; the node's expected-bar schedule notices the
//! absence. A stream with a `history` tries again for what it lacks before its next bar.

use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use clock::{Clock, Timestamp};
use data_engine::{BarInterval, Observation, Revision, StreamKey, StreamKind, Value};
use ids::InstrumentId;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use market_data::{Bar, Header, SourceTag};
use money::{Price, Size};
use node::{Input, MarketData};
use node_runtime::{Arrivals, External};
use timers::{BarScheduleId, Calendar, Interval};
use tokio::runtime::Handle;
use tokio::sync::mpsc::{self, OwnedPermit};
use tokio::task::JoinSet;

use crate::http::{LinkError, checked_endpoint, client, read_token};
use crate::settings::{DataClientSettings, DataStreamSettings, MAX_HISTORY};

mod read;

use read::{Expected, Link};

/// The longest sleep before the clock is read again.
const MAX_SLEEP: Duration = Duration::from_secs(60);

/// What the client is built from besides its settings.
pub struct DataSources<'a> {
    /// The preloaded instrument definitions.
    pub revisions: &'a [Revision],
    /// The calendar that holds the expected bars of every stream.
    pub calendar: &'a Calendar,
    /// Stamps each bar's receive time and says when a bar has closed. It must agree with the
    /// runner's clock: the data engine refuses a bar received after the turn's time.
    pub clock: Arc<dyn Clock + Send + Sync>,
    /// Where the node stands in each configured stream.
    pub positions: &'a [Position],
}

/// Where the node stands in one stream, from its data state. The client numbers its
/// observations from here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    pub stream: StreamKey,
    pub generation: u32,
    /// The last sequence number the node took.
    pub sequence: u64,
    /// The close of the last bar the node took, if any.
    pub last_close: Option<Timestamp>,
}

/// A bar that was asked for and will not be delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataFault {
    pub source: SourceTag,
    pub instrument: InstrumentId,
    /// The close of the expected bar; `None` for [`DataFaultKind::TaskEnded`].
    pub close: Option<Timestamp>,
    pub kind: DataFaultKind,
}

/// Why a bar will not be delivered. Nothing carries a body, a token or the endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DataFaultKind {
    #[error("the connector did not answer within the attempts or the deadline")]
    Unavailable,
    #[error("the connector refused the request")]
    Refused,
    #[error("the connector's answer was malformed, too long or about something else")]
    BadAnswer,
    #[error("the connector's contract differs from the loaded instrument")]
    ContractMismatch,
    #[error("the connector's trading hours say the contract is closed on the bar's date")]
    HoursMismatch,
    #[error("the connector had no bar for the date")]
    NoBar,
    #[error("the bar holds a value the node cannot represent")]
    BadRecord,
    #[error("the task that reads the stream ended; no further bar of it will be asked for")]
    TaskEnded,
}

/// Why the client could not start.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StartError {
    #[error("data_client.endpoint is not a plain http or https URL")]
    BadEndpoint,
    #[error("data_client.endpoint must use https unless it names a loopback address")]
    PlaintextNotLoopback,
    #[error("data_client.auth.token_file is unreadable, readable by others, empty or not a valid token")]
    BadToken,
    #[error("the HTTP client could not be built")]
    Client,
    #[error("data_client.request_timeout and data_client.deadline must be above zero")]
    ZeroTimeout,
    #[error("data_client.retry needs an attempt and 0 < min_backoff <= max_backoff")]
    BadRetry,
    #[error("data_client.streams must not be empty")]
    NoStreams,
    #[error("data_client.streams[{0}]: the same source, instrument and interval is configured twice")]
    DuplicateStream(usize),
    #[error("data_client.streams[{0}]: the revision does not define the instrument")]
    UnknownDefinition(usize),
    #[error("data_client.streams[{0}]: the calendar has no such bar schedule")]
    UnknownSchedule(usize),
    #[error(
        "data_client.streams[{0}]: two bars of the schedule fall on one date; only daily bars can be asked for"
    )]
    NotDaily(usize),
    #[error("data_client.streams[{0}]: history is above the most that may be asked for")]
    HistoryTooLong(usize),
    #[error("data_client.streams[{0}]: no position is given for the stream")]
    NoPosition(usize),
    #[error("the client must be started inside a Tokio runtime")]
    NoRuntime,
}

impl From<LinkError> for StartError {
    fn from(error: LinkError) -> Self {
        match error {
            LinkError::BadEndpoint => Self::BadEndpoint,
            LinkError::PlaintextNotLoopback => Self::PlaintextNotLoopback,
            LinkError::BadToken => Self::BadToken,
            LinkError::Client => Self::Client,
        }
    }
}

/// An [`Arrivals`] source of daily bars, asked from a connector when the calendar expects them.
///
/// The connector numbers nothing, so the streams are `IngressCounter`: the client numbers each
/// observation before it queues it. A bar it cannot get takes no number; it is reported as one
/// [`DataFault`], and a stream without a `history` does not ask for it again. A bar whose time to
/// be asked, its close plus the delay, passed before the client started is not asked for on its
/// own. A stream with a `history` asks, when it starts and again before the next expected bar
/// after a bar could not be delivered, for the expected bars it lacks, in requests of at most 100
/// of them under one deadline: all but the newest as ordinary observations, the newest as a recovery that starts the next generation,
/// which clears the stream's lasting defects. Nothing of it is sent unless every date is answered
/// and every bar passes the checks of a live bar, and a date that is never answered holds back
/// every later bar until it has left the `history` newest expected bars (see the README). A
/// repair runs at the next bar's time to be asked, so it can delay that bar by up to one
/// deadline. If the node refuses the recovery the client is one generation ahead of the node and
/// every later bar is out of order until the client starts again. A stream's task that ends, because it has
/// asked for every expected bar, by a panic or with its runtime, is reported as
/// [`DataFaultKind::TaskEnded`] and not started again. Dropping the client stops the reads and is
/// not reported.
#[derive(Debug)]
pub struct DataClient {
    inputs: mpsc::Receiver<External>,
    _streams: JoinSet<()>,
}

impl DataClient {
    /// Checks the settings, reads the token and starts one task per stream. The connector is
    /// not called until a bar is due, except by a stream with a `history`, which asks for the bars
    /// it lacks at once.
    ///
    /// The receiver yields the faults. Take them: a stream with a fault to report waits while
    /// the channel is full. Dropping the receiver discards them.
    pub fn start(
        settings: &DataClientSettings,
        sources: DataSources<'_>,
    ) -> Result<(Self, mpsc::Receiver<DataFault>), StartError> {
        let runtime = Handle::try_current().map_err(|_| StartError::NoRuntime)?;
        let retry = settings.retry;
        if settings.request_timeout == 0 || settings.deadline == 0 {
            return Err(StartError::ZeroTimeout);
        }
        if !retry.is_valid() {
            return Err(StartError::BadRetry);
        }
        if settings.streams.is_empty() {
            return Err(StartError::NoStreams);
        }
        let endpoint = checked_endpoint(&settings.endpoint)?;
        let link = Arc::new(Link::new(
            client(Duration::from_millis(settings.request_timeout))?,
            &endpoint,
            read_token(&settings.auth.token_file)?,
            retry,
        )?);
        let started = sources.clock.now();
        let mut streams: Vec<Stream> = Vec::new();
        for (index, setting) in settings.streams.iter().enumerate() {
            let stream = Stream::new(index, setting, &sources, started)?;
            if streams.iter().any(|other| other.key == stream.key) {
                return Err(StartError::DuplicateStream(index));
            }
            streams.push(stream);
        }
        let (input_sender, inputs) = mpsc::channel(streams.len());
        // Room for each stream's end, kept apart from the faults that wait to be taken.
        let (fault_sender, faults) = mpsc::channel(streams.len().saturating_mul(2));
        let mut tasks = JoinSet::new();
        for stream in streams {
            let ending = Ending {
                fault: DataFault {
                    source: stream.key.source,
                    instrument: stream.key.instrument,
                    close: None,
                    kind: DataFaultKind::TaskEnded,
                },
                room: fault_sender.clone().try_reserve_owned().ok(),
                client: input_sender.clone(),
            };
            let worker = Worker {
                link: Arc::clone(&link),
                clock: Arc::clone(&sources.clock),
                deadline: Duration::from_millis(settings.deadline),
                inputs: input_sender.clone(),
                faults: fault_sender.clone(),
            };
            let task = async move {
                let _ending = ending;
                worker.run(stream).await;
            };
            tasks.spawn_on(task, &runtime);
        }
        Ok((
            Self {
                inputs,
                _streams: tasks,
            },
            faults,
        ))
    }
}

impl Arrivals for DataClient {
    fn poll_input(&mut self, context: &mut Context<'_>) -> Poll<External> {
        match self.inputs.poll_recv(context) {
            Poll::Ready(Some(external)) => Poll::Ready(external),
            // Every stream has run out of expected bars.
            Poll::Ready(None) | Poll::Pending => Poll::Pending,
        }
    }

    /// The client asks for what it needs, so nothing is lost on the way to it.
    fn poll_gap(&mut self, _: &mut Context<'_>) -> Poll<SourceTag> {
        Poll::Pending
    }
}

/// One stream and the bars it still has to ask for.
struct Stream {
    key: StreamKey,
    interval: BarInterval,
    revision: u32,
    generation: u32,
    sequence: u64,
    delay: Duration,
    expected: Expected,
    /// Every bar of the schedule, each with the connector's date of it.
    bars: Vec<(Interval, Date)>,
    /// The index of the first bar to ask for when it is due.
    next: usize,
    /// How many bars before the next one a catch-up asks for at most.
    history: usize,
    /// The close of the last bar the node has, if any.
    last_close: Option<Timestamp>,
}

impl Stream {
    fn new(
        index: usize,
        setting: &DataStreamSettings,
        sources: &DataSources<'_>,
        started: Timestamp,
    ) -> Result<Self, StartError> {
        let interval = BarInterval(setting.bar_interval);
        let key = StreamKey {
            source: SourceTag::new(setting.source),
            instrument: setting.instrument,
            kind: StreamKind::Bar(interval),
        };
        let spec = sources
            .revisions
            .iter()
            .find(|loaded| loaded.revision == setting.revision)
            .and_then(|loaded| loaded.instruments.get(&setting.instrument))
            .ok_or(StartError::UnknownDefinition(index))?
            .spec;
        let schedule = sources
            .calendar
            .bar_schedule(BarScheduleId::new(setting.bar_schedule))
            .ok_or(StartError::UnknownSchedule(index))?;
        let mut dated: Vec<(Interval, Date)> = Vec::new();
        for bar in schedule.intervals() {
            let date =
                date_of(bar.end, setting.date_offset_minutes).ok_or(StartError::UnknownSchedule(index))?;
            if dated.last().is_some_and(|(_, earlier)| *earlier == date) {
                return Err(StartError::NotDaily(index));
            }
            dated.push((*bar, date));
        }
        if setting.history > MAX_HISTORY {
            return Err(StartError::HistoryTooLong(index));
        }
        let position = sources
            .positions
            .iter()
            .find(|position| position.stream == key)
            .ok_or(StartError::NoPosition(index))?;
        let delay = Duration::from_millis(setting.delay);
        // A bar is not asked for on its own if the node has it, or if the time to ask for it
        // has passed.
        let next = dated
            .iter()
            .position(|(bar, _)| {
                bar.end.plus(delay) > started && position.last_close.is_none_or(|close| bar.end > close)
            })
            .unwrap_or(dated.len());
        Ok(Self {
            key,
            interval,
            revision: setting.revision,
            generation: position.generation,
            sequence: position.sequence,
            delay,
            expected: Expected::new(setting, spec),
            bars: dated,
            next,
            history: usize::from(setting.history),
            last_close: position.last_close,
        })
    }
}

/// The UTC date of `close` moved by `offset` minutes.
fn date_of(close: Timestamp, offset: i32) -> Option<Date> {
    let offset = i64::from(offset).checked_mul(60_000_000_000)?;
    let nanos = close.unix_nanos().checked_add(offset)?;
    let at = jiff::Timestamp::from_nanosecond(i128::from(nanos)).ok()?;
    Some(at.to_zoned(TimeZone::UTC).date())
}

/// Held by a stream's task, so that it reports the task's end however it comes: a return, a
/// panic, or the task being dropped with its runtime.
struct Ending {
    fault: DataFault,
    room: Option<OwnedPermit<DataFault>>,
    /// Closed once the client is dropped, whose end is not a fault.
    client: mpsc::Sender<External>,
}

impl Drop for Ending {
    fn drop(&mut self) {
        if !self.client.is_closed()
            && let Some(room) = self.room.take()
        {
            room.send(self.fault);
        }
    }
}

struct Worker {
    link: Arc<Link>,
    clock: Arc<dyn Clock + Send + Sync>,
    deadline: Duration,
    inputs: mpsc::Sender<External>,
    faults: mpsc::Sender<DataFault>,
}

impl Worker {
    async fn run(self, mut stream: Stream) {
        let mut repair = stream.history > 0;
        if repair {
            let first = stream.next;
            match self.catch_up(&mut stream, first).await {
                Ok(()) => repair = false,
                Err(Stopped::Client) => return,
                Err(Stopped::Fault) => {}
            }
        }
        for index in stream.next..stream.bars.len() {
            let Some(&(bar, date)) = stream.bars.get(index) else {
                return;
            };
            self.until(bar.end.plus(stream.delay)).await;
            if repair {
                // The bars before this one, and so the one a fault left out. If it fails again,
                // this bar is left for the next try rather than sent past the gap.
                match self.catch_up(&mut stream, index).await {
                    Ok(()) => repair = false,
                    Err(Stopped::Client) => return,
                    Err(Stopped::Fault) => continue,
                }
            }
            let dates = [date];
            let read = self.link.daily_bars(&stream.expected, &dates);
            let result = match tokio::time::timeout(self.deadline, read).await {
                Ok(result) => result,
                Err(_) => Err(DataFaultKind::Unavailable),
            };
            let received = self.clock.now();
            let delivered = result.and_then(|bars| match bars.as_slice() {
                [daily] => {
                    let sequence = stream.sequence.checked_add(1).ok_or(DataFaultKind::BadRecord)?;
                    let observation = observed(&stream, bar, received, daily, stream.generation, sequence)?;
                    external(&stream, Input::Market(MarketData::Observation(observation)))
                }
                _ => Err(DataFaultKind::BadAnswer),
            });
            match delivered {
                Ok(external) => {
                    if self.inputs.send(external).await.is_err() {
                        return;
                    }
                    stream.sequence = stream.sequence.saturating_add(1);
                    stream.last_close = Some(bar.end);
                }
                Err(kind) => {
                    self.report(&stream, bar, kind).await;
                    repair = stream.history > 0;
                }
            }
        }
    }

    /// Sends the up to `history` bars before `before` that the node lacks, oldest first: all but
    /// the newest as observations, the newest as a recovery of the next generation. One deadline
    /// bounds the requests for all of them, and nothing is sent unless every one of them is whole. A failed try
    /// is reported as one fault, with the close of the newest bar owed.
    async fn catch_up(&self, stream: &mut Stream, before: usize) -> Result<(), Stopped> {
        let mut owed: Vec<(Interval, Date)> = stream
            .bars
            .iter()
            .take(before)
            .filter(|(bar, _)| stream.last_close.is_none_or(|close| bar.end > close))
            .copied()
            .collect();
        owed.drain(..owed.len().saturating_sub(stream.history));
        let owed = owed.as_slice();
        let (Some(&(newest, _)), dates) = (
            owed.last(),
            owed.iter().map(|(_, date)| *date).collect::<Vec<_>>(),
        ) else {
            return Ok(());
        };
        let read = self.link.daily_bars(&stream.expected, &dates);
        let result = match tokio::time::timeout(self.deadline, read).await {
            Ok(result) => result,
            Err(_) => Err(DataFaultKind::Unavailable),
        };
        let received = self.clock.now();
        let built = result.and_then(|bars| catch_up_inputs(stream, owed, &bars, received));
        match built {
            Ok(inputs) => {
                for input in inputs {
                    if self.inputs.send(input).await.is_err() {
                        return Err(Stopped::Client);
                    }
                }
                stream.generation = stream.generation.saturating_add(1);
                stream.sequence = stream
                    .sequence
                    .saturating_add(u64::try_from(owed.len()).unwrap_or(u64::MAX));
                stream.last_close = Some(newest.end);
                Ok(())
            }
            Err(kind) => {
                self.report(stream, newest, kind).await;
                Err(Stopped::Fault)
            }
        }
    }

    async fn report(&self, stream: &Stream, bar: Interval, kind: DataFaultKind) {
        let fault = DataFault {
            source: stream.key.source,
            instrument: stream.key.instrument,
            close: Some(bar.end),
            kind,
        };
        // Nobody listening is the caller's choice.
        let _ = self.faults.send(fault).await;
    }

    async fn until(&self, at: Timestamp) {
        loop {
            let now = self.clock.now();
            if now >= at {
                return;
            }
            tokio::time::sleep(at.since(now).min(MAX_SLEEP)).await;
        }
    }
}

/// Why a stream's work stopped: the client is gone, or a fault was reported.
enum Stopped {
    Client,
    Fault,
}

/// The inputs of a catch-up: an observation for each of `owed` but the last, numbered after the
/// stream's sequence, and then the last as the baseline of the next generation.
fn catch_up_inputs(
    stream: &Stream,
    owed: &[(Interval, Date)],
    bars: &[connector_wire::data::DailyBar],
    received: Timestamp,
) -> Result<Vec<External>, DataFaultKind> {
    let next_generation = stream.generation.checked_add(1).ok_or(DataFaultKind::BadRecord)?;
    // The read answers the dates it was asked, one for one; a shorter or different answer must
    // not send a batch that lacks its recovery and still advance the generation.
    let same = bars.len() == owed.len()
        && owed
            .iter()
            .zip(bars)
            .all(|((_, date), daily)| daily.date == *date);
    if !same {
        return Err(DataFaultKind::BadAnswer);
    }
    let mut inputs = Vec::with_capacity(owed.len());
    for (offset, ((interval, _), daily)) in (1u64..).zip(owed.iter().zip(bars)) {
        let sequence = stream
            .sequence
            .checked_add(offset)
            .ok_or(DataFaultKind::BadRecord)?;
        let last = usize::try_from(offset) == Ok(owed.len());
        let generation = if last { next_generation } else { stream.generation };
        let observation = observed(stream, *interval, received, daily, generation, sequence)?;
        let market = if last {
            MarketData::Recovery(observation)
        } else {
            MarketData::Observation(observation)
        };
        inputs.push(external(stream, Input::Market(market))?);
    }
    Ok(inputs)
}

fn external(stream: &Stream, input: Input) -> Result<External, DataFaultKind> {
    External::new(stream.key.source, None, input).ok_or(DataFaultKind::BadRecord)
}

/// The observation of one answered bar.
fn observed(
    stream: &Stream,
    expected: Interval,
    received: Timestamp,
    daily: &connector_wire::data::DailyBar,
    generation: u32,
    sequence: u64,
) -> Result<Observation, DataFaultKind> {
    let bad = |_| DataFaultKind::BadRecord;
    let price = |value| Price::from_decimal(value).map_err(bad);
    let header = Header::new(stream.key.instrument, stream.key.source, expected.end, received);
    let bar = Bar::new(
        header,
        expected.start,
        price(daily.open)?,
        price(daily.high)?,
        price(daily.low)?,
        price(daily.close)?,
        Size::from_decimal(daily.volume).map_err(bad)?,
    );
    Ok(Observation {
        value: Value::Bar(bar, stream.interval),
        revision: stream.revision,
        generation,
        sequence,
    })
}
