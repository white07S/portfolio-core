//! The contract functions. Each starts a fresh venue, drives it through the harness and judges
//! only what the venue reported.

use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, OrderSide};
use ids::{InstrumentId, SessionId};
use money::{Price, Quantity};
use orders::{CancelOrder, Command, CommandOutcome, OrderEvent, PlaceOrder, Scope, Status};
use std::time::Duration;

use crate::harness::{sized, touch};
use crate::track::Tracker;
use crate::{DuplicateSend, Fact, Setup, VenueHarness, Violation};

/// A venue under test and the suite's clock, ids and the order being followed.
pub(crate) struct Run<'a, H> {
    pub(crate) check: &'static str,
    pub(crate) setup: &'a Setup,
    pub(crate) venue: H,
    pub(crate) now: Timestamp,
    counter: u32,
}

impl<'a, H: VenueHarness> Run<'a, H> {
    pub(crate) fn new(check: &'static str, setup: &'a Setup) -> Self {
        Self {
            check,
            setup,
            venue: H::start(setup),
            now: setup.start,
            counter: 0,
        }
    }

    pub(crate) fn fail(&self, detail: impl Into<String>) -> Violation {
        Violation::new(self.check, detail.into())
    }

    pub(crate) fn next(&mut self) -> u32 {
        self.counter = self.counter.saturating_add(1);
        self.counter
    }

    pub(crate) fn deadline_ms(&self) -> i64 {
        self.now.plus(Duration::from_secs(3_600)).unix_millis()
    }

    /// Moves time on by one second and gives the venue the chance to act on it.
    pub(crate) fn tick(&mut self) {
        self.now = self.now.plus(Duration::from_secs(1));
        self.venue.advance(self.now);
    }

    pub(crate) fn place(
        &mut self,
        side: OrderSide,
        quantity: Quantity,
        limit: Price,
    ) -> Result<PlaceOrder, Violation> {
        let n = self.next();
        let command_id =
            CommandId::new(format!("cmd-{n}")).map_err(|e| self.fail(format!("suite bug: {e}")))?;
        let client_order_id =
            ClientOrderId::new(format!("ord-{n}")).map_err(|e| self.fail(format!("suite bug: {e}")))?;
        Ok(PlaceOrder::new(
            command_id,
            client_order_id,
            self.setup.scope,
            self.setup.instrument,
            side,
            quantity,
            Some(limit),
            self.setup.phase,
            self.deadline_ms(),
        ))
    }

    pub(crate) fn cancel_of(&mut self, place: &PlaceOrder) -> Result<CancelOrder, Violation> {
        let n = self.next();
        let command_id =
            CommandId::new(format!("cmd-{n}")).map_err(|e| self.fail(format!("suite bug: {e}")))?;
        Ok(CancelOrder::new(
            command_id,
            place.client_order_id,
            self.deadline_ms(),
        ))
    }

    /// Sends a place that the venue must take, lets time pass and follows its facts.
    pub(crate) fn placed(&mut self, place: &PlaceOrder) -> Result<Tracker<'a>, Violation> {
        let mut tracker = Tracker::new(self.check, self.setup, place)?;
        let outcome = self.venue.send(Command::Place(place.clone()));
        if outcome != CommandOutcome::Success {
            return Err(self.fail(format!("a valid place was answered {outcome:?}")));
        }
        self.tick();
        tracker.absorb(self.venue.drain())?;
        Ok(tracker)
    }
}

impl<'a, H: VenueHarness> Run<'a, H> {
    /// Cancels `place`, which must be working, and follows the facts to a cancelled order.
    pub(crate) fn cancelled(
        &mut self,
        place: &PlaceOrder,
        tracker: &mut Tracker<'a>,
    ) -> Result<(), Violation> {
        let cancel = self.cancel_of(place)?;
        let cancel_id = cancel.command_id;
        tracker.sent(cancel_id);
        let outcome = self.venue.send(Command::Cancel(cancel));
        if outcome != CommandOutcome::Success {
            return Err(self.fail(format!("a cancel of a working order was answered {outcome:?}")));
        }
        self.tick();
        let facts = self.venue.drain();
        // The confirmation must name this cancel; the id of another command sent earlier is
        // not a round trip.
        let mut confirmed = false;
        for fact in &facts {
            if let Fact::Order {
                event:
                    OrderEvent::CommandConfirmed { command_id } | OrderEvent::CommandRefused { command_id, .. },
                ..
            } = fact
            {
                if *command_id != cancel_id {
                    return Err(self.fail(format!(
                        "a cancel sent as {} was answered with command id {command_id}",
                        cancel_id
                    )));
                }
                confirmed = true;
            }
        }
        if !confirmed {
            return Err(self.fail(format!("the cancel {} was never confirmed", cancel_id)));
        }
        tracker.absorb(facts)?;
        tracker.expect_status(Status::Cancelled)
    }
}

