//! What every store of the journal port must do. Run it with a factory of empty stores for
//! [`manifest`], with room for at least 8 turns, 64 KiB and 8 obligations.

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use journal::*;

/// Drive a future of a store that never waits. A store that does needs its runtime here.
pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
    }
}

pub(crate) use journal::test_support::{MANIFEST, ORDERS, PUBLISH, STREAM, codec, manifest, owed, seq, turn};

pub(crate) fn append<S: Journal>(
    store: &mut S,
    expected_end: u64,
    turns: &[Turn<String, String>],
    obligations: &[Obligation],
) -> Result<Appended, StoreError> {
    block_on(store.append(Append {
        expected_end: seq(expected_end),
        turns,
        obligations,
    }))
}

/// Every committed turn after `after`, decoded, and the committed end.
pub(crate) fn read<S: Journal>(store: &mut S, after: u64) -> (Vec<Turn<String, String>>, RecordSeq) {
    let mut bytes = vec![0; 64 * 1024];
    let mut frames = [Frame::default(); 8];
    let page = block_on(store.read(seq(after), &mut bytes, &mut frames)).unwrap();
    let mut at = 0;
    let turns = frames[..page.turns]
        .iter()
        .map(|frame| {
            let turn: Turn<String, String> = codec().decode_turn(&bytes[at..at + frame.len]).unwrap();
            assert_eq!(turn.footer().end, frame.end);
            at += frame.len;
            turn
        })
        .collect();
    (turns, page.committed_end)
}

pub(crate) fn pending<S: Deliveries>(store: &mut S, destination: Destination) -> Vec<RecordSeq> {
    let mut out = [RecordSeq::BEFORE_FIRST; 8];
    let count = block_on(store.pending(destination, RecordSeq::BEFORE_FIRST, &mut out)).unwrap();
    out[..count].to_vec()
}

pub(crate) fn run<S: Journal + Snapshots + Deliveries>(fresh: impl Fn() -> S) {
    block_on(journal::test_support::append_and_read(fresh()));
    let mut store = fresh();
    block_on(journal::test_support::framing_before_receipts(
        "receipt-1",
        async |append| store.append(append).await,
    ));
    retries_redeliveries_and_conflicts_are_told_apart(fresh());
    snapshots_are_published_at_turn_ends(fresh());
    progress_is_kept_per_destination(fresh());
}

fn retries_redeliveries_and_conflicts_are_told_apart(mut store: impl Journal) {
    let first = [turn(1, Some("r-1"), "buy", "ok")];
    let obligations = [owed(2, PUBLISH)];
    append(&mut store, 0, &first, &obligations).unwrap();
    append(&mut store, 2, &[turn(3, Some("r-2"), "sell", "ok")], &[]).unwrap();

    assert_eq!(
        append(&mut store, 0, &first, &obligations).unwrap(),
        Appended::Retried { end: seq(2) }
    );
    // The same records spelled with a JSON escape are the same records.
    let mut bytes = vec![0; codec().limits().turn_bytes()];
    let len = codec().encode_turn(&first[0], &mut bytes).unwrap();
    let escaped = std::str::from_utf8(&bytes[..len])
        .unwrap()
        .replace("\"buy\"", "\"\\u0062uy\"");
    assert_ne!(escaped.len(), len);
    let escaped = [codec().decode_turn(escaped.as_bytes()).unwrap()];
    assert_eq!(
        append(&mut store, 0, &escaped, &obligations).unwrap(),
        Appended::Retried { end: seq(2) }
    );

    // A redelivery at the current end, or at a position another turn occupies.
    for at in [4, 2] {
        let again = [turn(at + 1, Some("r-1"), "buy", "different decision")];
        assert_eq!(
            append(&mut store, at, &again, &[]).unwrap(),
            Appended::AlreadyRecorded {
                index: 0,
                original: TurnId::new(seq(1)).unwrap(),
                end: seq(2),
            }
        );
    }
    let mixed = [
        turn(5, Some("r-3"), "new", "ok"),
        turn(7, Some("r-2"), "sell", "ok"),
    ];
    assert!(matches!(
        append(&mut store, 4, &mixed, &[]).unwrap(),
        Appended::AlreadyRecorded { index: 1, .. }
    ));

    let reused = [turn(5, Some("r-1"), "another", "ok")];
    assert!(matches!(
        append(&mut store, 4, &reused, &[]),
        Err(StoreError::ReceiptConflict { index: 0 })
    ));
    for (input, expected) in [("x", None), ("y", Some(1))] {
        let twice = [turn(5, Some("r-4"), "x", "ok"), turn(7, Some("r-4"), input, "ok")];
        let error = append(&mut store, 4, &twice, &[]).unwrap_err();
        match expected {
            None => assert!(matches!(error, StoreError::InvalidBatch)),
            Some(index) => {
                assert!(matches!(error, StoreError::ReceiptConflict { index: i } if i == index));
            }
        }
    }

    // Different contents or obligations at occupied positions, and an end not yet reached.
    for (expected_end, turns, obligations) in [
        (0, turn(1, Some("r-1"), "buy", "no"), &obligations[..]),
        (0, first[0].clone(), &[][..]),
        (2, turn(3, None, "other", "ok"), &[][..]),
        (6, turn(7, None, "early", "ok"), &[][..]),
    ] {
        assert!(matches!(
            append(&mut store, expected_end, &[turns], obligations),
            Err(StoreError::PositionConflict { committed_end }) if committed_end == seq(4)
        ));
    }
    assert_eq!(read(&mut store, 0).1, seq(4));
}

