//! Workloads shared by allocation checks and benchmarks; not a runtime dependency.

#[cfg(test)]
#[path = "../valgrind.rs"]
mod valgrind;

#[cfg(test)]
#[path = "../turn.rs"]
mod turn;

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
    use std::time::Duration;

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
    fn order_phases_stay_fixed_size_and_copy_without_allocating() {
        use contracts::{ClientOrderId, CommandId, OrderSide};
        use ids::{ExecutionPhase, PhaseId, SessionId};
        use orders::{Command, ModifyOrder, Order, PlaceOrder};

        assert_eq!(size_of::<PhaseId>(), 24);
        assert!(size_of::<Command>() <= 512);
        let phase = PhaseId {
            session: SessionId::new(1),
            occurrence: 1,
            phase: ExecutionPhase::ClosingAuction,
        };
        let quantity = Quantity::from_decimal(Decimal::ONE).unwrap();
        let order_id = ClientOrderId::new("order-1").unwrap();
        let command = CommandId::new("command-1").unwrap();
        let modify = ModifyOrder::new(command, order_id, Some(quantity), None, phase, 1_000).unwrap();
        let scope = orders::Scope::new("example-venue", "ACC-0001").unwrap();
        let instrument = ids::InstrumentId::new("EXAMPLE").unwrap();
        assert_no_allocations(|| {
            let place = PlaceOrder::new(
                command,
                order_id,
                scope,
                instrument,
                OrderSide::Buy,
                quantity,
                None,
                phase,
                1_000,
            );
            let committed = Order::new(black_box(&place));
            let mut working = committed.clone();
            working.check_modify_phase(black_box(&modify)).unwrap();
            // Restoring a working bank takes the committed phase with it.
            working.clone_from(&committed);
            assert_eq!(black_box(&working).phase(), phase);
        });
    }

    #[test]
    fn local_order_states_stay_fixed_size_and_restore_without_allocating() {
        use contracts::{ClientOrderId, CommandId, OrderSide};
        use ids::{ExecutionPhase, PhaseId, SessionId};
        use orders::{LocalEvent, Order, PlaceOrder, Status};

        assert_eq!(size_of::<Status>(), 1);
        assert_eq!(size_of::<LocalEvent>(), 1);
        assert!(size_of::<Order>() <= 512);
        let place = PlaceOrder::new(
            CommandId::new("command-1").unwrap(),
            ClientOrderId::new("order-1").unwrap(),
            orders::Scope::new("example-venue", "ACC-0001").unwrap(),
            ids::InstrumentId::new("EXAMPLE").unwrap(),
            OrderSide::Buy,
            Quantity::from_decimal(Decimal::ONE).unwrap(),
            None,
            PhaseId {
                session: SessionId::new(1),
                occurrence: 1,
                phase: ExecutionPhase::Continuous,
            },
            1_000,
        );
        assert_no_allocations(|| {
            let committed = Order::awaiting_approval(black_box(&place));
            let mut working = committed.clone();
            for decision in [LocalEvent::Approved, LocalEvent::NeverSent] {
                working.apply_local(black_box(decision));
            }
            assert_eq!(black_box(&working).status(), Status::NeverSent);
            // A refused decision allocates nothing either.
            working.apply_local(LocalEvent::Approved);
            working.clone_from(&committed);
            assert_eq!(black_box(&working), &committed);
        });
    }

    #[test]
    fn calendar_lookups_do_not_allocate_after_construction() {
        use clock::Timestamp;
        use ids::{InstrumentId, VenueId};
        use std::time::Duration;
        use timers::{
            BarIntervals, BarScheduleId, Calendar, ExecutionPhase, Interval, Listing, PhaseId,
            PhaseIntervals, SessionId, SessionIntervals,
        };

        let at = Timestamp::from_unix_nanos;
        let session = SessionId::new(1);
        let venue = VenueId::new("XEXA").unwrap();
        let instrument = InstrumentId::new("EXAMPLE").unwrap();
        let span = |start, end| Interval {
            start: at(start),
            end: at(end),
        };
        // Each day's session has a break, from 2 to 3.
        let intervals: Vec<_> = (0..100)
            .flat_map(|day| {
                let open = day * 10;
                [span(open + 1, open + 2), span(open + 3, open + 5)]
            })
            .collect();
        let bars = BarIntervals {
            id: BarScheduleId::new(1),
            session,
            intervals: intervals.clone(),
        };
        let calendar = Calendar::new(
            1,
            Interval {
                start: at(0),
                end: at(1_000),
            },
            vec![SessionIntervals {
                id: session,
                intervals,
            }],
            vec![Listing {
                venue,
                instrument,
                session,
            }],
        )
        .and_then(|calendar| calendar.with_bars(vec![bars]))
        .and_then(|calendar| {
            let phases = (0..100_u32).flat_map(|day| {
                let open = i64::from(day) * 10;
                [
                    (ExecutionPhase::Continuous, span(open + 1, open + 5)),
                    (ExecutionPhase::ClosingAuction, span(open + 6, open + 9)),
                ]
                .map(|(phase, span)| PhaseIntervals {
                    id: PhaseId {
                        session,
                        occurrence: u64::from(day),
                        phase,
                    },
                    execution: span,
                    entry: span,
                    cut_off: span.end,
                })
            });
            calendar.with_phases(phases.collect())
        })
        .unwrap();
        // The continuous phase stops for its break.
        let continuous = calendar
            .phase(PhaseId {
                session,
                occurrence: 0,
                phase: ExecutionPhase::Continuous,
            })
            .unwrap();
        assert!(continuous.executes_at(at(1)));
        assert!(!continuous.executes_at(at(2)));
        assert!(continuous.executes_at(at(3)));
        assert_no_allocations(|| {
            for time in -1..=1_000 {
                let schedule = calendar
                    .schedule_for(black_box(&venue), black_box(&instrument))
                    .unwrap();
                black_box(schedule.status(at(time)));
                black_box(schedule.next_boundary(at(time)));
                let bars = calendar.bar_schedule(black_box(BarScheduleId::new(1))).unwrap();
                let grace = black_box(Duration::from_nanos(3));
                black_box(bars.previous_bar(at(time)));
                black_box(bars.next_bar(at(time)));
                black_box(bars.last_due(at(time), grace));
                black_box(bars.next_due(at(time), grace));
                for kind in [ExecutionPhase::Continuous, ExecutionPhase::ClosingAuction] {
                    let id = PhaseId {
                        session,
                        occurrence: black_box(u64::try_from(time / 10).unwrap_or(0)),
                        phase: kind,
                    };
                    black_box(calendar.phases());
                    black_box(calendar.phase(id));
                    if let Some(phase) = calendar.phase_for(&venue, &instrument, id) {
                        black_box(phase.id());
                        black_box(phase.intervals());
                        black_box(phase.admits_entry(at(time)));
                        black_box(phase.executes_at(at(time)));
                    }
                }
            }
        });
    }

    #[test]
    fn timers_do_not_allocate_after_construction_at_full_capacity() {
        use clock::Timestamp;
        use timers::{TimerError, TimerId, Timers};

        const CAPACITY: u64 = 32;
        let at = Timestamp::from_unix_nanos;
        let mut committed = Timers::try_new(32).unwrap();
        let mut working = Timers::try_new(32).unwrap();
        assert_no_allocations(|| {
            for round in 0..100_i64 {
                let now = at(round * 10);
                let due = at(round * 10 + 1);
                working.copy_from(&committed);
                for id in 0..CAPACITY {
                    working.schedule(TimerId::new(id), due, now).unwrap();
                }
                assert_eq!(
                    working.schedule(TimerId::new(CAPACITY), due, now),
                    Err(TimerError::CapacityReached)
                );
                // Replacing, cancelling and suspending work while every slot is taken.
                working
                    .schedule_after(TimerId::new(0), Duration::from_nanos(1), now)
                    .unwrap();
                working.cancel(TimerId::new(1)).unwrap();
                working.schedule(TimerId::new(1), due, now).unwrap();
                let failed = working.next_due(due).unwrap();
                working.suspend(failed).unwrap();
                working.rearm(failed.timer_id, due, now).unwrap();
                working.suspend(working.next_due(due).unwrap()).unwrap();
                committed.copy_from(&working);
                while let Some(fired) = committed.next_due(due) {
                    committed.consume(fired, due).unwrap();
                }
                assert_eq!(black_box(committed.len()), 1);
                let left = committed.iter().next().unwrap().timer.timer_id;
                committed.rearm(left, due, now).unwrap();
                committed.cancel(left).unwrap();
            }
        });
    }

    #[test]
    fn journal_records_and_reserved_encoding_do_not_allocate() {
        use clock::Timestamp;
        use journal::{
            BuildId, Codec, Disposition, Limits, Manifest, ManifestData, ManifestId, Record, RecordSeq,
            Snapshot, SourceKey, StreamId, Turn, TurnId,
        };
        use market_data::SourceTag;
        use serde::{Deserialize, Serialize};

        #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Payload {
            #[serde(with = "journal::wire::decimal")]
            amount: Decimal,
        }
        let codec = Codec::new(Limits::new(4, 4096, 4096).unwrap());
        let stream = StreamId::new([1; 16]);
        let manifest_id = ManifestId::new([2; 16]);
        let input = Record::input(
            stream,
            RecordSeq::FIRST,
            Timestamp::from_unix_nanos(-1),
            SourceTag::new(0),
            Some(SourceKey::new("receipt-1").unwrap()),
            Payload {
                amount: Decimal::new(2500, 2),
            },
        )
        .unwrap();
        let outputs = (0..4)
            .map(|index| {
                Record::output(&input, index, SourceTag::new(0), Payload { amount: Decimal::ONE }).unwrap()
            })
            .collect();
        let turn = Turn::new(manifest_id, input, outputs, Disposition::NotApplied).unwrap();
        let manifest = Manifest::new(
            stream,
            manifest_id,
            ManifestData {
                configuration: (),
                definitions: (),
                calendar: (),
                initial_balances: (),
                strategy_id: BuildId::new("strategy-v1").unwrap(),
                build_id: BuildId::new("build-v1").unwrap(),
                initial_counters: [0_u64; 2],
            },
        );
        let snapshot = Snapshot::new(stream, manifest_id, turn.footer().end, [4_u64, 3]).unwrap();
        let mut bytes = vec![0; codec.limits().turn_bytes()];
        // Codec work runs outside a decision turn, where allocation is allowed, including
        // refusal diagnostics and owned-data decoding. This measures successful reserved
        // encoding and fixed-data record decoding; manifest/snapshot decoding is not covered.
        assert_no_allocations(|| {
            for _ in 0..100 {
                assert_eq!(RecordSeq::MAX.next(), Err(journal::Invalid::Exhausted));
                assert_eq!(
                    RecordSeq::FIRST.checked_add(u64::MAX),
                    Err(journal::Invalid::Exhausted)
                );
                assert!(TurnId::new(RecordSeq::BEFORE_FIRST).is_err());
                assert!(SourceKey::new("bad key").is_err());
                let record = Record::input(
                    stream,
                    RecordSeq::FIRST,
                    Timestamp::from_unix_nanos(-1),
                    SourceTag::new(0),
                    Some(SourceKey::new("receipt-1").unwrap()),
                    Payload { amount: Decimal::ONE },
                )
                .unwrap();
                black_box(Record::output(&record, 0, SourceTag::new(0), ()).unwrap());
                turn.validate().unwrap();
                let len = codec.encode_record(&record, &mut bytes).unwrap();
                let decoded: Record<Payload> = codec.decode_record(bytes.get(..len).unwrap()).unwrap();
                assert_eq!(decoded, record);
                black_box(codec.encode_turn(&turn, &mut bytes).unwrap());
                black_box(codec.encode_manifest(&manifest, &mut bytes).unwrap());
                black_box(codec.encode_snapshot(&snapshot, &mut bytes).unwrap());
            }
        });
    }

    #[test]
    fn journal_memory_store_does_not_allocate_after_construction_at_full_capacity() {
        use clock::Timestamp;
        use journal::{
            Append, Appended, BuildId, Capacity, Codec, Deliveries, Destination, Disposition, Frame, Journal,
            Limits, Manifest, ManifestData, ManifestId, MemoryStore, Obligation, Progress, Record, RecordSeq,
            Snapshot, Snapshots, SourceKey, StoreError, StreamId, Turn,
        };
        use market_data::SourceTag;
        use std::future::Future;
        use std::pin::pin;
        use std::task::{Context, Poll, Waker};

        // The in-memory store never waits, so one poll completes each call.
        fn now<F: Future>(future: F) -> F::Output {
            match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
                Poll::Ready(output) => output,
                Poll::Pending => panic!("the in-memory store waited"),
            }
        }

        let stream = StreamId::new([1; 16]);
        let manifest_id = ManifestId::new([2; 16]);
        let manifest = Manifest::new(
            stream,
            manifest_id,
            ManifestData {
                configuration: (),
                definitions: (),
                calendar: (),
                initial_balances: (),
                strategy_id: BuildId::new("strategy-v1").unwrap(),
                build_id: BuildId::new("build-v1").unwrap(),
                initial_counters: (),
            },
        );
        let turn = |first: u64, key: &str| {
            let input = Record::input(
                stream,
                RecordSeq::new(first).unwrap(),
                Timestamp::from_unix_nanos(0),
                SourceTag::new(0),
                Some(SourceKey::new(key).unwrap()),
                7_u64,
            )
            .unwrap();
            Turn::<_, ()>::new(manifest_id, input, Vec::new(), Disposition::Applied).unwrap()
        };
        let turns = [turn(1, "r-1"), turn(2, "r-2")];
        let redelivered = [turn(3, "r-1")];
        let overflow = [turn(3, "r-3")];
        let end = RecordSeq::new(2).unwrap();
        let owed = Obligation {
            seq: end,
            destination: Destination(1),
        };
        let snapshot = Snapshot::new(stream, manifest_id, end, 7_u64).unwrap();
        let codec = Codec::new(Limits::new(0, 4096, 4096).unwrap());
        let mut store = MemoryStore::new(
            codec,
            &manifest,
            Capacity {
                turns: 2,
                bytes: 4096,
                obligations: 1,
            },
        )
        .unwrap();
        let mut bytes = vec![0; 4096];
        let mut frames = [Frame::default(); 2];
        let mut due = [RecordSeq::BEFORE_FIRST; 1];
        let request = |expected_end, turns, obligations| Append {
            expected_end,
            turns,
            obligations,
        };
        let obligations = [owed];
        assert_no_allocations(|| {
            let batch = || request(RecordSeq::BEFORE_FIRST, &turns, &obligations);
            assert_eq!(now(store.append(batch())).unwrap(), Appended::Committed { end });
            for _ in 0..100 {
                assert_eq!(now(store.append(batch())).unwrap(), Appended::Retried { end });
                assert!(matches!(
                    now(store.append(request(end, &redelivered, &[]))),
                    Ok(Appended::AlreadyRecorded { .. })
                ));
                assert!(matches!(
                    now(store.append(request(end, &overflow, &[]))),
                    Err(StoreError::CapacityReached)
                ));
                black_box(now(store.manifest(&mut bytes)).unwrap());
                black_box(now(store.read(RecordSeq::BEFORE_FIRST, &mut bytes, &mut frames)).unwrap());
                now(store.store_snapshot(&snapshot)).unwrap();
                black_box(now(store.latest_snapshot(&mut bytes)).unwrap());
                black_box(now(store.pending(Destination(1), RecordSeq::BEFORE_FIRST, &mut due)).unwrap());
                now(store.settle(owed, Progress::Acknowledged)).unwrap();
            }
        });
    }

    #[test]
    fn book_fills_and_copies_do_not_allocate_after_construction_at_full_capacity() {
        use OrderSide::{Buy, Sell};
        use clock::Timestamp;
        use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
        use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId};
        use money::Currency;
        use orders::{Admission, Execution, ExecutionLedger, Fill, FillRefused, Order, PlaceOrder, Scope};
        use portfolio::{ApplyError, Book, Capacity, Limits};

        let scope = Scope::new("example-venue", "ACC-0001").unwrap();
        let limits = Limits {
            positions: 3,
            lots_per_position: 4,
            currencies: 2,
            accounting_identities: 4,
            waiting_fees: 2,
        };
        let mut committed = Book::new(scope, limits, Vec::new()).unwrap();
        let mut working = Book::new(scope, limits, Vec::new()).unwrap();
        let order_id = ClientOrderId::new("order-1").unwrap();
        let execution = |id: &str, name: &str, side, quantity: i64, currency: &str| Execution {
            scope,
            instrument: InstrumentId::new(name).unwrap(),
            client_order_id: order_id,
            side,
            fill: Fill {
                execution_id: ExecutionId::new(id).unwrap(),
                quantity: Quantity::from_decimal(Decimal::from(quantity)).unwrap(),
                price: Price::from_decimal(Decimal::from(100)).unwrap(),
                executed_at: Timestamp::from_unix_nanos(0),
            },
            currency: Currency::new(currency, 2).unwrap(),
        };
        // Inputs are built here: only booking and copying are measured.
        // Instruments arrive out of order, to move positions already held.
        let fills = [
            execution("1", "CCC", Buy, 1, "USD"),
            execution("2", "BBB", Sell, 1, "EUR"),
            execution("3", "AAA", Buy, 1, "USD"),
            execution("4", "AAA", Buy, 1, "USD"),
            execution("5", "AAA", Buy, 1, "USD"),
            execution("6", "AAA", Buy, 1, "USD"),
        ];
        let refused = [
            (execution("7", "AAA", Buy, 1, "USD"), Capacity::Lots),
            (execution("8", "DDD", Buy, 1, "USD"), Capacity::Positions),
            (execution("9", "DDD", Buy, 1, "GBP"), Capacity::Currencies),
        ];
        // Closes every lot and opens one on the other side.
        let flip = execution("10", "AAA", Sell, 5, "USD");
        let order = |side, instrument| {
            let command = CommandId::new("place-1").unwrap();
            let quantity = Quantity::from_decimal(Decimal::ONE).unwrap();
            Order::new(&PlaceOrder::new(
                command,
                order_id,
                scope,
                instrument,
                side,
                quantity,
                None,
                PhaseId {
                    session: SessionId::new(1),
                    occurrence: 1,
                    phase: ExecutionPhase::Continuous,
                },
                1000,
            ))
        };
        let mut ledger = ExecutionLedger::new(64, Duration::from_secs(60)).unwrap();
        let mut book = |book: &mut Book, execution: Execution| {
            // An order takes fills of its own instrument only.
            let mut order = order(execution.side, execution.instrument);
            let now = Timestamp::from_unix_nanos(0);
            let Ok(Admission::New(new)) = ledger.admit(execution, now) else {
                return None;
            };
            Some(new.apply(&mut order, book).map(drop))
        };
        assert_no_allocations(|| {
            for fill in fills {
                assert_eq!(book(&mut working, fill), Some(Ok(())));
            }
            for (fill, capacity) in refused {
                let full = FillRefused::Book(ApplyError::CapacityReached(capacity));
                assert_eq!(book(&mut working, fill), Some(Err(full)));
            }
            committed.copy_from(&working);
            assert_eq!(book(&mut working, flip), Some(Ok(())));
            for _ in 0..1000 {
                working.copy_from(&committed);
                committed.copy_from(black_box(&working));
            }
            assert_eq!(committed, working);
            assert_eq!(working.positions().len(), 3);
        });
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

    #[test]
    fn whole_turns_do_not_allocate_after_construction() {
        let mut turns = turn::Turns::new();
        assert_no_allocations(|| {
            for _ in 0..100 {
                black_box(turns.applied());
                black_box(turns.failed());
                turns.copy_state();
            }
        });
    }

    #[test]
    fn failed_turns_do_not_allocate_after_construction() {
        for mut failure in turn::Failure::all() {
            assert_no_allocations(|| {
                for _ in 0..100 {
                    failure.step();
                }
            });
            failure.check();
        }
    }
}
