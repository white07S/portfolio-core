//! The storage port: what a journal store must do. See the README for the contract.

use std::future::Future;

use serde::Serialize;

use crate::{CodecError, RecordSeq, Snapshot, Turn, TurnId};

/// A delivery destination, numbered by the composition. Each has its own progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Destination(pub u16);

/// One record owed to one destination. Ordered by sequence, then destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Obligation {
    pub seq: RecordSeq,
    pub destination: Destination,
}

/// One atomic append. The source delivery receipt of a turn is its input's source and source key.
#[derive(Debug)]
pub struct Append<'a, I, O> {
    /// The committed end that the first turn follows.
    pub expected_end: RecordSeq,
    /// One or more complete turns with contiguous positions.
    pub turns: &'a [Turn<I, O>],
    /// Records of these turns to deliver, strictly ascending.
    pub obligations: &'a [Obligation],
}

impl<I, O> Append<'_, I, O> {
    /// Validate stream identity, contiguous complete turns and ordered delivery obligations.
    /// Receipt identity/payload checks belong to the store, before its expected-end comparison.
    pub fn validate(
        &self,
        stream: crate::StreamId,
        manifest: crate::ManifestId,
    ) -> Result<RecordSeq, StoreError> {
        let mut end = self.expected_end;
        if self.turns.is_empty() {
            return Err(StoreError::InvalidBatch);
        }
        for turn in self.turns {
            if turn.input().stream_id() != stream || turn.manifest_id() != manifest {
                return Err(StoreError::WrongStream);
            }
            turn.validate().map_err(|_| StoreError::InvalidBatch)?;
            if end.next().ok() != Some(turn.input().seq()) {
                return Err(StoreError::InvalidBatch);
            }
            end = turn.footer().end;
        }
        if !self.obligations.is_sorted_by(|left, right| left < right)
            || !self
                .obligations
                .iter()
                .all(|owed| owed.seq > self.expected_end && owed.seq <= end)
        {
            return Err(StoreError::InvalidObligations);
        }
        Ok(end)
    }
}

/// What a successful append call found or did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Appended {
    /// Newly durable: install the candidate state and release the outputs.
    Committed { end: RecordSeq },
    /// The same turns and obligations were already committed at these positions.
    Retried { end: RecordSeq },
    /// The receipt of `turns[index]` belongs to an earlier turn. Nothing was appended: install
    /// none of the candidates, acknowledge the original and restage the other inputs.
    AlreadyRecorded {
        index: usize,
        original: TurnId,
        end: RecordSeq,
    },
}

/// Delivery progress of one obligation. It never edits the historical record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Acknowledged,
    /// Deliberately not sent, as decided by the committed turn `by`, later than the record.
    Suppressed {
        by: TurnId,
    },
}

/// One turn document in a page.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Frame {
    /// The turn's last record.
    pub end: RecordSeq,
    /// Bytes of its encoded document.
    pub len: usize,
}

/// What one read filled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Page {
    /// Frames filled; their documents lie back to back at the start of the byte buffer.
    pub turns: usize,
    pub committed_end: RecordSeq,
}

/// The latest snapshot, copied into the caller's buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoredSnapshot {
    pub at: RecordSeq,
    pub len: usize,
}

/// Why a store call did not succeed. Only [`StoreError::UnknownOutcome`] leaves it open whether a
/// write happened.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("stored journal framing or metadata is inconsistent")]
    Corrupt,
    #[error("the store is unavailable; nothing was written")]
    Unavailable,
    #[error("the reply was lost; the write may or may not be durable")]
    UnknownOutcome,
    #[error("different contents or end position; the committed end is {}", committed_end.get())]
    PositionConflict { committed_end: RecordSeq },
    #[error("a source receipt was reused with a different payload")]
    ReceiptConflict { index: usize },
    #[error("an append needs contiguous turns after its expected end, with distinct receipts")]
    InvalidBatch,
    #[error("obligations must be strictly ascending records of the appended turns")]
    InvalidObligations,
    #[error("the document belongs to another stream or manifest")]
    WrongStream,
    #[error("the position is not a committed turn end")]
    NotATurnEnd,
    #[error("a newer or different snapshot is already stored")]
    SnapshotConflict,
    #[error("no such delivery obligation")]
    UnknownObligation,
    #[error("a suppression must name a committed turn later than the record")]
    InvalidSuppression,
    #[error("the obligation was already settled differently")]
    ProgressConflict,
    #[error("the store is full; nothing was written")]
    CapacityReached,
    #[error("the buffer needs {required} bytes")]
    BufferTooSmall { required: usize },
    #[error(transparent)]
    Codec(#[from] CodecError),
}

/// The history of one stream, whose immutable manifest the store holds before the first turn.
/// The writer owns the stream exclusively.
pub trait Journal {
    /// Copy the encoded manifest into `out` and return its length.
    fn manifest(&mut self, out: &mut [u8]) -> impl Future<Output = Result<usize, StoreError>> + Send;

    /// Atomically store turns, end position, receipts and obligations; success means durable.
    fn append<I, O>(
        &mut self,
        append: Append<'_, I, O>,
    ) -> impl Future<Output = Result<Appended, StoreError>> + Send
    where
        I: Serialize + Sync,
        O: Serialize + Sync;

    /// Fill a page with the complete committed turns that follow `after`, a committed turn end or
    /// [`RecordSeq::BEFORE_FIRST`]. Both buffers bound the page.
    fn read(
        &mut self,
        after: RecordSeq,
        bytes: &mut [u8],
        frames: &mut [Frame],
    ) -> impl Future<Output = Result<Page, StoreError>> + Send;
}

/// Snapshots of a stream. They accelerate restore and authorise no deletion.
pub trait Snapshots {
    /// Publish atomically at a committed turn end. An identical latest retry succeeds;
    /// older positions and different contents at the latest position conflict.
    /// A failed write keeps the previous snapshot; a commit with an unknown outcome must be resolved.
    fn store_snapshot<S: Serialize + Sync>(
        &mut self,
        snapshot: &Snapshot<S>,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;

    /// Copy the latest valid snapshot envelope into `out`, or return `None` for genesis replay.
    /// Durable stores may skip damaged snapshots in favor of retained earlier publications.
    /// The caller must decode and validate its domain state before installing it.
    /// Insufficient output capacity is an error, not permission to choose an older snapshot.
    fn latest_snapshot(
        &mut self,
        out: &mut [u8],
    ) -> impl Future<Output = Result<Option<StoredSnapshot>, StoreError>> + Send;
}

/// Durable delivery progress, independent for each destination.
pub trait Deliveries {
    /// Fill `out` with the unsettled records of `destination` after `after`, in ascending order,
    /// and return how many were filled.
    fn pending(
        &mut self,
        destination: Destination,
        after: RecordSeq,
        out: &mut [RecordSeq],
    ) -> impl Future<Output = Result<usize, StoreError>> + Send;

    /// Settle one obligation. Repeating the same settlement succeeds.
    fn settle(
        &mut self,
        obligation: Obligation,
        progress: Progress,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;
}
