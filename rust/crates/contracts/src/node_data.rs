//! Version 1 of `node.data`. Codes have names independent of the journal's representation.

use ids::InstrumentId;
use serde::{Deserialize, Serialize};

/// One data fact. The envelope names the publisher and the record's processing time in
/// Unix milliseconds. Source tags here identify market feeds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NodeData {
    /// An observation and its quality at admission.
    Admitted {
        stream: DataStream<Observation>,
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
        stream: DataStream<StreamKind>,
        freshness: Freshness,
        defects: Vec<DataDefect>,
        missing: Option<MissingRange>,
    },
    /// The new generation, its baseline sequence and the defects it cleared.
    Recovered {
        stream: DataStream<StreamKind>,
        generation: u32,
        sequence: u64,
        cleared: Vec<DataDefect>,
    },
}

/// A market stream. For an admission the same `kind` that identifies the stream
/// selects the observation fields, so a quote stream cannot carry a trade.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataStream<K> {
    pub source: u16,
    pub instrument: InstrumentId,
    pub kind: K,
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
        /// The same interval id as in [`StreamKind::Bar`].
        interval: u16,
        /// Unix nanoseconds at the start of the bar.
        open_time_ns: i64,
        open: String,
        high: String,
        low: String,
        close: String,
        volume: String,
    },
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
