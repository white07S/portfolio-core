//! The read-only query port: questions that change nothing at the venue.

use std::task::{Context, Poll};

use node::{Query, VenueFact};

/// Your transport for the questions a node records ([`node::Fact::VenueQuery`]) when a command's
/// outcome is unknown or an order report is due. Asking changes nothing at the venue.
///
/// The runner does not call this port: your program takes the questions from committed turns,
/// asks them, and gives each answer to the node as an external input, through [`crate::Arrivals`].
///
/// Answers are ordinary venue facts:
///
/// - [`Query::Command`]: the order's [`VenueFact::Order`] and [`VenueFact::Execution`] facts,
///   under the ids of the question, or [`VenueFact::CommandNotFound`] with the time the venue
///   looked. A repeated fact is expected; the node's engines tell it from a new one.
/// - [`Query::Report`]: one [`VenueFact::ReconciliationRow`] for each open order and each
///   execution since the cutoff, then a [`VenueFact::ReconciliationEnd`] with the row count, the
///   time the venue looked and whether the report is complete. All carry the request id.
pub trait VenueQueries {
    /// Starts asking. Must not block: no turn runs meanwhile.
    fn ask(&mut self, query: Query);

    /// The next fact of any answer, in the venue's order. Give a question a time limit of your
    /// own; a lost answer is not an answer. Return [`Poll::Pending`] after arranging for the
    /// waker.
    fn poll_answer(&mut self, context: &mut Context<'_>) -> Poll<VenueFact>;
}
