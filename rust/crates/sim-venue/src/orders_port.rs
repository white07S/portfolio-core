//! The simulated venue behind the node's orders port.

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::task::{Context, Poll};

use clock::Timestamp;
use ids::SessionId;
use journal::RecordSeq;
use market_data::{Bar, Quote};
use node::{Code, VenueFact};
use node_runtime::{
    CommandIdentity, DEFAULT_QUERY_LIMIT, Dispatch, OrdersPort, Query, QueryAdmission, QueryAnswer,
    SendResult, Transport, VenueQueries,
};
use orders::{Command, CommandOutcome};
use portfolio::ExecutionFee;

use crate::{Answered, Report, Script, SimError, SimVenue, Timed, TimedFacts};

/// A [`SimVenue`] that takes the node's commands and reports what it does as
/// [`VenueFact`]s, each queued for the time it becomes visible.
///
/// Time moves only when the caller says so: [`SimOrders::advance`] sets the `now` that
/// commands are taken at, and the market methods take their own. The caller reads
/// [`SimOrders::facts`] and delivers each fact as an external input when its time comes.
///
/// A [`SimError`] means the simulator's own arithmetic failed. The adapter stops: this and every
/// later command is answered as not sent, and [`SimOrders::broken`] holds the error.
#[derive(Debug)]
pub struct SimOrders {
    venue: SimVenue,
    now: Timestamp,
    facts: TimedFacts,
    fees: TimedFacts<ExecutionFee>,
    results: VecDeque<SendResult>,
    answers: TimedFacts<QueryAnswer>,
    queries: QueryAdmission,
    /// When each outstanding question's answer becomes visible.
    asked: Vec<Timestamp>,
    failed: Vec<Query>,
    broken: Option<SimError>,
}

impl SimOrders {
    /// The venue starts at simulated time `start`.
    #[must_use]
    pub fn new(venue: SimVenue, start: Timestamp) -> Self {
        Self {
            venue,
            now: start,
            facts: TimedFacts::new(),
            fees: TimedFacts::new(),
            results: VecDeque::new(),
            answers: TimedFacts::new(),
            queries: QueryAdmission::new(DEFAULT_QUERY_LIMIT),
            asked: Vec::new(),
            failed: Vec::new(),
            broken: None,
        }
    }

    /// Bounds the questions outstanding at once, [`DEFAULT_QUERY_LIMIT`] otherwise. Set it
    /// before asking.
    #[must_use]
    pub fn with_query_limit(mut self, limit: NonZeroUsize) -> Self {
        self.queries = QueryAdmission::new(limit);
        self
    }

    /// The questions that will have no answer because the venue stopped, each handed out once.
    pub fn failed_queries(&mut self) -> Vec<Query> {
        std::mem::take(&mut self.failed)
    }

    /// Adds scripted faults; see [`SimVenue::script`].
    pub fn script(&mut self, script: Script) {
        self.venue.script(script);
    }

    /// Names the session new orders are taken for; see [`SimVenue::set_session`].
    pub fn set_session(&mut self, session: Option<SessionId>) {
        self.venue.set_session(session);
    }

    /// The facts the venue has reported and not yet handed out.
    pub fn facts(&mut self) -> &mut TimedFacts {
        &mut self.facts
    }

    /// The fees the venue has reported and not yet handed out, as the book takes them. A fee
    /// is its own queue: a driver merges it with [`SimOrders::facts`] by visible time, taking
    /// a fact before a fee when the times are equal, which is the order of an execution and
    /// its fee under [`crate::FeeTiming::WithFill`].
    pub fn fees(&mut self) -> &mut TimedFacts<ExecutionFee> {
        &mut self.fees
    }

    /// The answers to questions not yet handed out, queued like [`SimOrders::facts`]. A driver
    /// that delays them takes them here; others use `poll_answer`.
    pub fn answers(&mut self) -> &mut TimedFacts<QueryAnswer> {
        &mut self.answers
    }

    /// When time alone next makes the venue do something; see [`SimVenue::next_due`]. Call
    /// [`SimOrders::advance`] with it.
    #[must_use]
    pub fn next_due(&self) -> Option<Timestamp> {
        self.venue.next_due()
    }

    /// What a dropped link kept from being reported; see [`SimVenue::lost`].
    #[must_use]
    pub fn lost(&self) -> &[Timed] {
        self.venue.lost()
    }

    /// The error that stopped the venue, if one did.
    #[must_use]
    pub fn broken(&self) -> Option<&SimError> {
        self.broken.as_ref()
    }

    /// Takes one command at the current time and returns its outcome. The reports it causes
    /// are queued as facts. [`OrdersPort::send`] does this and queues the outcome as a result.
    pub fn submit(&mut self, command: Command) -> Result<CommandOutcome, SimError> {
        if let Some(error) = &self.broken {
            return Err(error.clone());
        }
        let reply = self.venue.on_command(self.now, command);
        let reply = self.keep(reply)?;
        // A dropped link takes back what was queued to become visible while it is down.
        if let Some(back) = self.venue.down_until() {
            self.facts.take_between(self.now, back);
            self.fees.take_between(self.now, back);
        }
        self.queue(reply.reports);
        Ok(reply.outcome)
    }

