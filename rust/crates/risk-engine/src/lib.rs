//! The risk engine: what is reserved, what each window has admitted and what each strategy has
//! bought and sold, and the checks that decide a new order on top of that state.
//!
//! # Deciding an order
//!
//! [`RiskState::admit`] runs the [`Check`]s in their fixed order against every [`Policy`] that
//! covers the order and returns the first failure with its rule number, its scope and, where the
//! check measures something, the value and the cap, or reserves the order's
//! worst case, charges its admission and returns a [`PassedOrder`], in one step. Only that
//! function builds a `PassedOrder`; it carries the proposal with its execution phase and session,
//! the reservation generation, the rule version, the reference revision, the decision time and
//! whether the order is proved to only reduce exposure.
//!
//! Exposure is the worst case: with booked position `p`, outstanding buys `b` and sells `s` in
//! a scope, the position can end anywhere in `[p - s, p + b]` and opposite orders do not net.
//! A gross value counts each instrument's larger absolute endpoint at the largest absolute of its
//! reference and its outstanding limit prices. If any instrument held or working in the scope has
//! no eligible reference, the total is unknown: the order is refused `reference_unavailable`
//! (naming that instrument so the caller can halt it and request reduce-only) unless it is a
//! proven reduction whose own contribution does not grow; the unmarked contributions are then
//! unchanged because they belong to other instruments.
//!
//! An order reduces exposure only if, for both its account and its strategy, it moves a position
//! toward zero and cannot cross zero however the other outstanding orders fill, and it increases
//! no applicable worst-case measure. A strategy sees only positions its own fills built, or
//! adoptions that name it as owner ([`RiskState::adopt`]), over all its accounts, so a strategy
//! with no attributed position never reduces; an adoption without an owner is attributed to none.
//! Everything else is false. A measure that is already above its cap admits only a proven reduction that does not make it worse.
//!
//! [`RiskState::recheck`] decides an order that is already reserved, such as one that waited for
//! approval, on the current state: without its own reservation and without charging or judging
//! its admission again, giving a new proof of the same reservation.
//!
//! # Breaches
//!
//! Marks, fills, fees and cash movements can put what was admitted past a cap with no new order.
//! [`RiskState::breaches`] judges the position, exposure and cash measures that admission checks,
//! at every rule's scope, and names each that is broken. It decides nothing else: the caller
//! reports them and restricts trading. [`RiskState::stands`] says whether such a restriction may
//! be lifted again.
//!
//! Every order needs a baseline: a rule of the node or of its account that covers its
//! instrument ([`Policies::has_baseline`]). A strategy or instrument rule only narrows.
//!
//! Not part of this step: modifications, which build on the reservation operations below.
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
//!   duplicate fill must not reach it. A fill of an order with no reservation (a late fill after
//!   a release) answers `Unreserved`; [`RiskState::book_unreserved_fill`] books it;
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

mod breach;
mod check;
mod config;
mod holdings;
mod passed;
mod policy;
mod refusal;
mod reservation;
mod saved;
mod state;
mod usage;

pub use breach::{Breach, Excess, Measure, Reference, Unit};
pub use check::{Check, Denial, Mark, Measurement, RuleRefusal, View};
pub use config::{
    CapacitySettings, Config, InvalidConfig, InvalidPolicy, PolicyError, PolicySettings, ScopeKind, Settings,
    WindowConfig, WindowSettings, scope_of,
};
pub use passed::PassedOrder;
pub use policy::{
    CurrencyCaps, ExposureCaps, OrderKind, Period, Policies, Policy, PositionRule, Rate, RuleId,
};
pub use refusal::Refusal;
pub use reservation::{Exposure, NewReservation, Owner, Released, Reservation, RiskScope};
pub use saved::{SavedReservation, SavedTerms, SavedWindow, StateRefused};
pub use state::{AttributedPosition, FillOutcome, Outstanding, RiskState};
pub use usage::{Usage, UsageEntry};
