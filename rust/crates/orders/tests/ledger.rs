#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "tests fail by panicking and use small invented numbers"
)]

//! The execution ledger through its public API, with invented ids. Times are in seconds.

use std::collections::BTreeMap;
use std::time::Duration;

use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use ids::InstrumentId;
use money::{Currency, Price, Quantity};
use orders::{
    Admission, Applied, Booking, Execution, ExecutionLedger, Fill, FillBook, FillRefused, InvalidLedger,
    InvalidReason, LedgerError, Order, PlaceOrder, Scope,
};
use proptest::prelude::*;
use rust_decimal::Decimal;

const HORIZON: i64 = 10;

fn at(seconds: i64) -> Timestamp {
    Timestamp::from_unix_millis(seconds * 1_000)
}

fn ledger(capacity: usize) -> ExecutionLedger {
    ExecutionLedger::new(capacity, Duration::from_secs(HORIZON.unsigned_abs())).unwrap()
}

fn scope() -> Scope {
    Scope::new("example-venue", "ACC-0001").unwrap()
}

fn execution(id: &str, executed: i64) -> Execution {
    Execution {
        scope: scope(),
        instrument: InstrumentId::new("EXAMPLE").unwrap(),
        client_order_id: ClientOrderId::new("ord-1").unwrap(),
        side: OrderSide::Buy,
        fill: Fill {
            execution_id: ExecutionId::new(id).unwrap(),
            quantity: Quantity::from_decimal(Decimal::ONE).unwrap(),
            price: Price::from_decimal(Decimal::ONE).unwrap(),
            executed_at: at(executed),
        },
        currency: Currency::new("USD", 2).unwrap(),
    }
}

fn order() -> Order {
    Order::new(&PlaceOrder::new(
        CommandId::new("cmd-1").unwrap(),
        ClientOrderId::new("ord-1").unwrap(),
        OrderSide::Buy,
        Quantity::from_decimal(Decimal::TEN).unwrap(),
        None,
        1_000,
    ))
}

/// A book that counts the fills it took, or refuses them all.
#[derive(Default)]
struct Count {
    booked: usize,
    closed: bool,
}

#[derive(Debug, PartialEq, thiserror::Error)]
#[error("closed")]
struct Closed;

impl FillBook for Count {
    type Error = Closed;
    fn book(&mut self, _: Booking<'_>) -> Result<(), Closed> {
        if self.closed {
            return Err(Closed);
        }
        self.booked += 1;
        Ok(())
    }
}

fn commit(ledger: &mut ExecutionLedger, execution: Execution, now: i64) {
    let Admission::New(new) = ledger.admit(execution, at(now)).unwrap() else {
        panic!("expected a new execution")
    };
    new.apply(&mut order(), &mut Count::default()).unwrap();
}

#[test]
fn a_duplicate_yields_nothing_and_other_contents_conflict() {
    let mut ledger = ledger(4);
    commit(&mut ledger, execution("e1", 0), 0);
    let before = ledger.clone();
    assert!(matches!(
        ledger.admit(execution("e1", 0), at(0)),
        Ok(Admission::Duplicate)
    ));
    let mut changed = execution("e1", 0);
    changed.instrument = InstrumentId::new("OTHER").unwrap();
    assert_eq!(
        ledger.admit(changed, at(0)).unwrap_err(),
        LedgerError::Conflict {
            held: Box::new(execution("e1", 0))
        }
    );
    assert_eq!(ledger, before);
    // The key includes venue and account.
    for other in [("other-venue", "ACC-0001"), ("example-venue", "ACC-0002")] {
        let mut elsewhere = execution("e1", 0);
        elsewhere.scope = Scope::new(other.0, other.1).unwrap();
        commit(&mut ledger, elsewhere, 0);
    }
    assert_eq!(ledger.len(), 3);
}

fn present(
    ledger: &mut ExecutionLedger,
    order: &mut Order,
    book: &mut Count,
    execution: Execution,
) -> Result<Applied, FillRefused<Closed>> {
    let Admission::New(new) = ledger.admit(execution, at(0)).unwrap() else {
        panic!("expected a new execution")
    };
    new.apply(order, book)
}

#[test]
fn a_refusal_by_either_side_changes_nothing_and_leaves_the_id_new() {
    let (mut ledger, mut live, mut book) = (ledger(1), order(), Count::default());
    let mut other = execution("e1", 0);
    other.client_order_id = ClientOrderId::new("ord-2").unwrap();
    // Presented again, it is refused again, not reported as a duplicate.
    for _ in 0..2 {
        assert_eq!(
            present(&mut ledger, &mut live, &mut book, other.clone()),
            Err(FillRefused::Order(InvalidReason::OtherOrder))
        );
    }
    // The order accepts (as the last step shows) and the book refuses.
    book.closed = true;
    assert_eq!(
        present(&mut ledger, &mut live, &mut book, execution("e1", 0)),
        Err(FillRefused::Book(Closed))
    );
    assert_eq!(live, order());
    assert_eq!(book.booked, 0);
    assert!(ledger.is_empty());

    book.closed = false;
    assert_eq!(
        present(&mut ledger, &mut live, &mut book, execution("e1", 0)),
        Ok(Applied::Changed)
    );
    assert_eq!((live.fills().len(), book.booked, ledger.len()), (1, 1, 1));
}

