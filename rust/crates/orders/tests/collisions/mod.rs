//! Executions whose ids collide in the ledger's table, for its unit test and for the instruction
//! workload in `rust/benches/collisions.rs`. The including module brings the ledger's types.

use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};

use money::{Price, Quantity};
use rust_decimal::Decimal;

use super::{
    ClientOrderId, Currency, Execution, ExecutionId, Fill, InstrumentId, OrderSide, Scope, Timestamp,
};

pub(crate) const CAPACITY: usize = 32;

pub(crate) fn scope() -> Scope {
    Scope::new("example-venue", "ACC-0001").unwrap()
}

pub(crate) fn execution(id: ExecutionId, executed_at: Timestamp) -> Execution {
    Execution {
        scope: scope(),
        instrument: InstrumentId::new("EXAMPLE").unwrap(),
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        side: OrderSide::Buy,
        fill: Fill {
            execution_id: id,
            quantity: Quantity::from_decimal(Decimal::ONE).unwrap(),
            price: Price::from_decimal(Decimal::ONE).unwrap(),
            executed_at,
        },
        currency: Currency::new("USD", 2).unwrap(),
    }
}

/// Ids whose keys start at the same slot of a [`CAPACITY`] ledger's table and carry the same tag
/// there: the low bits and the top seven bits of the hash are zero.
pub(crate) fn colliding_ids(count: usize) -> Vec<ExecutionId> {
    let hasher = BuildHasherDefault::<DefaultHasher>::default();
    let scope = scope();
    // More slots than the table of a ledger this size has.
    let mask = (CAPACITY * 8 - 1) as u64 | (0x7f << 57);
    (0_u64..)
        .map(|n| ExecutionId::new(format!("exec-{n}")).unwrap())
        .filter(|id| hasher.hash_one((scope, *id)) & mask == 0)
        .take(count)
        .collect()
}
