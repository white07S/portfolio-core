//! Price, quantity and money as distinct types, and the venue's tick and lot grids.
//! Exact arithmetic; rounding only at named sites, each with an explicit mode. These types are
//! fixed-point counts for prices and quantities; cash and settlement use `Decimal`.

pub mod arithmetic;
mod error;
mod fixed;
mod money;
mod ticks;

pub use error::MoneyError;
pub use fixed::{Notional, Price, Quantity, Size, notional};
pub use money::{Currency, InstrumentSpec, Money, PriceSign, Rounding};
pub use ticks::TickTable;

// The repository README's examples run as doc-tests of this crate.
#[cfg(doctest)]
#[doc = include_str!("../../../../README.md")]
struct RepositoryReadme;
