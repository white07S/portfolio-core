//! The values that go in and out of admission. All are fixed-size and hold no pointers.

use ids::InstrumentId;
use market_data::{Bar, Header, Quote, SourceTag, Trade};

/// A configured bar interval's compact identity. It names a stream; it is not a duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BarInterval(pub u16);

/// The market-data value of one observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Value {
    Quote(Quote),
    Trade(Trade),
    Bar(Bar, BarInterval),
}

impl Value {
    #[must_use]
    pub const fn header(&self) -> Header {
        match self {
            Self::Quote(quote) => quote.header,
            Self::Trade(trade) => trade.header,
            Self::Bar(bar, _) => bar.header,
        }
    }

    #[must_use]
    pub const fn kind(&self) -> StreamKind {
        match self {
            Self::Quote(_) => StreamKind::Quote,
            Self::Trade(_) => StreamKind::Trade,
            Self::Bar(_, interval) => StreamKind::Bar(*interval),
        }
    }
}

/// One record from a feed: the value with its instrument revision and stream metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observation {
    pub value: Value,
    /// The instrument definition the feed built the value under.
    pub revision: u32,
    pub generation: u32,
    pub sequence: u64,
}

impl Observation {
    /// The stream the record claims to belong to.
    #[must_use]
    pub const fn stream(&self) -> StreamKey {
        let header = self.value.header();
        StreamKey {
            source: header.source,
            instrument: header.instrument,
            kind: self.value.kind(),
        }
    }

    /// Whether both say the same thing. The receive time is not part of what the source said, so
    /// a delivery of the same record at another time is the same record.
    pub(crate) fn same_contents(&self, other: &Self) -> bool {
        let mut other = *other;
        let received = self.value.header().receive_time;
        match &mut other.value {
            Value::Quote(quote) => quote.header.receive_time = received,
            Value::Trade(trade) => trade.header.receive_time = received,
            Value::Bar(bar, _) => bar.header.receive_time = received,
        }
        *self == other
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StreamKind {
    Quote,
    Trade,
    Bar(BarInterval),
}

/// What identifies a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StreamKey {
    pub source: SourceTag,
    pub instrument: InstrumentId,
    pub kind: StreamKind,
}

/// What a stream's sequence numbers can prove. It is a declared property, not a defect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Continuity {
    /// The source numbers its records.
    Native,
    /// The adapter numbers them: no loss between the adapter and the node, and no claim about
    /// what happened upstream.
    IngressCounter,
}

/// A set of quality defects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Defects(u8);

impl Defects {
    pub const NONE: Self = Self(0);
    /// Sequence numbers were skipped. Stays until recovery.
    pub const GAP: Self = Self(1);
    /// Two different records had one identity. Stays until recovery.
    pub const CONFLICT: Self = Self(2);
    /// A record arrived behind the cursor in sequence or event time. Stays until recovery.
    pub const OUT_OF_ORDER: Self = Self(4);
    /// The observation's event time is ahead of its receive time, within the allowed skew.
    pub const CLOCK_SKEW: Self = Self(8);
    /// A quote with a side missing.
    pub const ONE_SIDED: Self = Self(16);
    /// A bar stream did not deliver an expected bar by its grace deadline. Stays until recovery,
    /// even if the bar arrives later.
    pub const MISSING_BAR: Self = Self(32);

    const ALL: u8 = 63;

    /// `None` if `bits` names an unknown defect.
    #[must_use]
    pub const fn from_bits(bits: u8) -> Option<Self> {
        if bits & !Self::ALL == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    #[must_use]
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[must_use]
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    /// The defects of `self` that are also in `other`.
    #[must_use]
    pub const fn only(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// The sequence numbers a stream is known to have missed, both ends included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissingRange {
    pub first: u64,
    pub last: u64,
}

/// An accepted observation with what is known about its quality.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Admitted {
    pub observation: Observation,
    pub continuity: Continuity,
    /// The observation's own defects and the stream's unresolved ones.
    pub defects: Defects,
    /// From the first number the stream missed to the last, while the gap is unresolved.
    pub missing: Option<MissingRange>,
    /// Whether the observation is current under its calendar rule when admitted.
    pub freshness: Freshness,
}

/// Whether a stream's latest observation is current under its calendar rule. It is computed
/// from the observation, the calendar and the time; it is not a defect of the observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    Current,
    /// A quote or trade older than `max_age` in an open session, or a bar later than its grace
    /// deadline.
    Stale,
    /// The session is closed. Closure alone is neither stale nor a defect.
    Closed,
    /// The time is outside the calendar's coverage: it cannot be said.
    Unknown,
    /// Nothing to judge yet: no observation, or no expected bar has fallen due.
    NoData,
}

