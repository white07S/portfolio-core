//! The node's mapping of the data engine: its output over the data emitter and the saved form of
//! its partition.

use bus::QueueFull;
use clock::Timestamp;
use data_engine::{
    Admitted, Cause, DataState, Entry, Freshness, MissingRange, Observation, Output, QualityChange,
    Recovered, Refusal, Rejection, StreamKey, StreamKind,
};
use ids::InstrumentId;
use journal::wire::{source, timestamp};
use market_data::SourceTag;
use serde::{Deserialize, Serialize};

use crate::wire::{ObservationDef, defects, freshness, missing};
use crate::{
    Chain, Code, DataEmitter, DataFact, MarketData, Persist, Reason, Restriction, Scope, StateRefused,
};

/// The kernel's coarse category of a data hold.
#[must_use]
pub fn hold_code(cause: Cause) -> Code {
    match cause {
        Cause::Gap | Cause::MissingBar | Cause::Refused(Refusal::OutOfOrder) => Code::IngressGap,
        Cause::Stale => Code::StaleData,
        Cause::CalendarUnavailable => Code::CalendarUnavailable,
        Cause::Refused(Refusal::UnknownInstrument) => Code::UnknownInstrument,
        Cause::Refused(Refusal::DuplicateConflict) => Code::DuplicateConflict,
        Cause::Refused(
            Refusal::UnknownSource
            | Refusal::WrongSource
            | Refusal::UnknownStream
            | Refusal::UnknownRevision
            | Refusal::DataBounds
            | Refusal::InvalidShape
            | Refusal::DuplicateData
            | Refusal::TimeRegression
            | Refusal::BarRevisionUnsupported
            | Refusal::UnexpectedBar
            | Refusal::FutureData
            | Refusal::StaleGeneration,
        ) => Code::InvalidInput,
    }
}

impl<C: Chain> Output for DataEmitter<'_, C> {
    type Error = QueueFull;

    fn admitted(&mut self, admitted: Admitted) -> Result<(), QueueFull> {
        self.data(DataFact::Admitted(admitted))
    }

    fn revision_selected(&mut self, instrument: InstrumentId, revision: u32) -> Result<(), QueueFull> {
        self.data(DataFact::Accepted(MarketData::InstrumentRevision {
            instrument,
            revision,
        }))
    }

    fn refused(&mut self, rejection: Rejection) -> Result<(), QueueFull> {
        self.data(DataFact::Refused(rejection))
    }

    fn hold(&mut self, instrument: Option<InstrumentId>, cause: Cause) -> Result<(), QueueFull> {
        let scope = instrument.map_or(Scope::Node, Scope::Instrument);
        self.request_hold(scope, Reason::Fault(hold_code(cause)), Restriction::Halt)
    }

    fn quality(&mut self, change: QualityChange) -> Result<(), QueueFull> {
        self.data(DataFact::Quality(change))
    }

    fn recovered(&mut self, recovered: Recovered) -> Result<(), QueueFull> {
        self.data(DataFact::Recovered(recovered))
    }

    fn timer(&mut self, deadline: Option<Timestamp>) -> Result<(), QueueFull> {
        match deadline {
            Some(deadline) => self.schedule_timer(DATA_TIMER, deadline),
            None => self.cancel_timer(DATA_TIMER),
        }
    }
}

/// The local number of the data engine's one timer, as in [`crate::data_timer`].
const DATA_TIMER: u32 = 0;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedRevision {
    instrument: InstrumentId,
    revision: u32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(transparent)]
struct Latest(#[serde(with = "ObservationDef")] Observation);

#[derive(Debug, Serialize, Deserialize)]
#[serde(transparent)]
struct Changed(#[serde(with = "timestamp")] Timestamp);

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedStream {
    #[serde(with = "source")]
    source: SourceTag,
    instrument: InstrumentId,
    /// `None` is a quote or trade stream; `trades` says which.
    bar_interval: Option<u16>,
    trades: bool,
    generation: u32,
    sequence: u64,
    latest: Option<Latest>,
    #[serde(with = "defects")]
    defects: data_engine::Defects,
    #[serde(with = "missing")]
    missing: Option<MissingRange>,
    #[serde(with = "freshness")]
    freshness: Freshness,
    overtaken: Option<Changed>,
    changed_at: Option<Changed>,
}

impl SavedStream {
    fn key(&self) -> StreamKey {
        let kind = match self.bar_interval {
            Some(interval) => StreamKind::Bar(data_engine::BarInterval(interval)),
            None if self.trades => StreamKind::Trade,
            None => StreamKind::Quote,
        };
        StreamKey {
            source: self.source,
            instrument: self.instrument,
            kind,
        }
    }

    fn entry(&self) -> Entry {
        Entry {
            generation: self.generation,
            sequence: self.sequence,
            latest: self.latest.as_ref().map(|latest| latest.0),
            defects: self.defects,
            missing: self.missing,
            freshness: self.freshness,
            overtaken: self.overtaken.as_ref().map(|close| close.0),
            changed_at: self.changed_at.as_ref().map(|changed| changed.0),
        }
    }
}

/// The data partition as plain data.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataSnapshot {
    revisions: Vec<SavedRevision>,
    streams: Vec<SavedStream>,
    /// The deadline of the data timer the engine last asked for.
    armed: Option<Changed>,
    /// Whether that timer was armed again after a failed check that has not run since.
    /// Left out unless it was, and absent in a snapshot made before it was kept.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    rearmed: bool,
}

impl Persist for DataState {
    type Data = DataSnapshot;

    fn empty_data(&self) -> DataSnapshot {
        DataSnapshot {
            revisions: Vec::with_capacity(self.revisions().len()),
            streams: Vec::with_capacity(self.streams().len()),
            armed: None,
            rearmed: false,
        }
    }

    fn save(&self, data: &mut DataSnapshot) {
        data.armed = self.armed().map(Changed);
        data.rearmed = self.rearmed();
        data.revisions.clear();
        data.revisions.extend(
            self.revisions()
                .map(|(instrument, revision)| SavedRevision { instrument, revision }),
        );
        data.streams.clear();
        data.streams.extend(self.streams().map(|stream| {
            let entry = stream.entry;
            SavedStream {
                source: stream.key.source,
                instrument: stream.key.instrument,
                bar_interval: match stream.key.kind {
                    StreamKind::Bar(interval) => Some(interval.0),
                    StreamKind::Quote | StreamKind::Trade => None,
                },
                trades: stream.key.kind == StreamKind::Trade,
                generation: entry.generation,
                sequence: entry.sequence,
                latest: entry.latest.map(Latest),
                defects: entry.defects,
                missing: entry.missing,
                freshness: entry.freshness,
                overtaken: entry.overtaken.map(Changed),
                changed_at: entry.changed_at.map(Changed),
            }
        }));
    }

    fn restore(&mut self, data: &DataSnapshot) -> Result<(), StateRefused> {
        // A bar stream has no second spelling.
        if data
            .streams
            .iter()
            .any(|stream| stream.trades && stream.bar_interval.is_some())
        {
            return Err(StateRefused);
        }
        DataState::restore(
            self,
            data.revisions
                .iter()
                .map(|saved| (saved.instrument, saved.revision)),
            data.streams.iter().map(|saved| (saved.key(), saved.entry())),
            data.armed.as_ref().map(|armed| armed.0),
            data.rearmed,
        )
        .map_err(|_| StateRefused)
    }
}
