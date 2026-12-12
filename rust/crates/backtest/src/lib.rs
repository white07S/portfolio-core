#![doc = include_str!("../README.md")]

// The fixtures the integration tests share name this crate as they do.
#[cfg(test)]
extern crate self as backtest;

mod accounting;
mod events;
mod header;
mod holdings;
mod read;
mod reference;
mod report;
mod run;
mod settings;
mod setup;
mod verify;

use clock::Timestamp;
use market_data::{Bar, Quote, SourceTag, Trade};

pub use accounting::AccountingFilesError;
pub use events::Unfit;
pub use header::{AccountingFiles, Recording, RecordingHeader, SourceDeclaration};
pub use read::{Refusal, RefusalReason, read_recording};
pub use report::{Report, ReportError, SUMMARY_SCHEMA_VERSION, report};
pub use run::{Backtest, DriverError, Finished, run};
pub use settings::{AccountingSettings, FeeSettings, FeeTimingSettings, RunSettings};
pub use setup::{
    BarScheduleSettings, CalendarSettings, InstrumentSettings, ListingSettings, NodeCapacities, NodeSettings,
    NodeSetup, PhaseSettings, ReplayRefused, RevisionSettings, RunManifest, SessionSettings, SetupError,
    Span,
};
pub use verify::{RunState, SnapshotError, Verify, VerifyError};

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
