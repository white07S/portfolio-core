//! Order commands and the order lifecycle, with no I/O. Simulated and broker-backed execution
//! share it: an adapter turns what a venue says into [`OrderEvent`]s, applied with
//! [`Order::apply`], and [`Fill`]s, applied with [`NewExecution::apply`].
//!
//! Identities and wire records live in `contracts` ([`contracts::ClientOrderId`],
//! [`contracts::CommandId`], [`contracts::ExecutionId`], the `order.*` events); amounts are
//! `money` types. This crate converts at the edge ([`Command::from_event`],
//! [`OrderEvent::from_event`], [`Fill::from_event`]) and keeps the rules inside.
//!
//! # Commands
//!
//! [`PlaceOrder`], [`ModifyOrder`] and [`CancelOrder`] each have their own [`contracts::CommandId`]
//! and name the same [`contracts::ClientOrderId`]. A command is sent again only under its own id.
//! A place also carries its [`Scope`] (venue and account) and instrument, which the [`Order`]
//! keeps; a modify or cancel is tied to them by the client order id.
//! Every command has a deadline in Unix epoch milliseconds; [`Command::is_expired`] takes `now`
//! as an argument, because this crate reads no clock.
//!
//! # Phases
//!
//! A place or modify names one [`PhaseId`]: a session stream, the occurrence of it and the
//! [`ExecutionPhase`]. There is no default. The [`Order`] keeps it, and
//! [`Order::check_modify_phase`] refuses a modify that names another. When a phase takes orders
//! comes from your calendar (`timers::Calendar::with_phases`); this crate does not check it.
//!
//! An order's phase cannot be reassigned:
//!
//! ```compile_fail,E0616
//! fn advance(order: &mut orders::Order, next: orders::PhaseId) {
//!     order.phase = next;
//! }
//! ```
//!
//! # Outcomes
//!
//! Sending a command ends in one of three [`CommandOutcome`]s: `Success`, a definitive `Refused`,
//! or `Unknown` (a timeout or a lost connection: it may have taken effect). Unknown is not
//! failure: record it with [`OrderEvent::CommandUnknown`], then settle it with [`OrderEvent::CommandConfirmed`] or [`OrderEvent::CommandRefused`] from what the venue
//! reports or from a reconciliation.
//!
//! # Local states
//!
//! Two things happen to an order before the venue has it. One that needs approval starts with
//! [`Order::awaiting_approval`] as `WaitingForApproval`. [`LocalEvent`]s, applied with
//! [`Order::apply_local`], then approve it (`PendingNew`) or close it as `NeverSent`, which also
//! closes a `PendingNew` order whose placement certainly never left. Cancelling a waiting order
//! is `NeverSent`; cancelling a live one changes nothing until the venue confirms. This crate
//! does not know what was sent: apply `NeverSent` only when your delivery record proves it.
//!
//! # Fills and duplicates
//!
//! An [`ExecutionLedger`] is the one place a repeated execution is detected. Give it each
//! [`Execution`] first; only for a new one does it return a [`NewExecution`], the sole way a
//! fill reaches an order or a book. [`NewExecution::apply`] checks the order, has the book
//! (a [`FillBook`]) book the fill, and only then changes the order and records the id. A refusal
//! changes nothing and is returned as [`FillRefused`]: keep the execution and reconcile.
//! The execution's scope and instrument must be the order's.
//!
//! The ledger holds a bounded number of entries for a retention horizon; see
//! [`ExecutionLedger`]. After a restart, [`ExecutionLedger::restore`] refills it.
//! For a state-bank reset, [`ExecutionLedger::copy_from`] replaces its complete state without
//! allocating. Construct both ledgers with the same capacity and retention horizon first:
//!
//! ```
//! use std::time::Duration;
//! use orders::ExecutionLedger;
//!
//! let committed = ExecutionLedger::new(128, Duration::from_secs(3600))?;
//! let mut working = ExecutionLedger::new(128, Duration::from_secs(3600))?;
//! working.copy_from(&committed);
//! // After a failed turn, this also restores the recorded time and removed entries.
//! working.copy_from(&committed);
//! # Ok::<(), orders::InvalidLedger>(())
//! ```
//!
//! # The lifecycle
//!
//! ```
//! use std::time::Duration;
//!
//! use clock::Timestamp;
//! use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
//! use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId};
//! use instruments::{InstrumentSpec, PriceSign};
//! use money::{Currency};
//! use orders::{
//!     Admission, Applied, Booking, Execution, ExecutionLedger, Fill, FillBook, Order, OrderEvent,
//!     PlaceOrder, Scope, Status,
//! };
//! use rust_decimal::Decimal;
//!
//! // The book of the `portfolio` crate is a `FillBook`. This one only counts.
//! struct Count(usize);
//! impl FillBook for Count {
//!     type Error = std::convert::Infallible;
//!     fn book(&mut self, _: Booking<'_>) -> Result<(), Self::Error> {
//!         self.0 += 1;
//!         Ok(())
//!     }
//! }
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let usd = Currency::new("USD", 2)?;
//! let spec = InstrumentSpec::new(Decimal::new(1, 2), Decimal::ONE, Decimal::ZERO, usd, PriceSign::Positive)?;
//! let place = PlaceOrder::new(
//!     CommandId::new("cmd-1")?,
//!     ClientOrderId::new("ord-1")?,
//!     Scope::new("example-venue", "ACC-0001")?,
//!     InstrumentId::new("EXAMPLE")?,
//!     OrderSide::Buy,
//!     spec.quantity(Decimal::new(10, 0))?,
//!     Some(spec.price(Decimal::new(2501, 2))?),
//!     PhaseId { session: SessionId::new(1), occurrence: 1, phase: ExecutionPhase::Continuous },
//!     1_700_000_005_000,
//! );
//! let mut order = Order::new(&place);
//! order.apply(OrderEvent::Acknowledged);
//!
//! let mut ledger = ExecutionLedger::new(10_000, Duration::from_secs(86_400))?;
//! let now = Timestamp::from_unix_millis(1_700_000_001_000);
//! let execution = Execution {
//!     scope: place.scope,
//!     instrument: place.instrument,
//!     client_order_id: place.client_order_id,
//!     side: place.side,
//!     fill: Fill {
//!         execution_id: ExecutionId::new("exec-1")?,
//!         quantity: spec.quantity(Decimal::new(4, 0))?,
//!         price: spec.price(Decimal::new(2501, 2))?,
//!         executed_at: now,
//!     },
//!     currency: usd,
//! };
//! let mut book = Count(0);
//! let Admission::New(new) = ledger.admit(execution.clone(), now)? else {
//!     return Err("expected a new execution".into());
//! };
//! assert_eq!(new.apply(&mut order, &mut book)?, Applied::Changed);
//! assert_eq!(order.status(), Status::PartiallyFilled);
//! // The same execution again yields nothing to apply.
//! assert!(matches!(ledger.admit(execution, now)?, Admission::Duplicate));
//! # Ok(())
//! # }
//! ```
//!
//! Rules:
//!
//! - a fill after a cancel applies and the order stays `Cancelled`;
//! - a fill beyond the quantity is recorded in full, returned as [`Applied::Overfilled`] and
//!   reported by [`Order::overfill`]; nothing is clamped;
//! - a fill the order cannot take is refused and changes nothing; that includes any fill for a
//!   `WaitingForApproval` or `NeverSent` order, which contradicts that nothing was sent;
//! - an event that contradicts the state changes only the count in
//!   [`Order::contradictions`]; record the event for reconciliation;
//! - an order holds at most [`MAX_UNRESOLVED`] commands with an unknown outcome; one more is
//!   refused with [`Applied::HoldRequired`];
//! - an order keeps totals, not its fills, and a [`RejectCode`], not the venue's text.
//!
//! # Compatibility
//!
//! The wire records follow the version rule in the `contracts` crate docs. A new [`Status`] or
//! [`OrderEvent`] variant is a breaking change of this crate until 1.0 (see the changelog).

mod command;
mod ledger;
mod order;
mod wire;

pub use command::{CancelOrder, Command, CommandOutcome, EmptyModify, ModifyOrder, PlaceOrder};
pub use contracts::RejectCode;
pub use ids::{ExecutionPhase, PhaseId, SessionId};
pub use ledger::{
    Admission, Booking, Execution, ExecutionLedger, FillBook, FillRefused, InvalidLedger, LedgerError,
    NewExecution, Scope,
};
pub use order::{
    Applied, Fill, InvalidReason, InvalidRecord, LocalEvent, MAX_UNRESOLVED, Order, OrderEvent, OrderRecord,
    PhaseChangeUnsupported, Status,
};
pub use wire::WireError;
