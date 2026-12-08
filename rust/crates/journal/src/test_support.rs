//! Shared append/read/snapshot/delivery contracts and fixtures for journal implementations. Requires an empty
//! store for `manifest()`.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "contract assertions and small test fixtures fail by panicking"
)]
use crate::*;
use clock::Timestamp;
use market_data::SourceTag;

pub const STREAM: StreamId = StreamId::new([1; 16]);
pub const MANIFEST: ManifestId = ManifestId::new([2; 16]);
pub const PUBLISH: Destination = Destination(1);
pub const ORDERS: Destination = Destination(2);

pub fn codec() -> Codec {
    Codec::new(Limits::new(2, 4096, 4096).unwrap())
}

pub fn manifest() -> Manifest<(), (), (), (), ()> {
    Manifest::new(
        STREAM,
        MANIFEST,
        ManifestData {
            configuration: (),
            definitions: (),
            calendar: (),
            initial_balances: (),
            strategy_id: BuildId::new("strategy-v1").unwrap(),
            build_id: BuildId::new("build-v1").unwrap(),
            initial_counters: (),
        },
    )
}

pub fn seq(value: u64) -> RecordSeq {
    RecordSeq::new(value).unwrap()
}

/// A turn with one output, so it covers `first` and `first + 1`.
pub fn turn(first: u64, key: Option<&str>, input: &str, output: &str) -> Turn<String, String> {
    let input = Record::input(
        STREAM,
        seq(first),
        Timestamp::from_unix_nanos(1),
        SourceTag::new(7),
        key.map(|key| SourceKey::new(key).unwrap()),
        input.to_owned(),
    )
    .unwrap();
    let output = Record::output(&input, 0, SourceTag::new(0), output.to_owned()).unwrap();
    Turn::new(MANIFEST, input, vec![output], Disposition::Applied).unwrap()
}

pub fn owed(at: u64, destination: Destination) -> Obligation {
    Obligation {
        seq: seq(at),
        destination,
    }
}

pub async fn append<S: Journal>(
    store: &mut S,
    expected_end: u64,
    turns: &[Turn<String, String>],
    obligations: &[Obligation],
) -> Result<Appended, StoreError> {
    store
        .append(Append {
            expected_end: seq(expected_end),
            turns,
            obligations,
        })
        .await
}

/// Every committed turn after `after`, decoded, and the committed end.
pub async fn read<S: Journal>(store: &mut S, after: u64) -> (Vec<Turn<String, String>>, RecordSeq) {
    let mut bytes = vec![0; 64 * 1024];
    let mut frames = [Frame::default(); 8];
    let page = store.read(seq(after), &mut bytes, &mut frames).await.unwrap();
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

pub async fn append_and_read(mut store: impl Journal) {
    let mut out = vec![0; 4096];
    let len = store.manifest(&mut out).await.unwrap();
    let stored: Manifest<(), (), (), (), ()> = codec().decode_manifest(&out[..len]).unwrap();
    assert_eq!(stored, manifest());
    assert_eq!(read(&mut store, 0).await, (vec![], RecordSeq::BEFORE_FIRST));

    // The second turn does not follow the first: neither becomes visible.
    let gap = [turn(1, None, "a", "b"), turn(4, None, "c", "d")];
    assert!(matches!(
        append(&mut store, 0, &gap, &[]).await,
        Err(StoreError::InvalidBatch)
    ));
    assert!(matches!(
        append(&mut store, 0, &[], &[]).await,
        Err(StoreError::InvalidBatch)
    ));
    let batch = [turn(1, None, "a", "b"), turn(3, None, "c", "d")];
    for obligations in [
        [owed(2, PUBLISH), owed(2, PUBLISH)],
        [owed(2, PUBLISH), owed(1, PUBLISH)],
        [owed(2, PUBLISH), owed(5, PUBLISH)],
    ] {
        assert!(matches!(
            append(&mut store, 0, &batch, &obligations).await,
            Err(StoreError::InvalidObligations)
        ));
    }
    assert_eq!(read(&mut store, 0).await.1, RecordSeq::BEFORE_FIRST);
    assert_eq!(
        append(&mut store, 0, &batch, &[]).await.unwrap(),
        Appended::Committed { end: seq(4) }
    );
    assert_eq!(read(&mut store, 0).await, (batch.to_vec(), seq(4)));
    assert_eq!(read(&mut store, 2).await, (batch[1..].to_vec(), seq(4)));
    assert_eq!(read(&mut store, 4).await, (vec![], seq(4)));
    assert_eq!(
        append(&mut store, 0, &batch, &[]).await.unwrap(),
        Appended::Retried { end: seq(4) }
    );
    assert_eq!(
        append(&mut store, 0, &batch[..1], &[]).await.unwrap(),
        Appended::Retried { end: seq(2) }
    );
    assert!(
        matches!(append(&mut store, 0, &[turn(1, None, "changed", "b")], &[]).await,
        Err(StoreError::PositionConflict { committed_end }) if committed_end == seq(4))
    );

    let mut frames = [Frame::default(); 1];
    let mut bytes = vec![0; 4096];
    let page = store.read(seq(0), &mut bytes, &mut frames).await.unwrap();
    assert_eq!((page.turns, frames[0].end), (1, seq(2)));
    let mut two = [Frame::default(); 2];
    let exact = frames[0].len;
    let page = store.read(seq(0), &mut bytes[..exact], &mut two).await.unwrap();
    assert_eq!(page.turns, 1);
    assert!(matches!(
        store.read(seq(0), &mut bytes[..exact - 1], &mut two).await,
        Err(StoreError::BufferTooSmall { required }) if required == exact
    ));
    for inside in [1, 3, 5] {
        assert!(matches!(
            store.read(seq(inside), &mut bytes, &mut two).await,
            Err(StoreError::NotATurnEnd)
        ));
    }
}

/// Check framing before receipt conflicts, including a gap after the conflicting inputs.
/// The callback may attach transport receipts for inputs whose source key is `key`:
/// index 0 has payload `first`, index 1 has payload `different`, and both name one receipt.
/// This lets adapters test their receipt-aware append entry point with the same cases.
pub async fn framing_before_receipts<F>(key: &str, mut append: F)
where
    F: for<'a> AsyncFnMut(Append<'a, String, String>) -> Result<Appended, StoreError>,
{
    let mut batch = [
        turn(1, Some(key), "first", "output"),
        turn(3, Some(key), "different", "output"),
        turn(6, None, "last", "output"),
    ];
    assert!(
        matches!(
            append(Append {
                expected_end: RecordSeq::BEFORE_FIRST,
                turns: &batch,
                obligations: &[],
            })
            .await,
            Err(StoreError::InvalidBatch)
        ),
        "a later framing gap must precede an earlier receipt conflict"
    );
    batch[2] = turn(5, None, "last", "output");
    assert!(
        matches!(
            append(Append {
                expected_end: RecordSeq::BEFORE_FIRST,
                turns: &batch,
                obligations: &[],
            })
            .await,
            Err(StoreError::ReceiptConflict { index: 1 })
        ),
        "with valid framing, the same receipt conflict must be reported"
    );
}