#[test]
fn a_fill_older_than_the_horizon_is_refused() {
    let mut ledger = ledger(4);
    commit(&mut ledger, execution("edge", 0), HORIZON);
    assert_eq!(
        ledger.admit(execution("old", 0), at(HORIZON + 1)).unwrap_err(),
        LedgerError::TooOld
    );
    // Its entry is gone, and an earlier `now` does not make it acceptable again.
    assert!(ledger.is_empty());
    assert_eq!(
        ledger.admit(execution("edge", 0), at(0)).unwrap_err(),
        LedgerError::TooOld
    );
}

#[test]
fn a_full_ledger_refuses_until_something_is_old_enough() {
    let mut ledger = ledger(2);
    commit(&mut ledger, execution("e1", 0), 0);
    commit(&mut ledger, execution("e2", 5), 5);
    assert_eq!(
        ledger.admit(execution("e3", HORIZON), at(HORIZON)).unwrap_err(),
        LedgerError::Full
    );
    assert_eq!(ledger.len(), 2);
    assert!(matches!(
        ledger.admit(execution("e1", 0), at(HORIZON)),
        Ok(Admission::Duplicate)
    ));
    commit(&mut ledger, execution("e3", HORIZON), HORIZON + 1);
    assert_eq!(ledger.get(&scope(), &ExecutionId::new("e1").unwrap()), None);
    assert_eq!(ledger.len(), 2);
}

#[test]
fn restore_refuses_what_it_cannot_hold() {
    let mut conflicting = execution("e1", 0);
    conflicting.side = OrderSide::Sell;
    let mut restored = ledger(2);
    assert!(matches!(
        restored.restore(at(0), [execution("e1", 0), conflicting]),
        Err(LedgerError::Conflict { .. })
    ));
    let three = ["e1", "e2", "e3"].map(|id| execution(id, 0));
    assert_eq!(restored.restore(at(0), three), Err(LedgerError::Full));
    assert_eq!(restored, ledger(2));
    assert_eq!(
        ExecutionLedger::new(0, Duration::from_secs(1)),
        Err(InvalidLedger::ZeroCapacity)
    );
    assert_eq!(
        ExecutionLedger::new(usize::MAX, Duration::from_secs(1)),
        Err(InvalidLedger::CapacityTooLarge)
    );
    assert_eq!(
        ExecutionLedger::new(1, Duration::ZERO),
        Err(InvalidLedger::ZeroHorizon)
    );
}

/// An order that has had one fill, so that its own storage is in place.
fn filled_once() -> Order {
    let mut order = order();
    let mut ledger = ledger(1);
    let Admission::New(new) = ledger.admit(execution("first", 0), at(0)).unwrap() else {
        panic!("expected a new execution")
    };
    new.apply(&mut order, &mut Count::default()).unwrap();
    order
}

#[test]
fn applying_an_execution_and_meeting_a_duplicate_allocate_nothing() {
    const CAPACITY: i64 = 64;
    const STEPS: usize = 2_000;
    let mut live = ledger(usize::try_from(CAPACITY).unwrap());
    // A restored ledger must keep the room it reserved.
    live.restore(at(0), [execution("restored", 0)]).unwrap();
    let mut book = Count::default();
    // Far more executions than the capacity, so entries are dropped and their room reused.
    let per_second = CAPACITY / (HORIZON + 1);
    for (step, now) in (0..STEPS).zip((0i64..).flat_map(|s| (0..per_second).map(move |_| s))) {
        let new = execution(&format!("e{step}"), now);
        let again = new.clone();
        let mut order = filled_once();
        let allocated = allocation_counter::measure(|| {
            let Admission::New(new) = live.admit(new, at(now)).unwrap() else {
                panic!("expected a new execution")
            };
            new.apply(&mut order, &mut book).unwrap();
            assert!(matches!(live.admit(again, at(now)), Ok(Admission::Duplicate)));
        });
        assert_eq!(allocated.count_total, 0, "step {step}");
    }
    assert_eq!(book.booked, STEPS);
}

proptest! {
    #[test]
    fn young_entries_are_never_dropped_and_a_restore_gives_the_same_state(
        // (id, how far `now` moves, how long before `now` it was executed)
        steps in prop::collection::vec((0u8..12, -3i64..6, 0i64..15), 1..60),
        capacity in 1usize..6,
    ) {
        let mut live = ledger(capacity);
        let mut accepted = BTreeMap::new();
        let mut journal = Vec::new();
        let (mut now, mut latest) = (0i64, 0i64);
        for (id, advance, age) in steps {
            now += advance;
            latest = latest.max(now);
            // A repeated id is a redelivery of what was accepted.
            let executed = accepted.get(&id).copied().unwrap_or(now - age);
            if let Ok(Admission::New(new)) = live.admit(execution(&id.to_string(), executed), at(now)) {
                new.apply(&mut order(), &mut Count::default()).unwrap();
                prop_assert!(!accepted.contains_key(&id), "a redelivery was accepted again");
                accepted.insert(id, executed);
                journal.push(execution(&id.to_string(), executed));
            }
            for (id, executed) in &accepted {
                if latest - executed <= HORIZON {
                    let id = ExecutionId::new(id.to_string()).unwrap();
                    prop_assert!(live.get(&scope(), &id).is_some());
                }
            }
            prop_assert!(live.len() <= capacity);
        }
        // Bring the live ledger to `latest`, then compare with one restored at it.
        let _ = live.admit(execution("probe", latest), at(latest));
        let mut restored = ledger(capacity);
        restored.restore(at(latest), journal).unwrap();
        prop_assert_eq!(restored, live);
    }
}
