#![allow(clippy::unwrap_used, reason = "test fixture helpers fail by panicking")]
#![allow(clippy::indexing_slicing, reason = "test helpers fail by panicking")]
#![allow(clippy::arithmetic_side_effects, reason = "small test offsets")]

mod contract;

use contract::*;
use journal::*;

fn store(capacity: Capacity) -> MemoryStore {
    MemoryStore::new(codec(), &manifest(), capacity).unwrap()
}

fn roomy() -> MemoryStore {
    store(Capacity {
        turns: 8,
        bytes: 64 * 1024,
        obligations: 8,
    })
}

#[test]
fn memory_store_meets_the_contract() {
    run(roomy);
}

#[test]
fn an_unknown_append_is_resolved_by_reading_and_retrying() {
    let turns = [turn(1, Some("r-1"), "a", "b")];
    let obligations = [owed(2, PUBLISH)];
    for (fault, durable) in [(Fault::LostBeforeCommit, false), (Fault::LostAfterCommit, true)] {
        let mut store = roomy();
        store.inject(fault);
        assert!(matches!(
            append(&mut store, 0, &turns, &obligations),
            Err(StoreError::UnknownOutcome)
        ));
        assert_eq!(
            read(&mut store, 0).0,
            if durable { turns.to_vec() } else { vec![] }
        );
        let end = seq(2);
        let expected = if durable {
            Appended::Retried { end }
        } else {
            Appended::Committed { end }
        };
        assert_eq!(append(&mut store, 0, &turns, &obligations).unwrap(), expected);
        assert_eq!(read(&mut store, 0), (turns.to_vec(), end));
        assert_eq!(pending(&mut store, PUBLISH), [seq(2)]);
    }
}

#[test]
fn a_failed_write_leaves_what_was_committed() {
    let mut store = roomy();
    store.inject(Fault::Unavailable);
    let turns = [turn(1, None, "a", "b")];
    assert!(matches!(
        append(&mut store, 0, &turns, &[]),
        Err(StoreError::Unavailable)
    ));
    append(&mut store, 0, &turns, &[owed(2, PUBLISH)]).unwrap();
    append(&mut store, 2, &[turn(3, None, "c", "d")], &[]).unwrap();

    let snapshot = |at| Snapshot::new(STREAM, MANIFEST, seq(at), at).unwrap();
    block_on(store.store_snapshot(&snapshot(2))).unwrap();
    store.inject(Fault::Unavailable);
    assert!(matches!(
        block_on(store.store_snapshot(&snapshot(4))),
        Err(StoreError::Unavailable)
    ));
    let mut out = vec![0; 4096];
    assert_eq!(
        block_on(store.latest_snapshot(&mut out)).unwrap().unwrap().at,
        seq(2)
    );

    store.inject(Fault::LostAfterCommit);
    assert!(matches!(
        block_on(store.settle(owed(2, PUBLISH), Progress::Acknowledged)),
        Err(StoreError::UnknownOutcome)
    ));
    block_on(store.settle(owed(2, PUBLISH), Progress::Acknowledged)).unwrap();
}

#[test]
fn a_batch_that_does_not_fit_leaves_nothing_visible() {
    let batch = [turn(1, Some("r-1"), "a", "b"), turn(3, None, "c", "d")];
    let mut bytes = vec![0; codec().limits().turn_bytes()];
    let one = codec().encode_turn(&batch[0], &mut bytes).unwrap() + "\"a\"".len();
    for (turns, bytes, obligations) in [(1, 4096, 8), (8, one, 8), (8, 4096, 0)] {
        let mut store = store(Capacity {
            turns,
            bytes,
            obligations,
        });
        assert!(matches!(
            append(&mut store, 0, &batch, &[owed(2, PUBLISH)]),
            Err(StoreError::CapacityReached)
        ));
        assert_eq!(read(&mut store, 0), (vec![], RecordSeq::BEFORE_FIRST));
        // The room, and the receipt, are still free.
        append(&mut store, 0, &batch[..1], &[]).unwrap();
    }
}

#[test]
fn port_value_sizes_are_pinned() {
    assert_eq!(size_of::<Obligation>(), 16);
    assert_eq!(size_of::<Frame>(), 16);
    assert_eq!(size_of::<Progress>(), 16);
    assert_eq!(size_of::<Appended>(), 32);
    assert_eq!(MAX_MESSAGE_BYTES, 16_384);
}