/// A quantity above what the book shows on the side `side` takes from: it can only partly fill.
fn above_touch(setup: &Setup, side: OrderSide) -> Result<Quantity, Violation> {
    sized(setup, side)
        .checked_add(setup.lot)
        .map_err(|e| Violation::new("setup", e.to_string()))
}

/// A place is acknowledged exactly once, and sending the same command id again is not a second
/// order: the venue answers as its [`crate::Behaviour::duplicate_send`] declares.
pub fn place_acknowledged_once<H: VenueHarness>(setup: &Setup) -> Result<(), Violation> {
    let mut run = Run::<H>::new("place_acknowledged_once", setup);
    // At the bid a buy does not cross, so nothing but the acknowledgement follows.
    let place = run.place(OrderSide::Buy, setup.lot, setup.bid)?;
    let mut tracker = run.placed(&place)?;
    tracker.expect_status(Status::Working)?;

    let again = run.venue.send(Command::Place(place.clone()));
    let declared = run.venue.behaviour().duplicate_send;
    match (declared, &again) {
        (DuplicateSend::Idempotent, CommandOutcome::Success)
        | (DuplicateSend::Refused, CommandOutcome::Refused { .. }) => {}
        _ => {
            return Err(run.fail(format!(
                "declared {declared:?}, but a second send was answered {again:?}"
            )));
        }
    }
    run.tick();
    // A repeated acknowledgement or a second order is a fact the lifecycle rejects.
    tracker.absorb(run.venue.drain())?;
    tracker.expect_status(Status::Working)
}

/// Client order id and command id come back as sent, on every fact that carries them.
pub fn ids_round_trip<H: VenueHarness>(setup: &Setup) -> Result<(), Violation> {
    let mut run = Run::<H>::new("ids_round_trip", setup);
    let place = run.place(OrderSide::Buy, setup.lot, setup.bid)?;
    let mut tracker = run.placed(&place)?;
    run.cancelled(&place, &mut tracker)
}

/// An order that fills completely has fills that sum to its quantity: none above it, ids unique,
/// each for this order and instrument.
pub fn fills_sum_to_quantity<H: VenueHarness>(setup: &Setup) -> Result<(), Violation> {
    for side in [OrderSide::Buy, OrderSide::Sell] {
        let mut run = Run::<H>::new("fills_sum_to_quantity", setup);
        let place = run.place(side, setup.lot, touch(setup, side))?;
        let tracker = run.placed(&place)?;
        tracker.expect_status(Status::Filled)?;
        if tracker.order().filled() != place.quantity.into() {
            return Err(run.fail(format!(
                "the fills of a filled {side:?} order do not sum to its quantity"
            )));
        }
    }
    Ok(())
}

/// A partly filled order that is then cancelled sums to less than its quantity.
pub fn partial_fill_then_cancel<H: VenueHarness>(setup: &Setup) -> Result<(), Violation> {
    let mut run = Run::<H>::new("partial_fill_then_cancel", setup);
    let place = run.place(OrderSide::Buy, above_touch(setup, OrderSide::Buy)?, setup.ask)?;
    let mut tracker = run.placed(&place)?;
    tracker.expect_status(Status::PartiallyFilled)?;
    run.cancelled(&place, &mut tracker)?;
    if tracker.order().filled() >= place.quantity.into() {
        return Err(run.fail("the fills of a partly filled, then cancelled order reach its quantity"));
    }
    Ok(())
}

