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
//! sends, ids, fills against quantity, limit prices, cancel and refusal.
//!
//! # Declared behaviour
//!
//! Venues differ legitimately. A venue's [`Behaviour`] says which guarantees it makes; the
//! suite tests those, and recovery rules may rely on nothing else. It has one entry so far:
//! how a repeated send of the same command id is answered ([`DuplicateSend`]). Others are added
//! when an adapter needs them.

mod checks;
mod harness;
mod track;

pub use checks::{
    cancel_working_order, fills_sum_to_quantity, ids_round_trip, limit_price_respected,
    partial_fill_then_cancel, place_acknowledged_once, refusal_is_definitive, run_all,
};
pub use harness::{Behaviour, DuplicateSend, Fact, InvalidSetup, Setup, VenueHarness};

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
