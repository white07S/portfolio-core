//! One contract check per scripted fault. Each asks the venue, through
//! [`VenueHarness::inject`], to misbehave in one way on the next command, and judges only what
//! the venue then reports. A venue that cannot be scripted skips every check, and
//! [`run_faults`] names each skip.

use std::time::Duration;

use contracts::{ClientOrderId, ExecutionId, OrderSide, RejectCode};
use money::Quantity;
use orders::{Command, CommandOutcome, Execution, Status};

use crate::checks::Run;
use crate::harness::sized;
use crate::track::Tracker;
use crate::{DuplicateSend, Fact, Fault, Setup, VenueHarness, Violation};

/// What a fault check did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ran {
    Passed,
    /// The venue cannot be scripted, so nothing was tested.
    Skipped,
}

/// The result of [`run_faults`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Faults {
    pub violations: Vec<Violation>,
    /// The checks that did not run because the venue cannot do what they need.
    pub skipped: Vec<&'static str>,
}

impl<H: VenueHarness> Run<'_, H> {
    /// Arms `fault`; `false` if the venue cannot be scripted.
    pub(crate) fn arm(&mut self, fault: Fault) -> bool {
        self.venue.inject(fault).is_ok()
    }

    pub(crate) fn advance(&mut self, by: Duration) {
        self.now = self.now.plus(by);
        self.venue.advance(self.now);
    }

    fn send_place(&mut self, place: &orders::PlaceOrder) -> CommandOutcome {
        self.venue.send(Command::Place(place.clone()))
    }

    /// Arms `fault`, places a buy for `quantity` at the ask, and returns what the venue said
    /// and reported one second later.
    fn crossing(
        &mut self,
        fault: Fault,
        quantity: Quantity,
    ) -> Result<(orders::PlaceOrder, Vec<Fact>), Violation> {
        let place = self.place(OrderSide::Buy, quantity, self.setup.ask)?;
        let outcome = self.send_place(&place);
        if outcome != CommandOutcome::Success {
            return Err(self.fail(format!("a valid place under {fault:?} was answered {outcome:?}")));
        }
        self.tick();
        Ok((place, self.venue.drain()))
    }
}

pub(crate) fn executions(facts: &[Fact]) -> Vec<&Execution> {
    facts
        .iter()
        .filter_map(|fact| match fact {
            Fact::Execution(execution) => Some(execution),
            Fact::Order { .. } | Fact::Fee { .. } | Fact::Session { .. } => None,
        })
        .collect()
}

fn order_of(fact: &Fact) -> Option<ClientOrderId> {
    match fact {
        Fact::Order { client_order_id, .. } => Some(*client_order_id),
        Fact::Execution(execution) => Some(execution.client_order_id),
        Fact::Fee { .. } | Fact::Session { .. } => None,
    }
}

/// `Reject`: the command is refused with the scripted code, definitively: nothing is reported
/// and the order is not working.
pub fn scripted_reject<H: VenueHarness>(setup: &Setup) -> Result<Ran, Violation> {
    let mut run = Run::<H>::new("scripted_reject", setup);
    if !run.arm(Fault::Reject(RejectCode::NotPermitted)) {
        return Ok(Ran::Skipped);
    }
    let place = run.place(OrderSide::Buy, setup.lot, setup.bid)?;
    let outcome = run.send_place(&place);
    if outcome
        != (CommandOutcome::Refused {
            code: RejectCode::NotPermitted,
        })
    {
        return Err(run.fail(format!("a scripted rejection was answered {outcome:?}")));
    }
    run.tick();
    if let Some(fact) = run.venue.drain().first() {
        return Err(run.fail(format!("a refused place left a fact behind: {fact:?}")));
    }
    let cancel = run.cancel_of(&place)?;
    if run.venue.send(Command::Cancel(cancel)) == CommandOutcome::Success {
        return Err(run.fail("a refused place was left working"));
    }
    Ok(Ran::Passed)
}

