//! The read-only query port: questions that change nothing at the venue.

use std::task::{Context, Poll};

use clock::Timestamp;
use node::{Query, VenueFact};

/// One part of an answer: a venue fact, tied to the question it answers.
///
/// Give `fact` to the node. `query` and `observed_at` are for your own correlation and time
/// limits: an order or execution fact names neither the command asked about nor when the venue
/// looked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryAnswer {
    /// The question, with its command id or request id.
    pub query: Query,
    /// The observation cutoff: when the venue looked, not when the answer arrived.
    pub observed_at: Timestamp,
    pub fact: VenueFact,
}

/// Your transport for the questions a node records ([`node::Fact::VenueQuery`]) when a command's
/// outcome is unknown or an order report is due. Asking changes nothing at the venue.
///
/// The runner does not call this port: your program takes the questions from committed turns,
/// asks them, and gives each answer to the node as an external input, through [`crate::Arrivals`].
///
/// The facts in the answers are ordinary venue facts, each in a [`QueryAnswer`]:
///
/// - [`Query::Command`]: the order's [`VenueFact::Order`] and [`VenueFact::Execution`] facts,
///   under the ids of the question, or [`VenueFact::CommandNotFound`] with the time the venue
///   looked. A repeated fact is expected; the node's engines tell it from a new one.
/// - [`Query::Report`]: one [`VenueFact::ReconciliationRow`] for each open order, each
///   execution since the cutoff, each position and each cash balance, then a
///   [`VenueFact::ReconciliationEnd`] with the row count, the time the venue looked and, for each
///   of the four kinds, whether it is complete ([`node::Completeness`]). Set a kind complete only
///   if it was read whole. All carry the request id.
pub trait VenueQueries {
    /// Starts asking. Must not block: no turn runs meanwhile.
    fn ask(&mut self, query: Query);

    /// The next part of any answer, in the venue's order. Give a question a time limit of your
    /// own; a lost answer is not an answer. Return [`Poll::Pending`] after arranging for the
    /// waker.
    fn poll_answer(&mut self, context: &mut Context<'_>) -> Poll<QueryAnswer>;
}
