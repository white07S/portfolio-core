#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "tests fail by panicking and use small invented numbers"
)]

//! The suite against a minimal in-memory venue, and against the same venue with one deliberate
//! flaw at a time, to show that each check can fail. The simulator in `sim-venue` passes the suite
//! as a venue; the flawed variants here stay, since only they show that each check can fail.

use clock::Timestamp;
use contracts::{ClientOrderId, ExecutionId, OrderSide, RejectCode};
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId};
use money::{Currency, Price, Quantity};
use orders::{Command, CommandOutcome, Execution, Fill, OrderEvent, Scope};
use rust_decimal::Decimal;
use venue_contract::{Behaviour, DuplicateSend, Fact, Setup, VenueHarness, run_all, run_faults};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flaw {
    None,
    /// Fills one lot more than the order's quantity.
    Overfills,
    /// Buys fill one price step above the ask, past a limit set at the ask.
    BreaksLimit,
    /// The acknowledgement carries another client order id.
    ChangesId,
    /// A repeated place is a second order.
    SecondOrderOnRepeat,
    /// A cancel of a filled order is accepted.
    CancelsFilled,
    /// Every execution is reported twice.
    RepeatsExecution,
    /// A cancel is confirmed with the id of the earlier place command.
    ConfirmsWrongCommand,
    /// A place below the lot is refused, yet the order is kept working.
    KeepsRefusedPlace,
    /// A place for another venue, account or instrument is taken as the fake's own.
    TakesForeignPlace,
}

struct Order {
    id: ClientOrderId,
    side: OrderSide,
    left: Quantity,
    limit: Option<Price>,
    working: bool,
}

struct Fake {
    setup: Setup,
    flaw: Flaw,
    orders: Vec<Order>,
    sent: Vec<contracts::CommandId>,
    facts: Vec<Fact>,
    executions: u32,
    now: Timestamp,
}

impl Fake {
    fn flawed(setup: &Setup, flaw: Flaw) -> Self {
        Self {
            setup: setup.clone(),
            flaw,
            orders: Vec::new(),
            sent: Vec::new(),
            facts: Vec::new(),
            executions: 0,
            now: setup.start,
        }
    }

    fn event(&mut self, id: ClientOrderId, event: OrderEvent) {
        self.facts.push(Fact::Order {
            client_order_id: id,
            event,
        });
    }

    fn place(&mut self, place: orders::PlaceOrder) {
        let acked = if self.flaw == Flaw::ChangesId {
            ClientOrderId::new("other").unwrap()
        } else {
            place.client_order_id
        };
        self.event(acked, OrderEvent::Acknowledged);
        self.orders.push(Order {
            id: place.client_order_id,
            side: place.side,
            left: place.quantity,
            limit: place.limit_price,
            working: true,
        });
        let index = self.orders.len() - 1;
        self.cross(index);
    }

    /// Fills against the shown size at the touch when the limit allows it.
    fn cross(&mut self, index: usize) {
        let (side, limit, left, id) = {
            let o = &self.orders[index];
            (o.side, o.limit, o.left, o.id)
        };
        let (touch, shown) = match side {
            OrderSide::Buy => (self.setup.ask, self.setup.ask_size),
            OrderSide::Sell => (self.setup.bid, self.setup.bid_size),
        };
        let crosses = limit.is_none_or(|l| match side {
            OrderSide::Buy => l >= touch,
            OrderSide::Sell => l <= touch,
        });
        if !crosses {
            return;
        }
        let mut quantity = left.min(shown);
        if self.flaw == Flaw::Overfills {
            quantity = quantity.checked_add(self.setup.lot).unwrap();
        }
        let price = if self.flaw == Flaw::BreaksLimit && side == OrderSide::Buy {
            touch
                .checked_add(Price::from_decimal(Decimal::new(1, 2)).unwrap())
                .unwrap()
        } else {
            touch
        };
        self.executions += 1;
        let execution = Execution {
            scope: self.setup.scope,
            instrument: self.setup.instrument,
            client_order_id: id,
            side,
            fill: Fill {
                execution_id: ExecutionId::new(format!("exec-{}", self.executions)).unwrap(),
                quantity,
                price,
                executed_at: self.now,
            },
            currency: self.setup.currency,
        };
        self.facts.push(Fact::Execution(execution.clone()));
        if self.flaw == Flaw::RepeatsExecution {
            self.facts.push(Fact::Execution(execution));
        }
        let rest = left.to_decimal() - quantity.to_decimal();
        let order = &mut self.orders[index];
        match Quantity::from_decimal(rest) {
            Ok(rest) => order.left = rest,
            Err(_) => order.working = false,
        }
    }
}

