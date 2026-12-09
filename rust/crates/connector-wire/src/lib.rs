//! The message types of a broker connector's two HTTP interfaces, so a connector and its clients
//! cannot drift apart. Serde types only: no I/O, no async runtime.
//!
//! * [`execution`]: the read-only execution interface: positions, account, open orders,
//!   executions, order lookup and its errors.
//! * [`data`]: the data interface: bars, contract details, trading hours and their errors.
//!
//! Rules both interfaces follow:
//!
//! * Every path starts with the version, [`VERSION`]. Adding a field that readers may ignore
//!   needs no new version in the sense that old data still reads, but a reader of this crate
//!   refuses unknown fields (`deny_unknown_fields`), so a connector that adds one ships the new
//!   crate version first. Changing or removing a field is a new path (`/v2/...`).
//! * Amounts, prices, quantities and sizes are exact decimals ([`rust_decimal::Decimal`]) written
//!   as JSON text, such as `"1000.50"`. A JSON number in such a field is refused, so no float can
//!   carry a price. A value with more digits than a `Decimal` holds is refused, never rounded.
//! * A failure is an error value with a stable body and an HTTP status.

pub mod data;
mod decimal;
pub mod execution;

/// The path prefix of the interfaces in this crate.
pub const VERSION: &str = "v1";
