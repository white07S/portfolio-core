//! Price, quantity and money as distinct types.
//! Exact arithmetic; rounding only at named sites, each with an explicit mode. These types are
//! fixed-point counts for prices and quantities; cash and settlement use `Decimal`.

pub mod arithmetic;
mod error;
mod fixed;
mod money;

pub use error::MoneyError;
pub use fixed::{Notional, Price, Quantity, Size, notional};
pub use money::{Currency, Money, Rounding, round_to_step};
