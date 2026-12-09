//! The execution ledger's worst case: full, with ids that all collide in its table.
//!
//! Not part of the library, for the same reason as `turn.rs`.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    unreachable_pub,
    reason = "fixtures that only benchmarks run"
)]

use std::hint::black_box;
use std::time::Duration;

use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId};
use money::{Currency, Quantity};
use orders::{Admission, Booking, Execution, ExecutionLedger, Fill, FillBook, Order, PlaceOrder, Scope};
use rust_decimal::Decimal;

#[path = "../crates/orders/tests/collisions/mod.rs"]
mod fixtures;

use fixtures::{CAPACITY, colliding_ids, execution, scope};

fn at(seconds: i64) -> Timestamp {
    Timestamp::from_unix_millis(seconds * 1_000)
}

struct NoBook;

impl FillBook for NoBook {
    type Error = std::convert::Infallible;

    fn book(&mut self, _: Booking<'_>) -> Result<(), Self::Error> {
        Ok(())
    }
}

fn record(ledger: &mut ExecutionLedger, order: &mut Order, execution: Execution, now: Timestamp) {
    let Ok(Admission::New(new)) = ledger.admit(execution, now) else {
        panic!("a new execution");
    };
    new.apply(order, &mut NoBook).unwrap();
}

/// A full ledger with one entry about to age out, and what to ask of it.
pub struct FullLedger {
    ledger: ExecutionLedger,
    present: ExecutionId,
    absent: ExecutionId,
    next: Execution,
    order: Order,
}

impl FullLedger {
    pub fn colliding() -> Self {
        Self::new(colliding_ids(CAPACITY + 2))
    }

    fn new(ids: Vec<ExecutionId>) -> Self {
        let mut ledger = ExecutionLedger::new(CAPACITY, Duration::from_secs(10)).unwrap();
        let (held, rest) = ids.split_at(CAPACITY);
        let place = PlaceOrder::new(
            CommandId::new("command-1").unwrap(),
            ClientOrderId::new("order-1").unwrap(),
            Scope::new("example-venue", "ACC-0001").unwrap(),
            InstrumentId::new("EXAMPLE").unwrap(),
            OrderSide::Buy,
            Quantity::from_decimal(Decimal::from(CAPACITY + 1)).unwrap(),
            None,
            PhaseId {
                session: SessionId::new(1),
                occurrence: 1,
                phase: ExecutionPhase::Continuous,
            },
            1_000,
        );
        let mut order = Order::new(&place);
        for (index, id) in held.iter().enumerate() {
            // The first is older than the others.
            let executed_at = if index == 0 { at(0) } else { at(5) };
            record(&mut ledger, &mut order, execution(*id, executed_at), at(5));
        }
        assert_eq!(ledger.len(), CAPACITY);
        let (Some(present), [absent, next]) = (held.last(), rest) else {
            panic!("two ids more than the capacity");
        };
        Self {
            ledger,
            present: *present,
            absent: *absent,
            next: execution(*next, at(11)),
            order,
        }
    }

    /// A lookup that finds, one that does not, and a recording that first drops the entry that
    /// has aged out.
    pub fn lookups_and_recording(&mut self) {
        let scope = scope();
        assert!(self.ledger.get(&scope, black_box(&self.present)).is_some());
        assert!(self.ledger.get(&scope, black_box(&self.absent)).is_none());
        let next = black_box(self.next.clone());
        record(&mut self.ledger, &mut self.order, next, at(11));
        assert_eq!(self.ledger.len(), CAPACITY);
    }
}