    /// Moves time forward to `to`, never back; working orders whose deadline has come are
    /// cancelled, and late commands arrive.
    pub fn advance(&mut self, to: Timestamp) {
        if to > self.now {
            self.now = to;
        }
        if self.broken.is_none() {
            let reports = self.venue.poll(self.now);
            // An error stops the adapter and is held in `broken`.
            if let Ok(reports) = self.keep(reports) {
                self.queue(reports);
            }
        }
        self.ask_waiting();
    }

    /// A recorded quote at `now`. Time moves to it.
    pub fn on_quote(&mut self, now: Timestamp, quote: &Quote) -> Result<(), SimError> {
        self.stop_if_broken()?;
        self.now = self.now.max(now);
        let reports = self.venue.on_quote(now, quote);
        let reports = self.keep(reports)?;
        self.queue(reports);
        self.ask_waiting();
        Ok(())
    }

    /// A closed bar at `now`; `closes` names the session it is the closing bar of. Time moves
    /// to it.
    pub fn on_bar(&mut self, now: Timestamp, bar: &Bar, closes: Option<SessionId>) -> Result<(), SimError> {
        self.stop_if_broken()?;
        self.now = self.now.max(now);
        let reports = self.venue.on_bar(now, bar, closes);
        let reports = self.keep(reports)?;
        self.queue(reports);
        self.ask_waiting();
        Ok(())
    }

    /// The body of [`OrdersPort::send`]: takes the command and queues its result.
    fn take(&mut self, record: RecordSeq, command: Command) {
        let transport = match self.submit(command) {
            Ok(outcome) => Transport::Called(outcome),
            Err(_) => Transport::NotSent(Code::InvariantViolation),
        };
        self.results.push_back(SendResult { record, transport });
    }

    fn stop_if_broken(&self) -> Result<(), SimError> {
        self.broken.as_ref().map_or(Ok(()), |error| Err(error.clone()))
    }

    fn keep<T>(&mut self, result: Result<T, SimError>) -> Result<T, SimError> {
        result.inspect_err(|error| {
            self.broken = Some(error.clone());
            self.failed.extend(self.queries.give_up());
        })
    }

    /// Frees the room of every question whose answer is visible and asks the waiting ones there
    /// is room for.
    fn ask_waiting(&mut self) {
        let (now, queries) = (self.now, &mut self.queries);
        self.asked.retain(|at| {
            let open = *at > now;
            if !open {
                queries.done();
            }
            open
        });
        while self.broken.is_none() {
            let Some(query) = self.queries.admit() else {
                break;
            };
            let answered = self.venue.on_query(self.now, &query);
            let Ok(Answered { at, facts, reports }) = self.keep(answered) else {
                self.failed.push(query);
                break;
            };
            self.queue(reports);
            self.asked.push(at);
            for fact in facts {
                let part = QueryAnswer {
                    query,
                    observed_at: self.now,
                    fact,
                };
                self.answers.push(at, part);
            }
            if at <= self.now {
                self.asked.pop();
                self.queries.done();
            }
        }
    }

    fn queue(&mut self, reports: Vec<Timed>) {
        let scope = self.venue.scope();
        for Timed { at, report } in reports {
            let fact = match report {
                Report::Order {
                    client_order_id,
                    event,
                } => VenueFact::Order {
                    scope,
                    client_order_id,
                    event,
                },
                Report::Execution(execution) => VenueFact::Execution(execution),
                Report::Session { connected } => VenueFact::SessionStatus {
                    venue: scope.venue(),
                    connected,
                },
                Report::Fee(fee) => {
                    self.fees.push(at, fee);
                    continue;
                }
            };
            self.facts.push(at, fact);
        }
    }
}

/// Answers are queued apart from the facts and handed out by `poll_answer` once the time
/// reaches them: at once, or when a dropped link returns. As time only moves when the caller
/// says so, no waker is kept: poll again after moving time.
///
/// A question is outstanding until time reaches its answer, so only a dropped link makes others
/// wait; they are asked as soon as time reaches the link's return. A stopped venue answers
/// nothing: [`SimOrders::failed_queries`] names the questions.
impl VenueQueries for SimOrders {
    fn ask(&mut self, query: Query) {
        if self.broken.is_some() {
            self.failed.push(query);
            return;
        }
        self.queries.ask(query);
        self.ask_waiting();
    }

    fn poll_answer(&mut self, _: &mut Context<'_>) -> Poll<QueryAnswer> {
        self.answers
            .pop_due(self.now)
            .map_or(Poll::Pending, |(_, part)| Poll::Ready(part))
    }

    fn waiting(&self) -> usize {
        self.queries.waiting()
    }
}

/// The node's command data is plain serialisable data, not [`Command`] itself; any type that
/// converts to a [`Command`] can be sent.
impl<C: Clone + Into<Command>> OrdersPort<C> for SimOrders {
    fn identity(&self, command: &C) -> CommandIdentity {
        let command: Command = command.clone().into();
        CommandIdentity {
            command_id: *command.command_id(),
            client_order_id: *command.client_order_id(),
        }
    }

    fn send(&mut self, dispatch: Dispatch<C>) {
        self.take(dispatch.record(), dispatch.command().clone().into());
    }

    fn poll_result(&mut self, _: &mut Context<'_>) -> Poll<SendResult> {
        self.results.pop_front().map_or(Poll::Pending, Poll::Ready)
    }
}

#[cfg(test)]
mod tests;
