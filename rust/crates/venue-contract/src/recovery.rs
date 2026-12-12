//! What recovery relies on: the venue's answers about a command with an unknown outcome, and its
//! reports. Each check judges only what the venue answered and reported.

use std::time::Duration;

use contracts::{CommandId, OrderSide};
use orders::{Command, CommandOutcome, OrderEvent, PlaceOrder, Status};

use crate::checks::Run;
use crate::faults::{FaultCheck, executions, run_checks};
use crate::harness::sized;
use crate::track::Tracker;
use crate::{Answer, Fact, Fault, Faults, Query, Ran, Setup, VenueHarness, Violation};

/// A report as the venue answered it, checked for its shape.
struct Report {
    orders: Vec<Answer>,
    executions: Vec<orders::Execution>,
}

impl<H: VenueHarness> Run<'_, H> {
    fn request_id(&mut self) -> Result<CommandId, Violation> {
        let n = self.next();
        CommandId::new(format!("req-{n}")).map_err(|e| self.fail(format!("suite bug: {e}")))
    }

    /// Asks about a command; `None` if the venue cannot be asked.
    fn about(&mut self, command_id: CommandId, place: &PlaceOrder) -> Option<Vec<Answer>> {
        self.venue
            .ask(Query::Command {
                command_id,
                client_order_id: place.client_order_id,
            })
            .ok()
    }

    /// The facts of an answer about a command the venue has seen, each of which must name that
    /// command and a cutoff no earlier than now.
    fn found(&self, answer: Vec<Answer>, asked: CommandId) -> Result<Vec<Fact>, Violation> {
        if answer.is_empty() {
            return Err(self.fail("a question about a command the venue took was not answered"));
        }
        answer
            .into_iter()
            .map(|part| match part {
                Answer::Fact {
                    command_id,
                    observed_at,
                    fact,
                } if command_id == asked && observed_at >= self.now => Ok(fact),
                other @ Answer::Fact { .. } => Err(self.fail(format!(
                    "the answer about {asked} holds {other:?}, asked at {:?}",
                    self.now
                ))),
                other @ (Answer::NotFound { .. }
                | Answer::OpenOrder { .. }
                | Answer::Execution { .. }
                | Answer::Holding { .. }
                | Answer::Unattributed { .. }
                | Answer::End { .. }) => {
                    Err(self.fail(format!("a command the venue took was answered {other:?}")))
                }
            })
            .collect()
    }

    /// An answer must list the same executions, field for field, as the venue reports.
    fn same_executions(&self, answered: &[Fact], reported: &[Fact]) -> Result<(), Violation> {
        let (answered, reported) = (executions(answered), executions(reported));
        if answered.len() == reported.len() && reported.iter().all(|e| answered.contains(e)) {
            Ok(())
        } else {
            Err(self.fail(format!(
                "the answer lists the executions {answered:?}, the venue reported {reported:?}"
            )))
        }
    }

    fn not_found(
        &self,
        answer: &[Answer],
        command_id: CommandId,
        place: &PlaceOrder,
    ) -> Result<(), Violation> {
        match answer {
            [
                Answer::NotFound {
                    command_id: command,
                    client_order_id,
                    observed_at,
                },
            ] if *command == command_id
                && *client_order_id == place.client_order_id
                && *observed_at >= self.now =>
            {
                Ok(())
            }
            _ => Err(self.fail(format!(
                "a command the venue has not seen was answered {answer:?}"
            ))),
        }
    }

    /// Asks for a report since the start; `None` if the venue cannot be asked.
    fn report(&mut self) -> Result<Option<Report>, Violation> {
        let request = self.request_id()?;
        let Ok(mut answer) = self.venue.ask(Query::Report {
            request_id: request,
            since: self.setup.start,
        }) else {
            return Ok(None);
        };
        let end = answer.pop();
        let Some(Answer::End {
            request_id,
            rows,
            complete,
            cutoff,
        }) = end
        else {
            return Err(self.fail(format!("a report ended with {end:?}")));
        };
        if request_id != request || !complete || cutoff < self.now {
            return Err(self.fail(format!(
                "the report {request} ended as {request_id}, complete: {complete}, at {cutoff:?}"
            )));
        }
        if u64::try_from(answer.len()) != Ok(rows) {
            return Err(self.fail(format!(
                "the end marker counts {rows} rows, but {} came",
                answer.len()
            )));
        }
        let mut report = Report {
            orders: Vec::new(),
            executions: Vec::new(),
        };
        for row in answer {
            match row {
                Answer::OpenOrder { request_id, .. } if request_id == request => report.orders.push(row),
                Answer::Execution {
                    request_id,
                    execution,
                } if request_id == request => report.executions.push(execution),
                Answer::Holding { request_id } | Answer::Unattributed { request_id }
                    if request_id == request => {}
                other @ (Answer::Fact { .. }
                | Answer::NotFound { .. }
                | Answer::OpenOrder { .. }
                | Answer::Execution { .. }
                | Answer::Holding { .. }
                | Answer::Unattributed { .. }
                | Answer::End { .. }) => {
                    return Err(self.fail(format!("a report holds {other:?}")));
                }
            }
        }
        Ok(Some(report))
    }

    /// The report must hold exactly `open`, each with its quantity and fills, and `made`.
    fn expect_report(
        &self,
        report: &Report,
        open: &[(&PlaceOrder, &Tracker<'_>)],
        made: &[orders::Execution],
    ) -> Result<(), Violation> {
        let wanted_orders = open.iter().all(|(place, tracker)| {
            report.orders.iter().any(|row| {
                matches!(row, Answer::OpenOrder { client_order_id, quantity, filled, phase, .. }
                    if *client_order_id == place.client_order_id
                        && *quantity == place.quantity
                        && *filled == tracker.order().filled()
                        && *phase == place.phase)
            })
        });
        if !wanted_orders || report.orders.len() != open.len() {
            return Err(self.fail(format!(
                "the report lists {:?}, but {} other orders are open",
                report.orders,
                open.len()
            )));
        }
        if report.executions.len() != made.len() || !made.iter().all(|e| report.executions.contains(e)) {
            return Err(self.fail(format!(
                "the report lists the executions {:?}, expected {made:?}",
                report.executions
            )));
        }
        Ok(())
    }
}

/// A place with an unknown outcome: a query answers with facts that agree with those the venue
/// reports when it took effect, and "not found" when it did not.
pub fn unknown_place_is_answered<H: VenueHarness>(setup: &Setup) -> Result<Ran, Violation> {
    const CHECK: &str = "unknown_place_is_answered";
    for applied in [true, false] {
        let mut run = Run::<H>::new(CHECK, setup);
        if !run.arm(Fault::Unknown { applied }) {
            return Ok(Ran::Skipped);
        }
        // Above what the ask shows, so there is a fill and a remainder.
        let quantity = sized(setup, OrderSide::Buy)
            .checked_add(setup.lot)
            .map_err(|e| run.fail(format!("setup: {e}")))?;
        let place = run.place(OrderSide::Buy, quantity, setup.ask)?;
        let outcome = run.venue.send(Command::Place(place.clone()));
        if outcome != CommandOutcome::Unknown {
            return Err(run.fail(format!("a lost reply was answered {outcome:?}")));
        }
        let Some(answer) = run.about(place.command_id, &place) else {
            return Ok(Ran::Skipped);
        };
        if applied {
            let mut asked = Tracker::new(CHECK, setup, &place)?;
            let answered = run.found(answer, place.command_id)?;
            asked.absorb(answered.clone())?;
            run.tick();
            let facts = run.venue.drain();
            run.same_executions(&answered, &facts)?;
            let mut reported = Tracker::new(CHECK, setup, &place)?;
            reported.absorb(facts)?;
            let (asked, reported) = (asked.order(), reported.order());
            if (asked.status(), asked.filled()) != (reported.status(), reported.filled()) {
                return Err(run.fail(format!(
                    "the answer says {:?}, the facts say {:?}",
                    asked.status(),
                    reported.status()
                )));
            }
        } else {
            run.not_found(&answer, place.command_id, &place)?;
            run.advance(Duration::from_secs(60));
            if let Some(fact) = run.venue.drain().first() {
                return Err(run.fail(format!("a command that was not applied reported {fact:?}")));
            }
        }
    }
    Ok(Ran::Passed)
}

/// A cancel with an unknown outcome: the answer confirms it and agrees the order is cancelled
/// when it took effect, and says "not found" when it did not, the order staying open.
pub fn unknown_cancel_is_answered<H: VenueHarness>(setup: &Setup) -> Result<Ran, Violation> {
    const CHECK: &str = "unknown_cancel_is_answered";
    for applied in [true, false] {
        let mut run = Run::<H>::new(CHECK, setup);
        let place = run.place(OrderSide::Buy, setup.lot, setup.bid)?;
        let mut tracker = run.placed(&place)?;
        if !run.arm(Fault::Unknown { applied }) {
            return Ok(Ran::Skipped);
        }
        let cancel = run.cancel_of(&place)?;
        let cancel_id = cancel.command_id;
        tracker.sent(cancel_id);
        let outcome = run.venue.send(Command::Cancel(cancel));
        if outcome != CommandOutcome::Unknown {
            return Err(run.fail(format!("a lost reply was answered {outcome:?}")));
        }
        let Some(answer) = run.about(cancel_id, &place) else {
            return Ok(Ran::Skipped);
        };
        if applied {
            let facts = run.found(answer, cancel_id)?;
            let confirmed = Fact::Order {
                client_order_id: place.client_order_id,
                event: OrderEvent::CommandConfirmed {
                    command_id: cancel_id,
                },
            };
            if !facts.contains(&confirmed) {
                return Err(run.fail(format!("the answer does not confirm the cancel: {facts:?}")));
            }
            let mut asked = Tracker::new(CHECK, setup, &place)?;
            asked.sent(cancel_id);
            asked.absorb(facts.clone())?;
            asked.expect_status(Status::Cancelled)?;
            run.tick();
            let reported = run.venue.drain();
            run.same_executions(&facts, &reported)?;
            tracker.absorb(reported)?;
            tracker.expect_status(Status::Cancelled)?;
        } else {
            run.not_found(&answer, cancel_id, &place)?;
            run.tick();
            tracker.absorb(run.venue.drain())?;
            tracker.expect_status(Status::Working)?;
        }
    }
    Ok(Ran::Passed)
}

/// A command still on its way is answered "not found" and listed by no report, and takes effect
/// later: unless the venue declares that absence is final, "not found" alone proves nothing.
pub fn pending_command_is_not_found<H: VenueHarness>(setup: &Setup) -> Result<Ran, Violation> {
    const CHECK: &str = "pending_command_is_not_found";
    let mut run = Run::<H>::new(CHECK, setup);
    let delay = Duration::from_secs(10);
    if !run.arm(Fault::Late(delay)) {
        return Ok(Ran::Skipped);
    }
    let place = run.place(OrderSide::Buy, setup.lot, setup.bid)?;
    let outcome = run.venue.send(Command::Place(place.clone()));
    if outcome != CommandOutcome::Unknown {
        return Err(run.fail(format!("a command on its way was answered {outcome:?}")));
    }
    let Some(answer) = run.about(place.command_id, &place) else {
        return Ok(Ran::Skipped);
    };
    run.not_found(&answer, place.command_id, &place)?;
    let Some(report) = run.report()? else {
        return Ok(Ran::Skipped);
    };
    run.expect_report(&report, &[], &[])?;
    run.advance(delay);
    let facts = run.venue.drain();
    if facts.is_empty() {
        return Ok(Ran::Passed);
    }
    if run.venue.behaviour().absence_is_final {
        return Err(run.fail("absence is declared final, but a command not found took effect"));
    }
    let mut tracker = Tracker::new(CHECK, setup, &place)?;
    tracker.absorb(facts.clone())?;
    tracker.expect_status(Status::Working)?;
    let Some(answer) = run.about(place.command_id, &place) else {
        return Ok(Ran::Skipped);
    };
    let mut asked = Tracker::new(CHECK, setup, &place)?;
    let answered = run.found(answer, place.command_id)?;
    run.same_executions(&answered, &facts)?;
    asked.absorb(answered)?;
    asked.expect_status(Status::Working)?;
    Ok(Ran::Passed)
}

/// A report lists exactly the open orders and the executions since the time asked for, and its
/// end marker counts them.
pub fn report_lists_open_orders_and_executions<H: VenueHarness>(setup: &Setup) -> Result<Ran, Violation> {
    const CHECK: &str = "report_lists_open_orders_and_executions";
    let mut run = Run::<H>::new(CHECK, setup);
    let Some(empty) = run.report()? else {
        return Ok(Ran::Skipped);
    };
    run.expect_report(&empty, &[], &[])?;

    let resting = run.place(OrderSide::Sell, setup.lot, setup.ask)?;
    let resting_track = run.placed(&resting)?;
    let cancelled = run.place(OrderSide::Buy, setup.lot, setup.bid)?;
    let mut cancelled_track = run.placed(&cancelled)?;
    run.cancelled(&cancelled, &mut cancelled_track)?;
    // One order fills in part, taking all the bid shows.
    let quantity = sized(setup, OrderSide::Sell)
        .checked_add(setup.lot)
        .map_err(|e| run.fail(format!("setup: {e}")))?;
    let partial = run.place(OrderSide::Sell, quantity, setup.bid)?;
    let outcome = run.venue.send(Command::Place(partial.clone()));
    if outcome != CommandOutcome::Success {
        return Err(run.fail(format!("a valid place was answered {outcome:?}")));
    }
    run.tick();
    let facts = run.venue.drain();
    let made: Vec<_> = executions(&facts).into_iter().cloned().collect();
    let mut partial_track = Tracker::new(CHECK, setup, &partial)?;
    partial_track.absorb(facts)?;
    partial_track.expect_status(Status::PartiallyFilled)?;

    let Some(report) = run.report()? else {
        return Ok(Ran::Skipped);
    };
    run.expect_report(
        &report,
        &[(&resting, &resting_track), (&partial, &partial_track)],
        &made,
    )?;
    Ok(Ran::Passed)
}

/// What a dropped link kept from being reported is in the next report.
pub fn report_after_disconnect<H: VenueHarness>(setup: &Setup) -> Result<Ran, Violation> {
    const CHECK: &str = "report_after_disconnect";
    let mut run = Run::<H>::new(CHECK, setup);
    let down = Duration::from_secs(5);
    if !run.arm(Fault::Disconnect(down)) {
        return Ok(Ran::Skipped);
    }
    let place = run.place(OrderSide::Buy, setup.lot, setup.ask)?;
    if run.venue.send(Command::Place(place.clone())) != CommandOutcome::Success {
        return Err(run.fail("the command that drops the link was not taken"));
    }
    run.advance(down);
    run.venue.drain();
    let Some(report) = run.report()? else {
        return Ok(Ran::Skipped);
    };
    match &report.executions[..] {
        [execution]
            if report.orders.is_empty()
                && execution.client_order_id == place.client_order_id
                && execution.fill.quantity == place.quantity =>
        {
            Ok(Ran::Passed)
        }
        _ => Err(run.fail(format!(
            "a fill lost with the link is not what the report lists: {:?} {:?}",
            report.orders, report.executions
        ))),
    }
}

/// Questions beyond the query port's bound wait, and each is still answered under its own id.
pub fn questions_beyond_the_limit_are_answered<H: VenueHarness>(setup: &Setup) -> Result<Ran, Violation> {
    const CHECK: &str = "questions_beyond_the_limit_are_answered";
    const BEYOND: usize = 3;
    let mut run = Run::<H>::new(CHECK, setup);
    let Some(limit) = run.venue.query_limit() else {
        return Ok(Ran::Skipped);
    };
    let mut asked = Vec::new();
    let mut queries = Vec::new();
    for _ in 0..limit.get().saturating_add(BEYOND) {
        let request_id = run.request_id()?;
        asked.push(request_id);
        queries.push(Query::Report {
            request_id,
            since: setup.start,
        });
    }
    let Ok(burst) = run.venue.ask_together(&queries) else {
        return Ok(Ran::Skipped);
    };
    if burst.waiting != BEYOND {
        return Err(run.fail(format!(
            "of {} questions with a bound of {limit}, {} waited",
            queries.len(),
            burst.waiting
        )));
    }
    let mut ended: Vec<_> = burst
        .answers
        .iter()
        .filter_map(|part| match part {
            Answer::End { request_id, .. } => Some(*request_id),
            Answer::Fact { .. }
            | Answer::NotFound { .. }
            | Answer::OpenOrder { .. }
            | Answer::Execution { .. }
            | Answer::Holding { .. }
            | Answer::Unattributed { .. } => None,
        })
        .collect();
    ended.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
    asked.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
    if ended != asked {
        return Err(run.fail(format!(
            "asked {asked:?}, but the reports that ended are {ended:?}"
        )));
    }
    Ok(Ran::Passed)
}

/// Runs every recovery check against fresh venues of type `H`. A check the venue cannot run is
/// named in `skipped`.
pub fn run_recovery<H: VenueHarness>(setup: &Setup) -> Faults {
    let checks: [(&'static str, FaultCheck); 6] = [
        ("unknown_place_is_answered", unknown_place_is_answered::<H>),
        ("unknown_cancel_is_answered", unknown_cancel_is_answered::<H>),
        ("pending_command_is_not_found", pending_command_is_not_found::<H>),
        (
            "report_lists_open_orders_and_executions",
            report_lists_open_orders_and_executions::<H>,
        ),
        ("report_after_disconnect", report_after_disconnect::<H>),
        (
            "questions_beyond_the_limit_are_answered",
            questions_beyond_the_limit_are_answered::<H>,
        ),
    ];
    run_checks(setup, &checks)
}
