//! The read-only query port: questions that change nothing at the venue.

use std::collections::VecDeque;
use std::num::NonZeroUsize;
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

/// How many questions a [`VenueQueries`] has outstanding at its venue unless it is told otherwise.
pub const DEFAULT_QUERY_LIMIT: NonZeroUsize = NonZeroUsize::new(8).unwrap();

/// Which questions are at the venue and which wait for room, for an implementation of
/// [`VenueQueries`]: at most `limit` are outstanding, and the others wait in the order asked.
#[derive(Debug, Clone)]
pub struct QueryAdmission {
    limit: NonZeroUsize,
    outstanding: usize,
    waiting: VecDeque<Query>,
}

impl QueryAdmission {
    #[must_use]
    pub fn new(limit: NonZeroUsize) -> Self {
        Self {
            limit,
            outstanding: 0,
            waiting: VecDeque::new(),
        }
    }

    /// Takes a question. It waits until [`QueryAdmission::admit`] hands it out.
    pub fn ask(&mut self, query: Query) {
        self.waiting.push_back(query);
    }

    /// The next question to put to the venue, if there is room. It is outstanding until
    /// [`QueryAdmission::done`].
    pub fn admit(&mut self) -> Option<Query> {
        if self.outstanding >= self.limit.get() {
            return None;
        }
        let query = self.waiting.pop_front()?;
        self.outstanding = self.outstanding.saturating_add(1);
        Some(query)
    }

    /// One outstanding question has ended, in an answer or a fault.
    pub fn done(&mut self) {
        self.outstanding = self.outstanding.saturating_sub(1);
    }

    /// How many questions wait for room.
    #[must_use]
    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// Takes every waiting question out, for an implementation that can ask no more and has to
    /// say that each of them failed.
    pub fn give_up(&mut self) -> impl Iterator<Item = Query> {
        std::mem::take(&mut self.waiting).into_iter()
    }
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
///
/// An implementation owes this, and [`QueryAdmission`] keeps the first part of it:
///
/// - It has a bounded number of questions outstanding at the venue, [`DEFAULT_QUERY_LIMIT`]
///   unless configured. A question beyond that waits, with its ids, and is asked when there is
///   room. None is dropped. [`VenueQueries::waiting`] says how many wait.
/// - Every question ends in its answer or in a fault that names it, also when the code asking it
///   panics or is cancelled. How faults are handed out is the implementation's own; if it cannot
///   keep them all, it says so.
/// - A fault says nothing about the order: it never means that the venue does not have it.
pub trait VenueQueries {
    /// Starts asking, or queues the question until there is room. Must not block: no turn runs
    /// meanwhile.
    fn ask(&mut self, query: Query);

    /// The next part of any answer, in the venue's order. Give a question a time limit of your
    /// own; a lost answer is not an answer. Return [`Poll::Pending`] after arranging for the
    /// waker.
    fn poll_answer(&mut self, context: &mut Context<'_>) -> Poll<QueryAnswer>;

    /// How many questions wait for room at the venue.
    fn waiting(&self) -> usize;
}