/// `Unknown`: a lost reply is answered `Unknown`, never `Refused`. When the command took effect
/// its facts follow and a send of the same command id is not a second order; when it did not,
/// nothing follows and the same command id is then taken.
pub fn scripted_unknown<H: VenueHarness>(setup: &Setup) -> Result<Ran, Violation> {
    for applied in [true, false] {
        let mut run = Run::<H>::new("scripted_unknown", setup);
        if !run.arm(Fault::Unknown { applied }) {
            return Ok(Ran::Skipped);
        }
        let place = run.place(OrderSide::Buy, setup.lot, setup.bid)?;
        let mut tracker = Tracker::new(run.check, setup, &place)?;
        let outcome = run.send_place(&place);
        if outcome != CommandOutcome::Unknown {
            return Err(run.fail(format!(
                "a lost reply (applied: {applied}) was answered {outcome:?}"
            )));
        }
        run.tick();
        let facts = run.venue.drain();
        if applied == facts.is_empty() {
            return Err(run.fail(format!(
                "a command that was applied: {applied} reported {} facts",
                facts.len()
            )));
        }
        tracker.absorb(facts)?;
        let again = run.send_place(&place);
        let declared = run.venue.behaviour().duplicate_send;
        let fine = matches!(
            (applied, declared, &again),
            (false, _, CommandOutcome::Success)
                | (true, DuplicateSend::Idempotent, CommandOutcome::Success)
                | (true, DuplicateSend::Refused, CommandOutcome::Refused { .. })
        );
        if !fine {
            return Err(run.fail(format!(
                "after an unknown outcome (applied: {applied}), the same command was answered {again:?}"
            )));
        }
        run.tick();
        tracker.absorb(run.venue.drain())?;
        tracker.expect_status(Status::Working)?;
    }
    Ok(Ran::Passed)
}

/// `Delay`: the facts of a delayed command are not visible until the time has passed, facts of
/// a later command overtake them, and both orders still end consistent.
pub fn scripted_delay<H: VenueHarness>(setup: &Setup) -> Result<Ran, Violation> {
    let mut run = Run::<H>::new("scripted_delay", setup);
    let delay = Duration::from_secs(10);
    if !run.arm(Fault::Delay(delay)) {
        return Ok(Ran::Skipped);
    }
    let slow = run.place(OrderSide::Buy, setup.lot, setup.ask)?;
    let mut slow_track = Tracker::new(run.check, setup, &slow)?;
    let fast = run.place(OrderSide::Buy, setup.lot, setup.bid)?;
    let mut fast_track = Tracker::new(run.check, setup, &fast)?;
    for place in [&slow, &fast] {
        let outcome = run.send_place(place);
        if outcome != CommandOutcome::Success {
            return Err(run.fail(format!("a valid place was answered {outcome:?}")));
        }
    }
    run.tick();
    let early = run.venue.drain();
    if early
        .iter()
        .any(|fact| order_of(fact) == Some(slow.client_order_id))
    {
        return Err(run.fail("a delayed command's facts were visible before their time"));
    }
    if !early
        .iter()
        .any(|fact| order_of(fact) == Some(fast.client_order_id))
    {
        return Err(run.fail("a later command's facts were held back by an earlier delayed one"));
    }
    fast_track.absorb(early)?;
    run.advance(delay);
    slow_track.absorb(run.venue.drain())?;
    slow_track.expect_status(Status::Filled)?;
    fast_track.expect_status(Status::Working)?;
    Ok(Ran::Passed)
}

/// `PartialFills`: an order that could fill at once fills in the listed pieces and still sums
/// to its quantity.
pub fn scripted_partial_fills<H: VenueHarness>(setup: &Setup) -> Result<Ran, Violation> {
    let mut run = Run::<H>::new("scripted_partial_fills", setup);
    if !run.arm(Fault::PartialFills(vec![setup.lot])) {
        return Ok(Ran::Skipped);
    }
    let quantity = sized(setup, OrderSide::Buy);
    if quantity < two_lots(setup)? {
        return Err(run.fail("setup: the ask shows less than two lots, so a fill cannot be split"));
    }
    let (place, facts) = run.crossing(Fault::PartialFills(vec![setup.lot]), quantity)?;
    let first = executions(&facts).first().map(|e| e.fill.quantity);
    if executions(&facts).len() < 2 || first != Some(setup.lot) {
        return Err(run.fail(format!(
            "an order scripted to fill {:?} first reported {:?}",
            setup.lot,
            executions(&facts)
                .iter()
                .map(|e| e.fill.quantity)
                .collect::<Vec<_>>()
        )));
    }
    let mut tracker = Tracker::new(run.check, setup, &place)?;
    tracker.absorb(facts)?;
    tracker.expect_status(Status::Filled)?;
    Ok(Ran::Passed)
}

