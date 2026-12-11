//! The contract suite every venue adapter must pass. It owns no venue logic: a [`VenueHarness`]
//! is the narrow door a venue implementation (a simulator, or an adapter's test account) offers,
//! and the checks of this crate drive any harness through it and judge what comes back by the
//! rules of the `orders` crate.
//!
//! # Use
//!
//! Implement [`VenueHarness`] for your venue, declare its [`Behaviour`], and call
//! [`run_all`] from a test:
//!
//! ```ignore
//! let setup = venue_contract::Setup::new(/* scope, instrument, currency, phase, start,
//!     (bid, bid_size), (ask, ask_size), lot */)?;
//! let violations = venue_contract::run_all::<MyHarness>(&setup);
//! assert!(violations.is_empty(), "{violations:#?}");
//! ```
//!
//! Each check starts a fresh venue with [`VenueHarness::start`], so checks do not depend on one
//! another and a failure names its check. The first checks cover acknowledgement and duplicate
//! sends, ids, fills against quantity, limit prices, cancel and refusal, including a place for
//! another venue, account or instrument.
//!
//! # Faults
//!
//! A harness that can make its venue misbehave overrides [`VenueHarness::inject`]: it arms one
//! [`Fault`] for the next command sent. [`run_faults`] then runs one check per fault (reject,
//! unknown outcome, delay, partial fills, duplicate, conflicting execution, fee before fill,
//! disconnect, cancel race). A venue that cannot be scripted, such as a real adapter's test
//! account, keeps the default, which answers [`Unsupported`]; every fault check is then skipped
//! and [`Faults::skipped`] names each one, so a skip is visible in the output.
//!
//! # Recovery
//!
//! [`run_recovery`] checks what a node relies on when it does not know what happened: that a
//! query ([`VenueHarness::ask`]) about a command with an unknown outcome agrees with the facts,
//! that a command still on its way is only "not found", and that a report lists exactly the open
//! orders and the recent executions with a correct row count, also after a lost link; and that
//! questions beyond the query port's bound wait and are all answered. A check the harness cannot
//! run, for lack of a fault, of queries or of a bound, is named in [`Faults::skipped`].
//!
//! # Declared behaviour
//!
//! Venues differ legitimately. A venue's [`Behaviour`] says which guarantees it makes; the
//! suite tests those, and recovery rules may rely on nothing else: how a repeated send of the
//! same command id is answered ([`DuplicateSend`]), and whether "not found" proves a command
//! can never take effect. Others are added when an adapter needs them.

mod checks;
mod faults;
mod harness;
mod recovery;
mod track;

pub use checks::{
    cancel_working_order, fills_sum_to_quantity, foreign_place_is_refused, ids_round_trip,
    limit_price_respected, partial_fill_then_cancel, place_acknowledged_once, refusal_is_definitive, run_all,
};
pub use faults::{
    Faults, Ran, run_faults, scripted_cancel_race, scripted_conflict, scripted_delay, scripted_disconnect,
    scripted_duplicate, scripted_fee_before_fill, scripted_partial_fills, scripted_reject, scripted_unknown,
};
pub use harness::{
    Answer, Behaviour, Burst, DuplicateSend, Fact, Fault, InvalidSetup, Query, Setup, Unsupported,
    VenueHarness,
};
pub use recovery::{
    pending_command_is_not_found, questions_beyond_the_limit_are_answered, report_after_disconnect,
    report_lists_open_orders_and_executions, run_recovery, unknown_cancel_is_answered,
    unknown_place_is_answered,
};

/// A venue broke the contract: which check, and what it saw.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{check}: {detail}")]
pub struct Violation {
    pub check: &'static str,
    pub detail: String,
}

impl Violation {
    pub(crate) fn new(check: &'static str, detail: impl Into<String>) -> Self {
        Self {
            check,
            detail: detail.into(),
        }
    }
}
