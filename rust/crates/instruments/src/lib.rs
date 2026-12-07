#![doc = include_str!("../README.md")]

mod error;
mod set;
mod spec;
mod ticks;

pub use error::InstrumentError;
pub use set::{DuplicateInstrument, Instrument, InstrumentSet};
pub use spec::{InstrumentSpec, PriceSign};
pub use ticks::TickTable;

// The repository README's examples run here so money has no dependency on venue rules.
#[cfg(doctest)]
#[doc = include_str!("../../../../README.md")]
struct RepositoryReadme;