/// Two lots, the least a fill can be cut in two from.
fn two_lots(setup: &Setup) -> Result<Quantity, Violation> {
    setup
        .lot
        .checked_add(setup.lot)
        .map_err(|e| Violation::new("setup", e.to_string()))
}

/// The two executions a repeated one makes: the first with the order's facts, the second later.
fn repeated<H: VenueHarness>(
    check: &'static str,
    setup: &Setup,
    fault: Fault,
) -> Result<Option<(Execution, Execution)>, Violation> {
    let mut run = Run::<H>::new(check, setup);
    if !run.arm(fault.clone()) {
        return Ok(None);
    }
    let (place, facts) = run.crossing(fault, setup.lot)?;
    let mut tracker = Tracker::new(check, setup, &place)?;
    let [first] = executions(&facts)[..] else {
        return Err(run.fail("the repeat was visible before its time"));
    };
    let first = first.clone();
    tracker.absorb(facts)?;
    tracker.expect_status(Status::Filled)?;
    run.advance(Duration::from_secs(10));
    let later = run.venue.drain();
    let [second] = executions(&later)[..] else {
        return Err(run.fail(format!("expected one repeated execution, saw {later:?}")));
    };
    Ok(Some((first, second.clone())))
}

/// `Duplicate`: an execution is reported again later, identical.
pub fn scripted_duplicate<H: VenueHarness>(setup: &Setup) -> Result<Ran, Violation> {
    let check = "scripted_duplicate";
    let Some((first, second)) = repeated::<H>(check, setup, Fault::Duplicate(Duration::from_secs(5)))? else {
        return Ok(Ran::Skipped);
    };
    if first != second {
        return Err(Violation::new(
            check,
            "the repeated execution differs from the first",
        ));
    }
    Ok(Ran::Passed)
}

/// `Conflict`: an execution id is reused with different contents.
pub fn scripted_conflict<H: VenueHarness>(setup: &Setup) -> Result<Ran, Violation> {
    let check = "scripted_conflict";
    let Some((first, second)) = repeated::<H>(check, setup, Fault::Conflict(Duration::from_secs(5)))? else {
        return Ok(Ran::Skipped);
    };
    if first.fill.execution_id != second.fill.execution_id || first == second {
        return Err(Violation::new(
            check,
            "the second execution must reuse the id with different contents",
        ));
    }
    Ok(Ran::Passed)
}

/// `FeeBeforeFill`: the fee is visible while its execution is not, and the execution it names
/// follows.
pub fn scripted_fee_before_fill<H: VenueHarness>(setup: &Setup) -> Result<Ran, Violation> {
    let mut run = Run::<H>::new("scripted_fee_before_fill", setup);
    let fault = Fault::FeeBeforeFill(Duration::from_secs(2));
    if !run.arm(fault.clone()) {
        return Ok(Ran::Skipped);
    }
    let (place, facts) = run.crossing(fault, setup.lot)?;
    let fee: Vec<ExecutionId> = facts
        .iter()
        .filter_map(|fact| match fact {
            Fact::Fee { execution } => Some(*execution),
            Fact::Order { .. } | Fact::Execution(_) | Fact::Session { .. } => None,
        })
        .collect();
    let [execution] = fee[..] else {
        return Err(run.fail(format!("expected one fee before its execution, saw {facts:?}")));
    };
    if !executions(&facts).is_empty() {
        return Err(run.fail("the execution was visible with its fee"));
    }
    let mut tracker = Tracker::new(run.check, setup, &place)?;
    tracker.absorb(facts)?;
    run.advance(Duration::from_secs(5));
    let later = run.venue.drain();
    if !executions(&later)
        .iter()
        .any(|e| e.fill.execution_id == execution)
    {
        return Err(run.fail("the execution a fee names never followed it"));
    }
    tracker.absorb(later)?;
    tracker.expect_status(Status::Filled)?;
    Ok(Ran::Passed)
}

