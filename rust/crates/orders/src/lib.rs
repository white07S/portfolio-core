//! Order commands and the order lifecycle, with no I/O. Simulated and broker-backed execution
//! share it: an adapter turns what a venue says into [`OrderEvent`]s, and [`Order::apply`] is
//! the one place an order's status changes.
//!
//! Identities and wire records live in `contracts` ([`contracts::ClientOrderId`],
//! [`contracts::CommandId`], [`contracts::ExecutionId`], the `order.*` events); amounts are
//! `money` types. This crate converts at the edge ([`Command::from_event`],
//! [`OrderEvent::from_event`]) and keeps the rules inside.
//!
//! # Commands
//!
//! [`PlaceOrder`], [`ModifyOrder`] and [`CancelOrder`] each have their own [`contracts::CommandId`]
//! and name the same [`contracts::ClientOrderId`]. A command is sent again only under its own id.
//! Every command has a deadline in Unix epoch milliseconds; [`Command::is_expired`] takes `now`
//! as an argument, because this crate reads no clock.
//!
//! # Outcomes
//!
//! Sending a command ends in one of three [`CommandOutcome`]s: `Success`, a definitive `Refused`,
//! or `Unknown` (a timeout or a lost connection: it may have taken effect). Unknown is not
//! failure: record it with [`OrderEvent::CommandUnknown`], then settle it with [`OrderEvent::CommandConfirmed`] or [`OrderEvent::CommandRefused`] from what the venue
//! reports or from a reconciliation.
//!
//! # The lifecycle
//!
//! ```
//! use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
//! use money::{Currency, InstrumentSpec, Price, PriceSign, Quantity};
//! use orders::{Applied, Fill, Order, OrderEvent, PlaceOrder, Status};
//! use rust_decimal::Decimal;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let usd = Currency::new("USD", 2)?;
//! let spec = InstrumentSpec::new(Decimal::new(1, 2), Decimal::ONE, Decimal::ZERO, usd, PriceSign::Positive)?;
//! let place = PlaceOrder::new(
//!     CommandId::new("cmd-1")?,
//!     ClientOrderId::new("ord-1")?,
//!     OrderSide::Buy,
//!     Quantity::new(Decimal::new(10, 0), &spec)?,
//!     Some(Price::new(Decimal::new(2501, 2), &spec)?),
//!     1_700_000_005_000,
//! );
//! let mut order = Order::new(&place);
//! order.apply(OrderEvent::Acknowledged);
//! let fill = Fill {
//!     execution_id: ExecutionId::new("exec-1")?,
//!     quantity: Quantity::new(Decimal::new(4, 0), &spec)?,
//!     price: Price::new(Decimal::new(2501, 2), &spec)?,
//! };
//! assert_eq!(order.apply(OrderEvent::Filled(fill.clone())), Applied::Changed);
//! assert_eq!(order.status(), Status::PartiallyFilled);
//! // The same execution again changes nothing.
//! assert_eq!(order.apply(OrderEvent::Filled(fill)), Applied::Duplicate);
//! # Ok(())
//! # }
//! ```
//!
//! Rules, all in [`Order::apply`]:
//!
//! - an execution id applies once; repeating it is a duplicate;
//! - a fill after a cancel applies and the order stays `Cancelled`;
//! - a fill beyond the quantity is recorded in full, returned as [`Applied::Overfilled`] and
//!   reported by [`Order::overfill`]; nothing is clamped;
//! - an event that contradicts the state leaves the order unchanged and is kept in
//!   [`Order::invalid`] for reconciliation;
//! - [`replay`] of the same events in the same order gives an equal order.
//!
//! # Compatibility
//!
//! The wire records follow the version rule in the `contracts` crate docs. A new [`Status`] or
//! [`OrderEvent`] variant is a breaking change of this crate until 1.0 (see the changelog).

mod command;
mod order;
mod wire;

pub use command::{CancelOrder, Command, CommandOutcome, EmptyModify, ModifyOrder, PlaceOrder};
pub use order::{Applied, Fill, InvalidReason, Order, OrderEvent, Rejection, Status, replay};
pub use wire::WireError;
