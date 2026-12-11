//! The pure part of an Interactive Brokers connector: what the broker sends, as the connector's
//! wire types, and the rules around the broker's limits. No I/O, no SDK, no async runtime, and no
//! clock: every function that depends on time takes it as an argument.
//!
//! * [`records`]: the broker's records as plain data. A program that talks to the broker through
//!   an SDK fills them from the SDK's own types; this crate does not depend on the SDK.
//! * [`execution`] and [`data`]: records to [`connector_wire`] types. The broker's floats are read
//!   as decimals and sent on as exact text; an amount is refused rather than rounded.
//! * [`ledger`]: the account summary's cash rows to the ledger of each currency.
//! * [`pacing`]: the broker's pacing limits for historical data, as a state machine.
//! * [`hours`]: the broker's trading-hours text as typed sessions.
//! * [`window`]: a date range as the one history request the broker is asked for.

pub mod data;
pub mod execution;
pub mod hours;
pub mod ledger;
pub mod pacing;
pub mod records;
pub mod window;

mod number;
pub use number::Refusal;
