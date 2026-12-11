//! The node's source of bars from the file of closes.
//!
//! One task reads the file at every poll interval and hands the node the closes of the expected
//! bars that have closed. A bar it has no row for is left out; the node's expected-bar schedule
//! and the price comparison notice the absence.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use clock::{Clock, Timestamp};
use data_engine::{BarInterval, Continuity, DataState, Observation, StreamKey, StreamKind, Value};
use ids::InstrumentId;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use market_data::{Bar, Header, SourceTag};
use node::{Input, MarketData};
use node_runtime::{Arrivals, External};
use timers::Interval;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{self, OwnedPermit};
use tokio::task::JoinSet;

use crate::file::{Close, Refused, Table, parse, read};
use crate::settings::ClosesSettings;

/// Something of the file that will not reach the node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClosesFault {
    pub source: SourceTag,
    /// The line of the file, if one line is at fault.
    pub row: Option<u64>,
    pub kind: ClosesFaultKind,
}

/// Why the file, or one row of it, is refused. Nothing carries a path or a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ClosesFaultKind {
    #[error("the file is not there")]
    Missing,
    #[error("the file cannot be read or is not a regular file")]
    Unreadable,
    #[error("the file is longer than max_rows allows")]
    TooLarge,
    #[error("the file does not end with a line break, so it may be unfinished")]
    Incomplete,
    #[error("the file is not CSV with the columns instrument, date and the configured field")]
    Malformed,
    #[error("the file has more than max_rows rows")]
    TooManyRows,
    #[error("the row names a symbol that is not configured")]
    UnknownSymbol,
    #[error("the row's date is not YYYY-MM-DD")]
    BadDate,
    #[error("the row's close is not an exact price")]
    BadClose,
    #[error("the row's volume is not an exact quantity")]
    BadVolume,
    #[error("the row differs from another close of its instrument and date")]
    Conflict,
    #[error("the task that reads the file ended; no further close will be delivered")]
    TaskEnded,
}

/// Why the source could not start.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StartError {
    #[error("closes.poll_interval must be above zero")]
    ZeroPollInterval,
    #[error("closes.max_rows must be above zero")]
    ZeroRows,
    #[error("closes.field must name a column other than instrument, date and volume")]
    BadField,
    #[error("closes.instruments must not be empty")]
    NoInstruments,
    #[error("closes.instruments names {0} under two symbols")]
    DuplicateInstrument(InstrumentId),
    #[error("closes.source_tag is the source of a data reference of {0}; closes are reference-only")]
    PricingReference(InstrumentId),
    #[error("a data stream of closes.source_tag is not a bar stream of an instrument in closes.instruments")]
    SharedSource,
    #[error("data.streams must hold exactly one bar stream of closes.source_tag for {0}")]
    NoStream(InstrumentId),
    #[error("the data stream of {0} must have the continuity ingress_counter")]
    NativeContinuity(InstrumentId),
    #[error("two expected bars of {0} close on one UTC date")]
    NotDaily(InstrumentId),
    #[error("the source must be started inside a Tokio runtime")]
    NoRuntime,
}

/// An [`Arrivals`] source of daily bars read from a file of closing prices.
///
/// The file numbers nothing, so the streams are `ingress_counter`: the source numbers each
/// observation before it queues it. If the task that reads ends, by a panic or with its runtime,
/// that is reported as [`ClosesFaultKind::TaskEnded`] and it is not started again. Dropping the
/// source stops the reads and is not reported.
#[derive(Debug)]
pub struct ClosesSource {
    inputs: mpsc::Receiver<External>,
    _reader: JoinSet<()>,
}

impl ClosesSource {
    /// Checks the settings against the node's data state, which says what is expected and what
    /// the node already has, and starts reading.
    ///
    /// `clock` must agree with the runner's: it says when a bar has closed and stamps its
    /// receive time. The receiver yields the faults. Take them: the source waits while the
    /// channel is full. Dropping the receiver discards them.
    pub fn start(
        settings: &ClosesSettings,
        data: &DataState,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Result<(Self, mpsc::Receiver<ClosesFault>), StartError> {
        let runtime = Handle::try_current().map_err(|_| StartError::NoRuntime)?;
        let settings = settings.clone();
        let streams = streams(&settings, data, clock.now())?;
        let (input_sender, inputs) = mpsc::channel(streams.len());
        // One more for the task's end, kept apart from the faults that wait to be taken.
        let (fault_sender, faults) = mpsc::channel(streams.len().saturating_add(1));
        let source = SourceTag::new(settings.source_tag);
        let ending = Ending {
            source,
            room: fault_sender.clone().try_reserve_owned().ok(),
            client: input_sender.clone(),
        };
        let reader = Reader {
            source,
            settings,
            clock,
            streams,
            inputs: input_sender,
            faults: fault_sender,
        };
        let task = async move {
            let _ending = ending;
            reader.run().await;
        };
        let mut tasks = JoinSet::new();
        tasks.spawn_on(task, &runtime);
        Ok((
            Self {
                inputs,
                _reader: tasks,
            },
            faults,
        ))
    }
}

/// Held by the reading task, so that it reports the task's end however it comes: a panic, or the
/// task being dropped with its runtime.
struct Ending {
    source: SourceTag,
    room: Option<OwnedPermit<ClosesFault>>,
    /// Closed once the source is dropped, whose end is not a fault.
    client: mpsc::Sender<External>,
}

impl Drop for Ending {
    fn drop(&mut self) {
        if !self.client.is_closed()
            && let Some(room) = self.room.take()
        {
            room.send(ClosesFault {
                source: self.source,
                row: None,
                kind: ClosesFaultKind::TaskEnded,
            });
        }
    }
}

impl Arrivals for ClosesSource {
    fn poll_input(&mut self, context: &mut Context<'_>) -> Poll<External> {
        match self.inputs.poll_recv(context) {
            Poll::Ready(Some(external)) => Poll::Ready(external),
            Poll::Ready(None) | Poll::Pending => Poll::Pending,
        }
    }