/// A buy never fills above its limit and a sell never below it (judged on every fill of every
/// check); an order that does not cross does not fill, and one that crosses does.
pub fn limit_price_respected<H: VenueHarness>(setup: &Setup) -> Result<(), Violation> {
    for side in [OrderSide::Buy, OrderSide::Sell] {
        let resting_limit = match side {
            OrderSide::Buy => setup.bid,
            OrderSide::Sell => setup.ask,
        };
        let mut run = Run::<H>::new("limit_price_respected", setup);
        let resting = run.place(side, setup.lot, resting_limit)?;
        let tracker = run.placed(&resting)?;
        if tracker.order().fill_count() != 0 {
            return Err(run.fail(format!(
                "a {side:?} order at its own side of the market was filled"
            )));
        }

        let crossing = run.place(side, setup.lot, touch(setup, side))?;
        let tracker = run.placed(&crossing)?;
        if tracker.order().fill_count() == 0 {
            return Err(run.fail(format!("a {side:?} order limited at the touch did not fill")));
        }
    }
    Ok(())
}

/// A cancel of a working order is acknowledged and nothing fills afterwards.
pub fn cancel_working_order<H: VenueHarness>(setup: &Setup) -> Result<(), Violation> {
    let mut run = Run::<H>::new("cancel_working_order", setup);
    let place = run.place(OrderSide::Sell, setup.lot, setup.ask)?;
    let mut tracker = run.placed(&place)?;
    tracker.expect_status(Status::Working)?;
    run.cancelled(&place, &mut tracker)?;
    run.tick();
    tracker.absorb(run.venue.drain())?;
    if tracker.order().fill_count() != 0 {
        return Err(run.fail("a cancelled, unfilled order was filled later"));
    }
    Ok(())
}

/// A refusal is definitive and leaves nothing working: a cancel of an order the venue does not
/// know, and a cancel of an order that has already filled, are refused and add no order or fill.
pub fn refusal_is_definitive<H: VenueHarness>(setup: &Setup) -> Result<(), Violation> {
    let mut run = Run::<H>::new("refusal_is_definitive", setup);
    let unknown = run.place(OrderSide::Buy, setup.lot, setup.bid)?;
    let cancel = run.cancel_of(&unknown)?;
    let outcome = run.venue.send(Command::Cancel(cancel));
    if !matches!(outcome, CommandOutcome::Refused { .. }) {
        return Err(run.fail(format!("a cancel of an unknown order was answered {outcome:?}")));
    }
    run.tick();
    if let Some(fact) = run.venue.drain().first() {
        return Err(run.fail(format!("a refused cancel left a fact behind: {fact:?}")));
    }

    refused_place_leaves_nothing::<H>(setup)?;

    let mut run = Run::<H>::new("refusal_is_definitive", setup);
    let place = run.place(OrderSide::Buy, setup.lot, setup.ask)?;
    let mut tracker = run.placed(&place)?;
    tracker.expect_status(Status::Filled)?;
    let cancel = run.cancel_of(&place)?;
    tracker.sent(cancel.command_id);
    let outcome = run.venue.send(Command::Cancel(cancel));
    if !matches!(outcome, CommandOutcome::Refused { .. }) {
        return Err(run.fail(format!("a cancel of a filled order was answered {outcome:?}")));
    }
    run.tick();
    for fact in run.venue.drain() {
        if !matches!(
            &fact,
            Fact::Order {
                event: OrderEvent::CommandRefused { .. },
                ..
            }
        ) {
            return Err(run.fail(format!("a refused cancel changed the order: {fact:?}")));
        }
    }
    tracker.expect_status(Status::Filled)
}

/// A place the venue must refuse leaves nothing behind: it is refused outright, or rejected with
/// no fill, and nothing is left working. The case that always exists is a place for a phase of
/// another session than the one the venue was started for; a place below the lot is added where
/// half a lot can be written. A case that cannot be built fails the check; it never passes it.
fn refused_place_leaves_nothing<H: VenueHarness>(setup: &Setup) -> Result<(), Violation> {
    let mut run = Run::<H>::new("refusal_is_definitive", setup);
    let mut foreign = run.place(OrderSide::Buy, setup.lot, touch(setup, OrderSide::Buy))?;
    let other_session = setup
        .phase
        .session
        .get()
        .checked_add(1)
        .ok_or_else(|| run.fail("suite bug: no session number other than the setup's"))?;
    foreign.phase.session = SessionId::new(other_session);
    refused_place_case::<H>(
        "refusal_is_definitive",
        setup,
        foreign,
        "a place for another session",
    )?;

    let half = Quantity::from_decimal(
        setup
            .lot
            .to_decimal()
            .checked_div(rust_decimal::Decimal::TWO)
            .unwrap_or_default(),
    );
    if let Ok(small) = half
        && small < setup.lot
        && !small.to_decimal().is_zero()
    {
        let mut run = Run::<H>::new("refusal_is_definitive", setup);
        let place = run.place(OrderSide::Buy, small, touch(setup, OrderSide::Buy))?;
        refused_place_case::<H>("refusal_is_definitive", setup, place, "a place below the lot")?;
    }
    Ok(())
}