impl VenueHarness for Fake {
    fn start(setup: &Setup) -> Self {
        Self::flawed(setup, Flaw::None)
    }

    fn behaviour(&self) -> Behaviour {
        Behaviour::new(if self.flaw == Flaw::SecondOrderOnRepeat {
            DuplicateSend::Idempotent
        } else {
            DuplicateSend::Refused
        })
    }

    fn send(&mut self, command: Command) -> CommandOutcome {
        let repeated = self.sent.contains(command.command_id());
        self.sent.push(*command.command_id());
        match command {
            Command::Place(place) => {
                if repeated && self.flaw != Flaw::SecondOrderOnRepeat {
                    return CommandOutcome::Refused {
                        code: RejectCode::Other,
                    };
                }
                let foreign = place.scope != self.setup.scope || place.instrument != self.setup.instrument;
                if foreign && self.flaw != Flaw::TakesForeignPlace {
                    return CommandOutcome::Refused {
                        code: RejectCode::NotPermitted,
                    };
                }
                if place.quantity < self.setup.lot || place.phase != self.setup.phase {
                    if self.flaw == Flaw::KeepsRefusedPlace {
                        self.place(place);
                    }
                    return CommandOutcome::Refused {
                        code: RejectCode::Other,
                    };
                }
                self.place(place);
                CommandOutcome::Success
            }
            Command::Cancel(cancel) => {
                let Some(order) = self.orders.iter_mut().find(|o| o.id == cancel.client_order_id) else {
                    return CommandOutcome::Refused {
                        code: RejectCode::UnknownOrder,
                    };
                };
                if !order.working && self.flaw != Flaw::CancelsFilled {
                    return CommandOutcome::Refused {
                        code: RejectCode::TooLate,
                    };
                }
                order.working = false;
                let id = order.id;
                self.event(id, OrderEvent::Cancelled);
                self.event(
                    id,
                    OrderEvent::CommandConfirmed {
                        command_id: if self.flaw == Flaw::ConfirmsWrongCommand {
                            self.sent[0]
                        } else {
                            cancel.command_id
                        },
                    },
                );
                CommandOutcome::Success
            }
            Command::Modify(_) => CommandOutcome::Refused {
                code: RejectCode::NotPermitted,
            },
        }
    }

    fn advance(&mut self, to: Timestamp) {
        self.now = to;
    }

    fn drain(&mut self) -> Vec<Fact> {
        std::mem::take(&mut self.facts)
    }
}

/// A repeated place with `SecondOrderOnRepeat` is declared idempotent, so the fake answers
/// `Success` and acknowledges again, the second order the suite must catch.
fn setup() -> Setup {
    setup_with_lot(Decimal::new(1, 0))
}

fn setup_with_lot(lot: Decimal) -> Setup {
    let usd = Currency::new("USD", 2).unwrap();
    let price = |hundredths: i64| Price::from_decimal(Decimal::new(hundredths, 2)).unwrap();
    let qty = |n: i64| Quantity::from_decimal(Decimal::new(n, 0)).unwrap();
    Setup::new(
        Scope::new("example-venue", "ACC-0001").unwrap(),
        InstrumentId::new("EXAMPLE").unwrap(),
        usd,
        PhaseId {
            session: SessionId::new(1),
            occurrence: 1,
            phase: ExecutionPhase::Continuous,
        },
        Timestamp::from_unix_millis(1_700_000_000_000),
        (price(2500), qty(5)),
        (price(2501), qty(3)),
        Quantity::from_decimal(lot).unwrap(),
    )
    .unwrap()
}

struct Flawed<const F: u8>(Fake);

