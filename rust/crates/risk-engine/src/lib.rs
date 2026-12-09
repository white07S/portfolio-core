//! The risk engine's state: what is reserved, what each window has admitted and what each
//! strategy has bought and sold. It holds no rules yet; the checks that decide an order and
//! build its proof come later, on top of this storage.
//!
//! [`RiskState`] is a [`cache::State`] partition. Everything is sized by [`Config`] when it is
//! built, nothing grows afterwards, and [`cache::State::copy_from`] replaces all of it without
//! allocating, even when full. Every operation checks first and changes state only when it
//! will succeed, so a refusal leaves the partition as it was; a turn that fails after some
//! operations succeeded is undone by resetting the bank.
//!
//! # Reservations
//!
//! A [`Reservation`] holds the worst case of one working order for its [`Owner`]: remaining
//! quantity, notional and cash debit ([`Exposure`]). It counts toward the node, the account, the
//! strategy and the instrument ([`RiskScope`]). It changes only as the order's lifecycle says:
//!
//! - [`RiskState::reserve`] makes it, with a generation that is never reused;
//! - [`RiskState::apply_fill`] moves a fill into the strategy's booked totals and shrinks the
//!   remainder, in one step. Call it only after `orders::NewExecution::apply` succeeded: a
//!   duplicate fill must not reach it;
//! - [`RiskState::begin_modify`] holds the worse of the old and the proposed exposure, component
//!   by component, until [`RiskState::confirm_modify`] or [`RiskState::refuse_modify`]; one
//!   modification may be unresolved at a time;
//! - [`RiskState::release`] frees it. Call it only on a terminal fact that execution
//!   committed: a rejection, cancellation, full fill, or a disposition that proves the order
//!   was never sent. A cancel that is only requested, or a send of unknown outcome, frees
//!   nothing, so there is no operation for them.
//!
//! # Usage windows
//!
//! Each configured [`WindowConfig`] keeps the admissions of one scope for a retention period.
//! [`RiskState::record_admission`] charges every window whose scope covers the order, or none.
//! An admission is never refunded; an entry leaves only when it is older than the retention,
//! judged by the recorded `now`. A full window is a refusal, never an eviction.
//! [`RiskState::usage`] sums the exact window `(now - window, now]`.
//!
//! Fields are private, so state changes only through these operations:
//!
//! ```compile_fail,E0616
//! fn grow(reservation: &mut risk_engine::Reservation) {
//!     reservation.generation = 0;
//! }
//! ```

mod config;
mod refusal;
mod reservation;
mod state;
mod usage;

pub use config::{Config, InvalidConfig, WindowConfig};
pub use refusal::Refusal;
pub use reservation::{Exposure, NewReservation, Owner, Released, Reservation, RiskScope};
pub use state::{AttributedPosition, FillOutcome, Outstanding, RiskState};
pub use usage::{Usage, UsageEntry};

/// The configuration keys this crate reads, as the README's configuration reference names them.
pub const CONFIG_KEYS: [&str; 3] = [
    "risk.capacity.reservations",
    "risk.capacity.positions",
    "risk.capacity.windows",
];
