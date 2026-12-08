//! Workloads shared by allocation checks and benchmarks; not a runtime dependency.

#[cfg(test)]
#[path = "../valgrind.rs"]
mod valgrind;

use std::hint::black_box;

use ids::{AccountId, ClientOrderId, CommandId, ExecutionId, InstrumentId, VenueId, VenueOrderId};
use money::{MoneyError, Notional, Price, Quantity, Size, notional};
use rust_decimal::Decimal;

/// Conversions, checked arithmetic and comparisons on fixed-point values.
pub fn fixed_arithmetic() -> Result<(), MoneyError> {
    let price = Price::from_decimal(black_box(Decimal::new(12345, 2)))?;
    let quantity = Quantity::from_decimal(black_box(Decimal::new(25, 1)))?;
    let size = Size::from(quantity);
    let total = notional(black_box(price), black_box(quantity));
    black_box(price.checked_add(black_box(price))?);
    black_box(price.checked_sub(black_box(price))?);
    black_box(size.checked_add(black_box(size))?);
    black_box(size.checked_sub(black_box(size))?);
    black_box(total.checked_add(black_box(total))?);
    black_box(total.checked_sub(black_box(total))?);
    black_box(price.cmp(&black_box(price)));
    black_box(quantity.cmp(&black_box(quantity)));
    black_box(total.cmp(&black_box(Notional::ZERO)));
    Ok(())
}

/// Construct each ID kind, including its maximum length and invalid inputs.
pub fn id_construction() {
    macro_rules! construct {
        ($id:ty, $full:expr) => {
            for raw in ["order-1", $full, "", "bad id"] {
                black_box(<$id>::new(black_box(raw))).ok();
            }
        };
    }
    const TEXT32: &str = "abcdefghijklmnopqrstuvwxyz123456";
    const TEXT36: &str = "abcdefghijklmnopqrstuvwxyz1234567890";
    const TEXT64: &str = "abcdefghijklmnopqrstuvwxyz123456abcdefghijklmnopqrstuvwxyz123456";
    construct!(AccountId, TEXT32);
    construct!(InstrumentId, TEXT32);
    construct!(VenueId, TEXT32);
    construct!(ClientOrderId, TEXT36);
    construct!(CommandId, TEXT36);
    construct!(ExecutionId, TEXT64);
    construct!(VenueOrderId, TEXT64);
}

/// Compare each ID kind; the pairs exercise equal, prefix and different text.
pub fn id_comparison() -> Result<(), ids::InvalidId> {
    macro_rules! compare {
        ($id:ty) => {
            for (left, right) in [
                ("order-1", "order-1"),
                ("order-1", "order-10"),
                ("order-1", "order-2"),
            ] {
                let left = <$id>::new(black_box(left))?;
                let right = <$id>::new(black_box(right))?;
                black_box(black_box(left).cmp(&black_box(right)));
            }
        };
    }
    compare!(AccountId);
    compare!(InstrumentId);
    compare!(VenueId);
    compare!(ClientOrderId);
    compare!(CommandId);
    compare!(ExecutionId);
    compare!(VenueOrderId);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Counts total allocations, including allocations freed before the closure returns.
    fn assert_no_allocations(work: impl FnOnce()) {
        let measured = allocation_counter::measure(work);
        assert_eq!(
            measured.count_total, 0,
            "decision operation allocated: {measured:?}"
        );
    }

    #[test]
    fn fixed_point_operations_do_not_allocate() {
        assert_no_allocations(|| {
            for _ in 0..1000 {
                fixed_arithmetic().unwrap();
            }
        });
    }

    #[test]
    fn id_operations_do_not_allocate() {
        assert_no_allocations(|| {
            for _ in 0..1000 {
                id_construction();
                id_comparison().unwrap();
            }
        });
    }

    #[test]
    fn bus_operations_do_not_allocate_after_construction() {
        let mut builder = bus::SubscriptionsBuilder::<1>::new();
        for place in [0, 1] {
            builder
                .subscribe(0, bus::Subscriber::new(place).unwrap())
                .unwrap();
        }
        let subscriptions = builder.freeze();
        let mut queue = bus::Queue::new(64).unwrap();
        assert_no_allocations(|| {
            for _ in 0..1000 {
                // Fill to overflow, deliver everything, then leave some behind for `clear`.
                while queue.push(black_box([0_u8; 512])).is_ok() {}
                while let Some(delivery) = queue.pop() {
                    black_box(delivery);
                    for subscriber in subscriptions.subscribers(0).unwrap() {
                        black_box(subscriber);
                    }
                }
                black_box(queue.push([0; 512])).unwrap_err();
                queue.clear();
                queue.push([0; 512]).unwrap();
                queue.clear();
            }
        });
    }

    #[test]
    #[should_panic(expected = "decision operation allocated")]
    fn allocation_guard_detects_even_a_freed_allocation() {
        assert_no_allocations(|| drop(black_box(vec![black_box(1_u8); 32])));
    }

    #[test]
    fn state_banks_do_not_allocate_after_construction_at_full_capacity() {
        use cache::{Banks, Read, State, Write};

        struct ReservedState {
            slots: Vec<Option<u64>>,
            sequence: u64,
        }

        impl State for ReservedState {
            type Config = usize;
            type Error = std::collections::TryReserveError;

            fn try_new(capacity: &usize) -> Result<Self, Self::Error> {
                let mut slots = Vec::new();
                slots.try_reserve_exact(*capacity)?;
                slots.resize(*capacity, None);
                Ok(Self { slots, sequence: 0 })
            }

            fn copy_from(&mut self, source: &Self) {
                self.slots.copy_from_slice(&source.slots);
                self.sequence = source.sequence;
            }
        }

        assert!(Banks::<ReservedState>::try_new(&usize::MAX).is_err());
        let mut banks = Banks::<ReservedState>::try_new(&32).unwrap();
        assert_no_allocations(|| {
            for sequence in 1..=1000 {
                banks.reset();
                banks.with_working(|state| {
                    let mut slots = Write::new(state.slots.as_mut_slice());
                    slots.get_mut().fill(Some(black_box(sequence)));
                    assert!(black_box(!slots.get_mut().iter().any(Option::is_none)));
                    state.sequence = sequence;
                });
                banks.with_working(|state| {
                    let view = Read::new(state.slots.as_slice());
                    assert!(view.get().iter().all(|slot| *slot == Some(sequence)));
                });
                banks.commit();
                banks.read(|view| assert_eq!(view.get().sequence, sequence));
                banks.reset();
                banks.with_working(|state| {
                    state.slots.fill(None);
                    state.sequence = 0;
                });
                banks.reset();
                banks.with_working(|state| {
                    assert_eq!(state.sequence, sequence);
                    assert!(state.slots.iter().all(|slot| *slot == Some(sequence)));
                });
            }
        });
    }
}