/// `Disconnect`: the venue reports the link lost and recovered, and what happened while it was
/// down is not reported; afterwards the venue takes orders again.
pub fn scripted_disconnect<H: VenueHarness>(setup: &Setup) -> Result<Ran, Violation> {
    let mut run = Run::<H>::new("scripted_disconnect", setup);
    if !run.arm(Fault::Disconnect(Duration::from_secs(5))) {
        return Ok(Ran::Skipped);
    }
    let place = run.place(OrderSide::Buy, setup.lot, setup.bid)?;
    if run.send_place(&place) != CommandOutcome::Success {
        return Err(run.fail("the command that drops the link was not taken"));
    }
    run.tick();
    let down = run.venue.drain();
    if down != [Fact::Session { connected: false }] {
        return Err(run.fail(format!("expected only the loss of the link, saw {down:?}")));
    }
    run.advance(Duration::from_secs(10));
    let back = run.venue.drain();
    if back != [Fact::Session { connected: true }] {
        return Err(run.fail(format!("expected only the return of the link, saw {back:?}")));
    }
    let next = run.place(OrderSide::Buy, setup.lot, setup.bid)?;
    run.placed(&next)?.expect_status(Status::Working)?;
    Ok(Ran::Passed)
}

/// `CancelRace`: a cancel that loses a race with a fill of the whole order is refused, and the
/// order ends filled, not cancelled: one of the two states, and the answer and facts agree.
pub fn scripted_cancel_race<H: VenueHarness>(setup: &Setup) -> Result<Ran, Violation> {
    let mut run = Run::<H>::new("scripted_cancel_race", setup);
    let place = run.place(OrderSide::Sell, setup.lot, setup.ask)?;
    let mut tracker = run.placed(&place)?;
    tracker.expect_status(Status::Working)?;
    if !run.arm(Fault::CancelRace) {
        return Ok(Ran::Skipped);
    }
    let cancel = run.cancel_of(&place)?;
    tracker.sent(cancel.command_id);
    let outcome = run.venue.send(Command::Cancel(cancel));
    run.tick();
    tracker.absorb(run.venue.drain())?;
    // The fault makes the fill win, so the cancel must lose, and the facts must say the same.
    if !matches!(outcome, CommandOutcome::Refused { .. }) {
        return Err(run.fail(format!(
            "a cancel that lost a scripted race was answered {outcome:?}"
        )));
    }
    tracker.expect_status(Status::Filled)?;
    if tracker.order().filled() != place.quantity.into() {
        return Err(run.fail("the order that won the race did not fill in full"));
    }
    Ok(Ran::Passed)
}

pub(crate) type FaultCheck = fn(&Setup) -> Result<Ran, Violation>;

/// Runs every fault check against fresh venues of type `H`. A venue that cannot be scripted
/// passes with every check named in `skipped`.
pub fn run_faults<H: VenueHarness>(setup: &Setup) -> Faults {
    let checks: [(&'static str, FaultCheck); 9] = [
        ("scripted_reject", scripted_reject::<H>),
        ("scripted_unknown", scripted_unknown::<H>),
        ("scripted_delay", scripted_delay::<H>),
        ("scripted_partial_fills", scripted_partial_fills::<H>),
        ("scripted_duplicate", scripted_duplicate::<H>),
        ("scripted_conflict", scripted_conflict::<H>),
        ("scripted_fee_before_fill", scripted_fee_before_fill::<H>),
        ("scripted_disconnect", scripted_disconnect::<H>),
        ("scripted_cancel_race", scripted_cancel_race::<H>),
    ];
    run_checks(setup, &checks)
}

pub(crate) fn run_checks(setup: &Setup, checks: &[(&'static str, FaultCheck)]) -> Faults {
    let mut out = Faults {
        violations: Vec::new(),
        skipped: Vec::new(),
    };
    for &(name, check) in checks {
        match check(setup) {
            Ok(Ran::Passed) => {}
            Ok(Ran::Skipped) => out.skipped.push(name),
            Err(violation) => out.violations.push(violation),
        }
    }
    out
}