    /// What was not delivered is still in the file, so nothing is lost on the way.
    fn poll_gap(&mut self, _: &mut Context<'_>) -> Poll<SourceTag> {
        Poll::Pending
    }
}

/// One instrument's stream and where the source stands in it.
struct Stream {
    instrument: InstrumentId,
    interval: BarInterval,
    revision: u32,
    generation: u32,
    sequence: u64,
    /// The expected bars the node can still take, each with its date.
    bars: Vec<(Interval, Date)>,
    /// The first of `bars` that no delivered bar has reached.
    next: usize,
    /// What was delivered, or what the node had at the start.
    taken: BTreeMap<Date, Close>,
}

fn streams(
    settings: &ClosesSettings,
    data: &DataState,
    started: Timestamp,
) -> Result<Vec<Stream>, StartError> {
    if settings.poll_interval == 0 {
        return Err(StartError::ZeroPollInterval);
    }
    if settings.max_rows == 0 {
        return Err(StartError::ZeroRows);
    }
    if ["", "instrument", "date", "volume"].contains(&settings.field.as_str()) {
        return Err(StartError::BadField);
    }
    if settings.instruments.is_empty() {
        return Err(StartError::NoInstruments);
    }
    let source = SourceTag::new(settings.source_tag);
    // Valuation, risk and order pricing read an instrument's reference and nothing else.
    for (instrument, _) in data.revisions() {
        if data
            .reference_stream(&instrument)
            .is_some_and(|stream| stream.key.source == source)
        {
            return Err(StartError::PricingReference(instrument));
        }
    }
    let ours = |key: &StreamKey| {
        matches!(key.kind, StreamKind::Bar(_))
            && settings.instruments.values().any(|id| *id == key.instrument)
    };
    if data
        .streams()
        .any(|stream| stream.key.source == source && !ours(&stream.key))
    {
        return Err(StartError::SharedSource);
    }
    let mut streams: Vec<Stream> = Vec::new();
    for &instrument in settings.instruments.values() {
        if streams.iter().any(|stream| stream.instrument == instrument) {
            return Err(StartError::DuplicateInstrument(instrument));
        }
        let mut configured = data
            .streams()
            .filter(|stream| stream.key.source == source && stream.key.instrument == instrument);
        let (Some(stream), None) = (configured.next(), configured.next()) else {
            return Err(StartError::NoStream(instrument));
        };
        let StreamKind::Bar(interval) = stream.key.kind else {
            return Err(StartError::NoStream(instrument));
        };
        if stream.continuity != Continuity::IngressCounter {
            return Err(StartError::NativeContinuity(instrument));
        }
        let (Some(revision), Some(schedule)) = (data.revision(&instrument), data.expected_bars(&stream.key))
        else {
            return Err(StartError::NoStream(instrument));
        };
        let mut bars: Vec<(Interval, Date)> = Vec::new();
        for bar in schedule.intervals() {
            let date = date_of(bar.end).ok_or(StartError::NotDaily(instrument))?;
            if bars.last().is_some_and(|(_, earlier)| *earlier == date) {
                return Err(StartError::NotDaily(instrument));
            }
            bars.push((*bar, date));
        }
        let had = stream.entry.latest.and_then(|latest| match latest.value {
            Value::Bar(bar, _) => Some(bar),
            Value::Quote(_) | Value::Trade(_) => None,
        });
        // Nothing before the latest bar closed by now is sent: the source does not back-fill.
        let latest_closed = bars
            .partition_point(|(bar, _)| bar.end <= started)
            .saturating_sub(1);
        let mut taken = BTreeMap::new();
        if let Some(bar) = had {
            let close = Close {
                price: bar.close,
                volume: bar.volume,
                row: 0,
            };
            if let Some(date) = date_of(bar.header.event_time) {
                taken.insert(date, close);
            }
        }
        let after_had = had.map_or(0, |had| {
            bars.partition_point(|(bar, _)| bar.end <= had.header.event_time)
        });
        streams.push(Stream {
            instrument,
            interval,
            revision,
            generation: stream.entry.generation,
            sequence: stream.entry.sequence,
            next: latest_closed.max(after_had),
            bars,
            taken,
        });
    }
    Ok(streams)
}

/// The UTC date of a bar's close.
fn date_of(close: Timestamp) -> Option<Date> {
    let at = jiff::Timestamp::from_nanosecond(i128::from(close.unix_nanos())).ok()?;
    Some(at.to_zoned(TimeZone::UTC).date())
}

struct Reader {
    source: SourceTag,
    settings: ClosesSettings,
    clock: Arc<dyn Clock + Send + Sync>,
    streams: Vec<Stream>,
    inputs: mpsc::Sender<External>,
    faults: mpsc::Sender<ClosesFault>,
}

/// What the last read found, so that a fault is reported when it appears and not at every poll.
#[derive(Default)]
struct Seen {
    bytes: Option<Vec<u8>>,
    failed: Option<Refused>,
    table: Table,
}

impl Reader {
    async fn run(mut self) {
        let path = PathBuf::from(&self.settings.path);
        let mut seen = Seen::default();
        loop {
            let (file, max_rows) = (path.clone(), self.settings.max_rows);
            let outcome = tokio::task::spawn_blocking(move || read(&file, max_rows)).await;
            // The task is not cancelled and does not panic; if it did, read again later.
            if let Ok(outcome) = outcome {
                self.take(outcome, &mut seen).await;
            }
            if !self.deliver(&seen.table).await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(self.settings.poll_interval)).await;
        }
    }