/// Snapshot publication, retry and conflict contract for an empty store.
pub async fn snapshots(mut store: impl Journal + Snapshots) {
    let mut out = vec![0; 4096];
    assert_eq!(store.latest_snapshot(&mut out).await.unwrap(), None);
    let turns = [turn(1, None, "a", "b"), turn(3, None, "c", "d")];
    append(&mut store, 0, &turns, &[]).await.unwrap();
    let snapshot = |at, state: u32| Snapshot::new(STREAM, MANIFEST, seq(at), state).unwrap();

    for at in [1, 3, 6] {
        assert!(matches!(
            store.store_snapshot(&snapshot(at, 0)).await,
            Err(StoreError::NotATurnEnd)
        ));
    }
    let other = Snapshot::new(StreamId::new([9; 16]), MANIFEST, seq(2), 0).unwrap();
    assert!(matches!(
        store.store_snapshot(&other).await,
        Err(StoreError::WrongStream)
    ));
    store.store_snapshot(&snapshot(4, 40)).await.unwrap();
    store.store_snapshot(&snapshot(4, 40)).await.unwrap();
    for refused in [snapshot(4, 41), snapshot(2, 20)] {
        assert!(matches!(
            store.store_snapshot(&refused).await,
            Err(StoreError::SnapshotConflict)
        ));
    }
    let latest = store.latest_snapshot(&mut out).await.unwrap().unwrap();
    let decoded: Snapshot<u32> = codec().decode_snapshot(&out[..latest.len]).unwrap();
    assert_eq!((latest.at, decoded), (seq(4), snapshot(4, 40)));
}

/// Progress is kept per destination, for an empty store. Neither destination may be one the store
/// publishes by itself.
pub async fn deliveries(mut store: impl Journal + Deliveries) {
    let turns = [turn(1, None, "a", "b")];
    let obligations = [owed(1, PUBLISH), owed(2, PUBLISH), owed(2, ORDERS)];
    append(&mut store, 0, &turns, &obligations).await.unwrap();
    assert_eq!(pending(&mut store, PUBLISH).await, [seq(1), seq(2)]);
    assert_eq!(pending(&mut store, ORDERS).await, [seq(2)]);

    let by = |at| Progress::Suppressed {
        by: TurnId::new(seq(at)).unwrap(),
    };
    // Not committed yet, then the record's own turn.
    for at in [3, 1] {
        assert!(matches!(
            store.settle(owed(2, ORDERS), by(at)).await,
            Err(StoreError::InvalidSuppression)
        ));
    }
    append(&mut store, 2, &[turn(3, None, "check", "suppress")], &[])
        .await
        .unwrap();
    for _ in 0..2 {
        store.settle(owed(2, ORDERS), by(3)).await.unwrap();
        store
            .settle(owed(1, PUBLISH), Progress::Acknowledged)
            .await
            .unwrap();
    }
    assert!(matches!(
        store.settle(owed(2, ORDERS), Progress::Acknowledged).await,
        Err(StoreError::ProgressConflict)
    ));
    assert!(matches!(
        store.settle(owed(1, ORDERS), Progress::Acknowledged).await,
        Err(StoreError::UnknownObligation)
    ));
    assert_eq!(pending(&mut store, PUBLISH).await, [seq(2)]);
    assert_eq!(pending(&mut store, ORDERS).await, []);
    assert_eq!(read(&mut store, 0).await.0[0], turns[0]);
}

/// The unsettled records of `destination`, at most 8.
pub async fn pending<S: Deliveries>(store: &mut S, destination: Destination) -> Vec<RecordSeq> {
    let mut out = [RecordSeq::BEFORE_FIRST; 8];
    let count = store
        .pending(destination, RecordSeq::BEFORE_FIRST, &mut out)
        .await
        .unwrap();
    out[..count].to_vec()
}