fn refused_place_case<H: VenueHarness>(
    check: &'static str,
    setup: &Setup,
    place: PlaceOrder,
    what: &str,
) -> Result<(), Violation> {
    let mut run = Run::<H>::new(check, setup);
    let mut tracker = Tracker::new(run.check, setup, &place)?;
    let outcome = run.venue.send(Command::Place(place.clone()));
    run.tick();
    let facts = run.venue.drain();
    match outcome {
        CommandOutcome::Refused { .. } => {
            if let Some(fact) = facts.first() {
                return Err(run.fail(format!("{what} was refused but left a fact behind: {fact:?}")));
            }
        }
        CommandOutcome::Success => {
            tracker.absorb(facts)?;
            tracker.expect_status(Status::Rejected)?;
        }
        other => return Err(run.fail(format!("{what} was answered {other:?}"))),
    }
    // Whatever the answer, nothing is working and nothing fills later.
    let cancel = run.cancel_of(&place)?;
    if matches!(run.venue.send(Command::Cancel(cancel)), CommandOutcome::Success) {
        return Err(run.fail(format!(
            "a cancel of a refused place was accepted: {what} was left working"
        )));
    }
    run.tick();
    for fact in run.venue.drain() {
        if matches!(fact, Fact::Execution(_)) {
            return Err(run.fail(format!("{what} was filled")));
        }
    }
    if tracker.order().fill_count() != 0 {
        return Err(run.fail(format!("{what} has fills")));
    }
    Ok(())
}

/// A place for another venue, account or instrument than the venue serves is refused: a venue
/// takes both from the place and never replaces them with its own.
pub fn foreign_place_is_refused<H: VenueHarness>(setup: &Setup) -> Result<(), Violation> {
    const CHECK: &str = "foreign_place_is_refused";
    let bug = |e: ids::InvalidId| Violation::new(CHECK, format!("suite bug: {e}"));
    // Two names each, so that one of them is not the setup's own.
    let other = |own: &str, first: &'static str, second: &'static str| {
        if own == first { second } else { first }
    };
    let venue = setup.scope.venue();
    let account = setup.scope.account();
    let foreign_venue = Scope::new(
        other(venue.as_str(), "other-venue", "another-venue"),
        account.as_str(),
    )
    .map_err(bug)?;
    let foreign_account = Scope::new(
        venue.as_str(),
        other(account.as_str(), "OTHER-ACCOUNT", "ANOTHER-ACCOUNT"),
    )
    .map_err(bug)?;
    let foreign_instrument =
        InstrumentId::new(other(setup.instrument.as_str(), "OTHER", "ANOTHER")).map_err(bug)?;

    for (scope, instrument, what) in [
        (foreign_venue, setup.instrument, "a place for another venue"),
        (foreign_account, setup.instrument, "a place for another account"),
        (setup.scope, foreign_instrument, "a place for another instrument"),
    ] {
        let mut run = Run::<H>::new(CHECK, setup);
        let mut place = run.place(OrderSide::Buy, setup.lot, touch(setup, OrderSide::Buy))?;
        place.scope = scope;
        place.instrument = instrument;
        refused_place_case::<H>(CHECK, setup, place, what)?;
    }
    Ok(())
}

type Check = fn(&Setup) -> Result<(), Violation>;

/// Runs every check against a fresh venue of type `H` and returns all violations. An empty
/// result means the venue honours the contract it declares.
pub fn run_all<H: VenueHarness>(setup: &Setup) -> Vec<Violation> {
    let checks: [Check; 8] = [
        place_acknowledged_once::<H>,
        ids_round_trip::<H>,
        fills_sum_to_quantity::<H>,
        partial_fill_then_cancel::<H>,
        limit_price_respected::<H>,
        cancel_working_order::<H>,
        refusal_is_definitive::<H>,
        foreign_place_is_refused::<H>,
    ];
    checks.iter().filter_map(|check| check(setup).err()).collect()
}
