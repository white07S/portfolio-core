#![doc = include_str!("../README.md")]

mod header;
mod read;

use clock::Timestamp;
use market_data::{Bar, Quote, SourceTag, Trade};

pub use header::{Recording, RecordingHeader, SourceDeclaration};
pub use read::{Refusal, RefusalReason, read_recording};

/// The three kinds of recorded event, each from its own file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Quote(Quote),
    Trade(Trade),
    Bar(Bar),
}

impl Event {
    #[must_use]
    pub fn source(&self) -> SourceTag {
        match self {
            Self::Quote(quote) => quote.header.source,
            Self::Trade(trade) => trade.header.source,
            Self::Bar(bar) => bar.header.source,
        }
    }

    #[must_use]
    pub fn event_time(&self) -> Timestamp {
        match self {
            Self::Quote(quote) => quote.header.event_time,
            Self::Trade(trade) => trade.header.event_time,
            Self::Bar(bar) => bar.header.event_time,
        }
    }
}

/// One recorded event and the sequence number its source gave it, if the source is `Native`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recorded {
    pub event: Event,
    pub sequence: Option<u64>,
}