impl Freshness {
    /// Every state, for decoders and exhaustive checks.
    pub const ALL: [Self; 5] = [
        Self::Current,
        Self::Stale,
        Self::Closed,
        Self::Unknown,
        Self::NoData,
    ];

    /// The stable name under which the state is persisted.
    #[must_use]
    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Stale => "stale",
            Self::Closed => "closed",
            Self::Unknown => "unknown",
            Self::NoData => "no_data",
        }
    }
}

/// A stream's quality changed without a record, because time passed or a timer fired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualityChange {
    pub stream: StreamKey,
    pub freshness: Freshness,
    /// The stream's defects after the change.
    pub defects: Defects,
    pub missing: Option<MissingRange>,
}

/// A stream started a new generation from a complete baseline and left its defects behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recovered {
    pub stream: StreamKey,
    pub generation: u32,
    /// The baseline's sequence number: the cursor of the new generation.
    pub sequence: u64,
    /// The unresolved defects the recovery cleared.
    pub cleared: Defects,
}

/// The specific reason a record or a revision selection was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Refusal {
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
    /// A bar whose open and close time are not one of the calendar's expected bars.
    UnexpectedBar,
    FutureData,
    /// A recovery that does not start a later generation.
    StaleGeneration,
}

impl Refusal {
    /// Every reason, for decoders and exhaustive checks.
    pub const ALL: [Self; 15] = [
        Self::UnknownSource,
        Self::WrongSource,
        Self::UnknownStream,
        Self::UnknownInstrument,
        Self::UnknownRevision,
        Self::DataBounds,
        Self::InvalidShape,
        Self::DuplicateData,
        Self::DuplicateConflict,
        Self::OutOfOrder,
        Self::TimeRegression,
        Self::BarRevisionUnsupported,
        Self::UnexpectedBar,
        Self::FutureData,
        Self::StaleGeneration,
    ];

    /// The stable name under which the reason is persisted.
    #[must_use]
    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::UnknownSource => "unknown_source",
            Self::WrongSource => "wrong_source",
            Self::UnknownStream => "unknown_stream",
            Self::UnknownInstrument => "unknown_instrument",
            Self::UnknownRevision => "unknown_revision",
            Self::DataBounds => "data_bounds",
            Self::InvalidShape => "invalid_shape",
            Self::DuplicateData => "duplicate_data",
            Self::DuplicateConflict => "duplicate_conflict",
            Self::OutOfOrder => "out_of_order",
            Self::TimeRegression => "time_regression",
            Self::BarRevisionUnsupported => "bar_revision_unsupported",
            Self::UnexpectedBar => "unexpected_bar",
            Self::FutureData => "future_data",
            Self::StaleGeneration => "stale_generation",
        }
    }
}

/// A refused record or revision selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rejection {
    pub reason: Refusal,
    /// The source bound to the ingress that delivered it.
    pub source: SourceTag,
    /// The instrument it names.
    pub instrument: InstrumentId,
    /// Whether that instrument is configured. If not, what is affected cannot be established.
    pub known_instrument: bool,
    /// Generation and sequence; `None` for a revision selection.
    pub position: Option<(u32, u64)>,
}

/// Why a hold is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    Refused(Refusal),
    /// A record was accepted after missing sequence numbers.
    Gap,
    /// A quote or trade is as old as `max_age` in an open session.
    Stale,
    /// The calendar does not cover the time.
    CalendarUnavailable,
    /// A bar stream missed an expected bar.
    MissingBar,
}