    /// Replace what is known of the file with a new read of it.
    async fn take(&self, outcome: Result<Option<Vec<u8>>, Refused>, seen: &mut Seen) {
        let result = match outcome {
            // Written during the read: wait for the writer.
            Ok(None) => return,
            Ok(Some(bytes)) if seen.bytes.as_ref() == Some(&bytes) => return,
            Ok(Some(bytes)) => {
                let result = parse(&bytes, &self.settings);
                seen.bytes = Some(bytes);
                result
            }
            Err(refused) => {
                seen.bytes = None;
                if seen.failed == Some(refused) {
                    return;
                }
                Err(refused)
            }
        };
        match result {
            Ok(table) => {
                seen.failed = None;
                seen.table = table;
                for refused in &seen.table.refused {
                    self.report(*refused).await;
                }
                self.report_changes(&seen.table).await;
            }
            Err(refused) => {
                // Nothing is delivered from an earlier file once this one is refused.
                seen.failed = Some(refused);
                seen.table = Table::default();
                self.report(refused).await;
            }
        }
    }

    /// A close the node has cannot be changed by a later file.
    async fn report_changes(&self, table: &Table) {
        for stream in &self.streams {
            for (date, taken) in &stream.taken {
                if let Some(now) = table.closes.get(&(stream.instrument, *date))
                    && !now.same_values(taken)
                {
                    self.report(Refused {
                        kind: ClosesFaultKind::Conflict,
                        row: Some(now.row),
                    })
                    .await;
                }
            }
        }
    }

    async fn report(&self, refused: Refused) {
        let fault = ClosesFault {
            source: self.source,
            row: refused.row,
            kind: refused.kind,
        };
        // Nobody listening is the caller's choice.
        let _ = self.faults.send(fault).await;
    }

    /// Send what the table has of the bars that have closed, oldest first. `false` once the
    /// source is dropped.
    async fn deliver(&mut self, table: &Table) -> bool {
        let source = self.source;
        for stream in &mut self.streams {
            let mut index = stream.next;
            while let Some(&(bar, date)) = stream.bars.get(index) {
                let received = self.clock.now();
                if bar.end > received {
                    break;
                }
                index = index.saturating_add(1);
                let Some(close) = table.closes.get(&(stream.instrument, date)) else {
                    continue;
                };
                let Some((external, sequence)) = observe(source, stream, bar, *close, received) else {
                    break;
                };
                if self.inputs.send(external).await.is_err() {
                    return false;
                }
                stream.sequence = sequence;
                stream.next = index;
                stream.taken.insert(date, *close);
            }
        }
        true
    }
}

/// The observation of one close, numbered after the stream's last. The file has one price, so it
/// stands for all four of the bar. `None` once the sequence numbers are used up.
fn observe(
    source: SourceTag,
    stream: &Stream,
    expected: Interval,
    close: Close,
    received: Timestamp,
) -> Option<(External, u64)> {
    let header = Header::new(stream.instrument, source, expected.end, received);
    let price = close.price;
    let bar = Bar::new(header, expected.start, price, price, price, price, close.volume);
    let sequence = stream.sequence.checked_add(1)?;
    let observation = Observation {
        value: Value::Bar(bar, stream.interval),
        revision: stream.revision,
        generation: stream.generation,
        sequence,
    };
    let input = Input::Market(MarketData::Observation(observation));
    Some((External::new(source, None, input)?, sequence))
}
