#![doc = include_str!("../README.md")]

use clock::Timestamp;
use ids::InstrumentId;
use money::{Price, Quantity, Size};

/// A configured feed's compact identity. The node maps tags to names at startup.
///
/// Every `u16` is valid, including zero; no value is reserved for an unknown feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceTag(u16);

impl SourceTag {
    #[must_use]
    pub const fn new(value: u16) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn get(self) -> u16 {
        self.0
    }
}

/// Metadata shared by every market-data event. Times retain nanosecond precision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Header {
    pub instrument: InstrumentId,
    pub source: SourceTag,
    /// When the event happened, according to the source. For a bar, its close time.
    pub event_time: Timestamp,
    /// When the node received the event, according to the node's clock.
    pub receive_time: Timestamp,
}

impl Header {
    /// Records typed metadata without checking timing or the configured source mapping.
    #[must_use]
    pub const fn new(
        instrument: InstrumentId,
        source: SourceTag,
        event_time: Timestamp,
        receive_time: Timestamp,
    ) -> Self {
        Self {
            instrument,
            source,
            event_time,
            receive_time,
        }
    }
}

/// Which side initiated a trade; `Unknown` means the source did not identify it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aggressor {
    Buy,
    Sell,
    Unknown,
}

/// A single market trade, with a strictly positive quantity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Trade {
    pub header: Header,
    pub price: Price,
    pub quantity: Quantity,
    pub aggressor: Aggressor,
}

impl Trade {
    #[must_use]
    pub const fn new(header: Header, price: Price, quantity: Quantity, aggressor: Aggressor) -> Self {
        Self {
            header,
            price,
            quantity,
            aggressor,
        }
    }
}

/// The best bid and ask. `None` represents an empty side, never a zero price or quantity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Quote {
    pub header: Header,
    pub bid: Option<(Price, Quantity)>,
    pub ask: Option<(Price, Quantity)>,
}

impl Quote {
    /// Records both sides without checking whether the quote is crossed.
    #[must_use]
    pub const fn new(header: Header, bid: Option<(Price, Quantity)>, ask: Option<(Price, Quantity)>) -> Self {
        Self { header, bid, ask }
    }
}

/// Prices and volume over a period ending at `header.event_time`.
///
/// An explicit open time supports calendar periods whose duration varies. Volume may be zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Bar {
    pub header: Header,
    pub open_time: Timestamp,
    pub open: Price,
    pub high: Price,
    pub low: Price,
    pub close: Price,
    pub volume: Size,
}

impl Bar {
    /// Records typed values without checking price ordering or the time range.
    #[must_use]
    pub const fn new(
        header: Header,
        open_time: Timestamp,
        open: Price,
        high: Price,
        low: Price,
        close: Price,
        volume: Size,
    ) -> Self {
        Self {
            header,
            open_time,
            open,
            high,
            low,
            close,
            volume,
        }
    }
}
