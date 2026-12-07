//! Price, quantity and money as distinct types, and the venue's tick and lot grids.
//! Exact arithmetic; rounding only at named sites, each with an explicit mode. These types are
//! `Decimal`; [`fixed`] holds integer counterparts of price and quantity.

pub mod arithmetic;
mod error;
pub mod fixed;
mod money;
mod ticks;

pub use error::MoneyError;
pub use money::{Currency, InstrumentSpec, Money, Price, PriceSign, Quantity, Rounding, notional};
pub use ticks::TickTable;

// The repository README's examples run as doc-tests of this crate.
#[cfg(doctest)]
#[doc = include_str!("../../../../README.md")]
struct RepositoryReadme;
