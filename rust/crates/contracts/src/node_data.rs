//! Version 1 of `node.data`. Codes have names independent of the journal's representation.

use ids::InstrumentId;
use serde::{Deserialize, Serialize};

pub use fact::NodeData;

#[expect(
    clippy::disallowed_types,
    reason = "Serde generates float visitors for flattened field names. Observation amounts remain strings."
)]
mod fact {
    use super::*;

    /// One data fact. The envelope names the publisher and the record's processing time in
    /// Unix milliseconds. Source tags here identify market feeds.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    pub enum NodeData {
        /// An observation and its quality at admission.
        Admitted {
            #[serde(flatten)]
            sample: StreamObservation,
            revision: u32,
            generation: u32,
            sequence: u64,
            /// Unix nanoseconds at the source. For a bar this is the close.
            event_time_ns: i64,
            /// Unix nanoseconds when the node received the observation.
            receive_time_ns: i64,
            continuity: Continuity,
            freshness: Freshness,
            defects: Vec<DataDefect>,
            missing: Option<MissingRange>,
        },
        Refused {
            /// The actual feed that delivered the input.
            source: u16,
            instrument: InstrumentId,
            known_instrument: bool,
            position: Option<StreamPosition>,
            reason: DataRefusal,
        },
        /// A change without a new observation, with the defects that remain.
        Quality {
            stream: DataStream,
            freshness: Freshness,
            defects: Vec<DataDefect>,
            missing: Option<MissingRange>,
        },
        /// The new generation, its baseline sequence and the defects it cleared.
        Recovered {
            stream: DataStream,
            generation: u32,
            sequence: u64,
            cleared: Vec<DataDefect>,
        },
    }
}

/// The same key identifies a stream across admissions, quality changes and recoveries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataStream {
    pub source: u16,
    pub instrument: InstrumentId,
    pub kind: StreamKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamKind {
    Quote,
    Trade,
    /// The interval is a configured id.
    Bar {
        interval: u16,
    },
}

/// Prices, quantities and volumes retain their exact decimal text, as in order events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Observation {
    Quote {
        bid: Option<QuoteLevel>,
        ask: Option<QuoteLevel>,
    },
    Trade {
        price: String,
        quantity: String,
        aggressor: Aggressor,
    },
    Bar {
        /// Unix nanoseconds at the start of the bar.
        open_time_ns: i64,
        open: String,
        high: String,
        low: String,
        close: String,
        volume: String,
    },
}

/// An admission writes `stream` and `observation` as siblings. Keep them together
/// in Rust so neither can be replaced without checking the pair again.
///
/// ```
/// use contracts::{DataStream, Observation, StreamObservation};
/// fn pair(stream: DataStream, observation: Observation) -> Option<StreamObservation> {
///     StreamObservation::new(stream, observation).ok()
/// }
/// ```
///
/// ```compile_fail
/// use contracts::{DataStream, Observation, StreamObservation};
/// fn pair(stream: DataStream, observation: Observation) -> Option<StreamObservation> {
///     Some(StreamObservation { stream, observation })
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StreamObservation {
    stream: DataStream,
    observation: Observation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("observation does not match the stream kind")]
pub struct MismatchedObservation;

impl StreamObservation {
    pub fn new(stream: DataStream, observation: Observation) -> Result<Self, MismatchedObservation> {
        let matches = match stream.kind {
            StreamKind::Quote => matches!(observation, Observation::Quote { .. }),
            StreamKind::Trade => matches!(observation, Observation::Trade { .. }),
            StreamKind::Bar { .. } => matches!(observation, Observation::Bar { .. }),
        };
        if !matches {
            return Err(MismatchedObservation);
        }
        Ok(Self { stream, observation })
    }

    pub fn stream(&self) -> DataStream {
        self.stream
    }

    pub fn observation(&self) -> &Observation {
        &self.observation
    }
}

impl<'de> Deserialize<'de> for StreamObservation {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Fields {
            stream: DataStream,
            observation: Observation,
        }
        let fields = Fields::deserialize(deserializer)?;
        Self::new(fields.stream, fields.observation).map_err(serde::de::Error::custom)
    }
}

/// One present side of a quote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuoteLevel {
    pub price: String,
    pub quantity: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Aggressor {
    Buy,
    Sell,
    Unknown,
}

/// A refusal identifies both parts of the position or neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamPosition {
    pub generation: u32,
    pub sequence: u64,
}

/// Missing sequence numbers, both ends included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingRange {
    pub first: u64,
    pub last: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Continuity {
    Native,
    IngressCounter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Freshness {
    Current,
    Stale,
    Closed,
    Unknown,
    NoData,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataDefect {
    Gap,
    Conflict,
    OutOfOrder,
    ClockSkew,
    OneSided,
    MissingBar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataRefusal {
    UnknownSource,
    WrongSource,
    UnknownStream,
    UnknownInstrument,
    UnknownRevision,
    DataBounds,
    InvalidShape,
    DuplicateData,
    DuplicateConflict,
    OutOfOrder,
    TimeRegression,
    BarRevisionUnsupported,
    UnexpectedBar,
    FutureData,
    StaleGeneration,
}