macro_rules! flawed_harness {
    ($($n:literal => $flaw:expr),* $(,)?) => {$(
        impl VenueHarness for Flawed<$n> {
            fn start(setup: &Setup) -> Self { Self(Fake::flawed(setup, $flaw)) }
            fn behaviour(&self) -> Behaviour { self.0.behaviour() }
            fn send(&mut self, command: Command) -> CommandOutcome { self.0.send(command) }
            fn advance(&mut self, to: Timestamp) { self.0.advance(to) }
            fn drain(&mut self) -> Vec<Fact> { self.0.drain() }
        }
    )*};
}

flawed_harness! {
    1 => Flaw::Overfills,
    2 => Flaw::BreaksLimit,
    3 => Flaw::ChangesId,
    4 => Flaw::SecondOrderOnRepeat,
    5 => Flaw::CancelsFilled,
    6 => Flaw::RepeatsExecution,
    7 => Flaw::ConfirmsWrongCommand,
    8 => Flaw::KeepsRefusedPlace,
    9 => Flaw::TakesForeignPlace,
}

fn failed_checks<H: VenueHarness>() -> Vec<&'static str> {
    run_all::<H>(&setup()).into_iter().map(|v| v.check).collect()
}

#[test]
fn a_correct_venue_passes_every_check() {
    assert_eq!(run_all::<Fake>(&setup()), []);
}

#[test]
fn overfilling_fails_the_fill_checks() {
    let failed = failed_checks::<Flawed<1>>();
    assert!(failed.contains(&"fills_sum_to_quantity"), "{failed:?}");
}

#[test]
fn a_fill_past_the_limit_fails_the_limit_check() {
    let failed = failed_checks::<Flawed<2>>();
    assert!(failed.contains(&"limit_price_respected"), "{failed:?}");
}

#[test]
fn a_changed_client_order_id_fails_the_id_check() {
    let failed = failed_checks::<Flawed<3>>();
    assert!(failed.contains(&"ids_round_trip"), "{failed:?}");
}

#[test]
fn a_second_order_on_a_repeated_send_fails() {
    let failed = failed_checks::<Flawed<4>>();
    assert!(failed.contains(&"place_acknowledged_once"), "{failed:?}");
}

#[test]
fn cancelling_a_filled_order_fails_the_refusal_check() {
    let failed = failed_checks::<Flawed<5>>();
    assert!(failed.contains(&"refusal_is_definitive"), "{failed:?}");
}

#[test]
fn a_repeated_execution_fails_the_fill_checks() {
    let failed = failed_checks::<Flawed<6>>();
    assert!(failed.contains(&"fills_sum_to_quantity"), "{failed:?}");
}

#[test]
fn a_cancel_confirmed_with_another_command_id_fails_the_id_check() {
    let failed = failed_checks::<Flawed<7>>();
    assert!(failed.contains(&"ids_round_trip"), "{failed:?}");
}

#[test]
fn a_refused_place_left_working_fails_the_refusal_check() {
    let failed = failed_checks::<Flawed<8>>();
    assert!(failed.contains(&"refusal_is_definitive"), "{failed:?}");
}

#[test]
fn a_venue_that_takes_a_foreign_place_fails_that_check_only() {
    assert_eq!(failed_checks::<Flawed<9>>(), ["foreign_place_is_refused"]);
}

/// With the smallest lot the setup accepts, half a lot may not be writable; the refusal check
/// must still exercise a place refusal, through the foreign-session place.
#[test]
fn the_refusal_check_exercises_a_place_refusal_with_the_smallest_lot() {
    let smallest = Decimal::new(1, 9);
    let setup = setup_with_lot(smallest);
    assert_eq!(run_all::<Fake>(&setup), []);
    let failed: Vec<_> = run_all::<Flawed<8>>(&setup)
        .into_iter()
        .map(|v| v.check)
        .collect();
    assert!(failed.contains(&"refusal_is_definitive"), "{failed:?}");
}

#[test]
fn a_venue_that_cannot_be_scripted_skips_every_fault_check_and_names_them() {
    let faults = run_faults::<Fake>(&setup_with_lot(Decimal::ONE));
    assert_eq!(faults.violations, []);
    assert_eq!(faults.skipped.len(), 9, "{:?}", faults.skipped);
    assert!(faults.skipped.contains(&"scripted_cancel_race"));
}