fn snapshots_are_published_at_turn_ends(mut store: impl Journal + Snapshots) {
    let mut out = vec![0; 4096];
    assert_eq!(block_on(store.latest_snapshot(&mut out)).unwrap(), None);
    let turns = [turn(1, None, "a", "b"), turn(3, None, "c", "d")];
    append(&mut store, 0, &turns, &[]).unwrap();
    let snapshot = |at, state: u32| Snapshot::new(STREAM, MANIFEST, seq(at), state).unwrap();

    for at in [1, 3, 6] {
        assert!(matches!(
            block_on(store.store_snapshot(&snapshot(at, 0))),
            Err(StoreError::NotATurnEnd)
        ));
    }
    let other = Snapshot::new(StreamId::new([9; 16]), MANIFEST, seq(2), 0).unwrap();
    assert!(matches!(
        block_on(store.store_snapshot(&other)),
        Err(StoreError::WrongStream)
    ));
    block_on(store.store_snapshot(&snapshot(4, 40))).unwrap();
    block_on(store.store_snapshot(&snapshot(4, 40))).unwrap();
    for refused in [snapshot(4, 41), snapshot(2, 20)] {
        assert!(matches!(
            block_on(store.store_snapshot(&refused)),
            Err(StoreError::SnapshotConflict)
        ));
    }
    let latest = block_on(store.latest_snapshot(&mut out)).unwrap().unwrap();
    let decoded: Snapshot<u32> = codec().decode_snapshot(&out[..latest.len]).unwrap();
    assert_eq!((latest.at, decoded), (seq(4), snapshot(4, 40)));
}

fn progress_is_kept_per_destination(mut store: impl Journal + Deliveries) {
    let turns = [turn(1, None, "a", "b")];
    let obligations = [owed(1, PUBLISH), owed(2, PUBLISH), owed(2, ORDERS)];
    append(&mut store, 0, &turns, &obligations).unwrap();
    assert_eq!(pending(&mut store, PUBLISH), [seq(1), seq(2)]);
    assert_eq!(pending(&mut store, ORDERS), [seq(2)]);

    let by = |at| Progress::Suppressed {
        by: TurnId::new(seq(at)).unwrap(),
    };
    // Not committed yet, then the record's own turn.
    for at in [3, 1] {
        assert!(matches!(
            block_on(store.settle(owed(2, ORDERS), by(at))),
            Err(StoreError::InvalidSuppression)
        ));
    }
    append(&mut store, 2, &[turn(3, None, "check", "suppress")], &[]).unwrap();
    block_on(store.settle(owed(2, ORDERS), by(3))).unwrap();
    for _ in 0..2 {
        block_on(store.settle(owed(1, PUBLISH), Progress::Acknowledged)).unwrap();
    }
    assert!(matches!(
        block_on(store.settle(owed(2, ORDERS), Progress::Acknowledged)),
        Err(StoreError::ProgressConflict)
    ));
    assert!(matches!(
        block_on(store.settle(owed(1, ORDERS), Progress::Acknowledged)),
        Err(StoreError::UnknownObligation)
    ));
    assert_eq!(pending(&mut store, PUBLISH), [seq(2)]);
    assert_eq!(pending(&mut store, ORDERS), []);
    assert_eq!(read(&mut store, 0).0[0], turns[0]);
}
