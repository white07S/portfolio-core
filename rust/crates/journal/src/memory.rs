//! The in-memory store: commit visibility and unknown outcomes, not physical durability.

use market_data::SourceTag;
use serde::Serialize;

use crate::codec::encode;
use crate::{
    Append, Appended, Codec, Deliveries, Destination, Frame, Journal, MAX_MESSAGE_BYTES, Manifest,
    ManifestId, Obligation, Page, Progress, RecordSeq, Snapshot, Snapshots, SourceKey, StoreError,
    StoredSnapshot, StreamId, Turn, TurnId,
};

/// Required fixed capacities of a [`MemoryStore`], reserved when it is built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capacity {
    pub turns: usize,
    /// Encoded turns, plus a copy of the input payload of each turn with a receipt.
    pub bytes: usize,
    pub obligations: usize,
}

/// A failure injected into the next write: an append, a snapshot or a settlement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Fails before commit: [`StoreError::Unavailable`].
    Unavailable,
    /// Nothing is written and the caller cannot know it: [`StoreError::UnknownOutcome`].
    LostBeforeCommit,
    /// The write takes effect and its reply is lost: [`StoreError::UnknownOutcome`].
    LostAfterCommit,
}

#[derive(Debug, Clone, Copy)]
struct Stored {
    first: RecordSeq,
    end: RecordSeq,
    /// The document starts here; its receipt payload, if any, follows it.
    offset: usize,
    len: usize,
    receipt: Option<(SourceTag, SourceKey)>,
    payload_len: usize,
}

/// A bounded [`Journal`], [`Snapshots`] and [`Deliveries`] in memory. Nothing allocates after
/// [`MemoryStore::new`], except the diagnostics of a document the codec refuses.
#[derive(Debug)]
pub struct MemoryStore {
    codec: Codec,
    stream_id: StreamId,
    manifest_id: ManifestId,
    manifest: Vec<u8>,
    capacity: Capacity,
    // The three below never grow past their reservation.
    turns: Vec<Stored>,
    bytes: Vec<u8>,
    obligations: Vec<(Obligation, Option<Progress>)>,
    turn_scratch: Vec<u8>,
    payload_scratch: Vec<u8>,
    snapshot: Vec<u8>,
    snapshot_scratch: Vec<u8>,
    published: Option<StoredSnapshot>,
    fault: Option<Fault>,
}

fn reserved<T>(capacity: usize) -> Result<Vec<T>, StoreError> {
    let mut items = Vec::new();
    items
        .try_reserve_exact(capacity)
        .map_err(|_| StoreError::CapacityReached)?;
    Ok(items)
}

fn zeroed(len: usize) -> Result<Vec<u8>, StoreError> {
    let mut bytes = reserved(len)?;
    bytes.resize(len, 0);
    Ok(bytes)
}

fn copy_out(document: &[u8], out: &mut [u8]) -> Result<usize, StoreError> {
    let required = document.len();
    out.get_mut(..required)
        .ok_or(StoreError::BufferTooSmall { required })?
        .copy_from_slice(document);
    Ok(required)
}

/// The first `len` bytes that an encoder reported writing.
fn written(buffer: &[u8], len: usize) -> Result<&[u8], StoreError> {
    buffer
        .get(..len)
        .ok_or(StoreError::BufferTooSmall { required: len })
}

fn receipt<I, O>(turn: &Turn<I, O>) -> Option<(SourceTag, SourceKey)> {
    turn.input().source_key().map(|key| (turn.input().source(), key))
}

impl MemoryStore {
    /// Create the stream of `manifest`, reserving every buffer.
    ///
    /// # Errors
    ///
    /// The manifest exceeds its limit, or the memory cannot be reserved.
    pub fn new<C, D, L, B, K>(
        codec: Codec,
        manifest: &Manifest<C, D, L, B, K>,
        capacity: Capacity,
    ) -> Result<Self, StoreError>
    where
        C: Serialize,
        D: Serialize,
        L: Serialize,
        B: Serialize,
        K: Serialize,
    {
        let limits = codec.limits();
        let mut encoded = zeroed(limits.manifest_bytes())?;
        let len = codec.encode_manifest(manifest, &mut encoded)?;
        encoded.truncate(len);
        Ok(Self {
            codec,
            stream_id: manifest.stream_id(),
            manifest_id: manifest.manifest_id(),
            manifest: encoded,
            capacity,
            turns: reserved(capacity.turns)?,
            bytes: reserved(capacity.bytes)?,
            obligations: reserved(capacity.obligations)?,
            turn_scratch: zeroed(limits.turn_bytes())?,
            payload_scratch: zeroed(MAX_MESSAGE_BYTES)?,
            snapshot: zeroed(limits.snapshot_bytes())?,
            snapshot_scratch: zeroed(limits.snapshot_bytes())?,
            published: None,
            fault: None,
        })
    }

    /// Make the next write fail as `fault` says.
    pub fn inject(&mut self, fault: Fault) {
        self.fault = Some(fault);
    }

    fn committed_end(&self) -> RecordSeq {
        self.turns.last().map_or(RecordSeq::BEFORE_FIRST, |turn| turn.end)
    }

    /// The number of committed turns up to `position`, which must be a turn end.
    fn turns_through(&self, position: RecordSeq) -> Result<usize, StoreError> {
        if position == RecordSeq::BEFORE_FIRST {
            return Ok(0);
        }
        self.turns
            .binary_search_by_key(&position, |turn| turn.end)
            .ok()
            .and_then(|index| index.checked_add(1))
            .ok_or(StoreError::NotATurnEnd)
    }

    fn find_receipt(&self, wanted: (SourceTag, SourceKey)) -> Option<Stored> {
        self.turns
            .iter()
            .find(|turn| turn.receipt == Some(wanted))
            .copied()
    }

    fn write<T>(
        &mut self,
        operation: impl FnOnce(&mut Self) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        match self.fault.take() {
            None => operation(self),
            Some(Fault::Unavailable) => Err(StoreError::Unavailable),
            Some(Fault::LostBeforeCommit) => Err(StoreError::UnknownOutcome),
            Some(Fault::LostAfterCommit) => {
                operation(self)?;
                Err(StoreError::UnknownOutcome)
            }
        }
    }

    /// Check the request on its own and return the end it would commit.
    fn check_batch<I: Serialize, O: Serialize>(
        &mut self,
        append: &Append<'_, I, O>,
    ) -> Result<RecordSeq, StoreError> {
        let mut end = append.expected_end;
        for (index, turn) in append.turns.iter().enumerate() {
            if turn.input().stream_id() != self.stream_id || turn.manifest_id() != self.manifest_id {
                return Err(StoreError::WrongStream);
            }
            if end.next().ok() != Some(turn.input().seq()) {
                return Err(StoreError::InvalidBatch);
            }
            end = turn.footer().end;
            let Some(wanted) = receipt(turn) else {
                continue;
            };
            let mut earlier = append.turns.iter().take(index);
            if let Some(other) = earlier.find(|other| receipt(other) == Some(wanted)) {
                let len = encode(
                    turn.input().payload(),
                    &mut self.payload_scratch,
                    MAX_MESSAGE_BYTES,
                )?;
                let other_len = encode(other.input().payload(), &mut self.turn_scratch, MAX_MESSAGE_BYTES)?;
                let same = written(&self.payload_scratch, len)? == written(&self.turn_scratch, other_len)?;
                return Err(if same {
                    StoreError::InvalidBatch
                } else {
                    StoreError::ReceiptConflict { index }
                });
            }
        }
        if append.turns.is_empty() {
            return Err(StoreError::InvalidBatch);
        }
        let ascending = append.obligations.is_sorted_by(|left, right| left < right);
        let inside = append
            .obligations
            .iter()
            .all(|owed| owed.seq > append.expected_end && owed.seq <= end);
        if !ascending || !inside {
            return Err(StoreError::InvalidObligations);
        }
        Ok(end)
    }

    /// Whether these turns and obligations are what is committed at these positions, judged on
    /// their canonical encoding.
    fn is_retry<I: Serialize, O: Serialize>(
        &mut self,
        append: &Append<'_, I, O>,
        end: RecordSeq,
    ) -> Result<bool, StoreError> {
        let Ok(start) = self.turns_through(append.expected_end) else {
            return Ok(false);
        };
        let mut stored = self.turns.iter().skip(start);
        for turn in append.turns {
            let Some(stored) = stored.next() else {
                return Ok(false);
            };
            let len = self.codec.encode_turn(turn, &mut self.turn_scratch)?;
            let committed = self.bytes.iter().skip(stored.offset).take(stored.len);
            if len != stored.len || !committed.eq(written(&self.turn_scratch, len)?) {
                return Ok(false);
            }
        }
        let owed = self
            .obligations
            .iter()
            .map(|(owed, _)| owed)
            .filter(|owed| owed.seq > append.expected_end && owed.seq <= end);
        Ok(owed.eq(append.obligations))
    }

    /// The first turn of the batch whose receipt an earlier turn holds. Any reused receipt with
    /// another payload is a conflict.
    fn recorded<I: Serialize, O>(&mut self, turns: &[Turn<I, O>]) -> Result<Option<Appended>, StoreError> {
        let mut recorded = None;
        for (index, turn) in turns.iter().enumerate() {
            let Some(original) = receipt(turn).and_then(|wanted| self.find_receipt(wanted)) else {
                continue;
            };
            let len = encode(
                turn.input().payload(),
                &mut self.payload_scratch,
                MAX_MESSAGE_BYTES,
            )?;
            let committed = self
                .bytes
                .iter()
                .skip(original.offset)
                .skip(original.len)
                .take(original.payload_len);
            if len != original.payload_len || !committed.eq(written(&self.payload_scratch, len)?) {
                return Err(StoreError::ReceiptConflict { index });
            }
            // At its own position, differing contents are a position conflict instead.
            if recorded.is_none() && original.first != turn.input().seq() {
                recorded = Some(Appended::AlreadyRecorded {
                    index,
                    original: TurnId::new(original.first).map_err(|_| StoreError::NotATurnEnd)?,
                    end: original.end,
                });
            }
        }
        Ok(recorded)
    }

    /// Add one turn behind the committed ones. The caller removes it again if the batch fails.
    fn stage<I: Serialize, O: Serialize>(&mut self, turn: &Turn<I, O>) -> Result<(), StoreError> {
        let len = self.codec.encode_turn(turn, &mut self.turn_scratch)?;
        let receipt = receipt(turn);
        let payload_len = match receipt {
            Some(_) => encode(
                turn.input().payload(),
                &mut self.payload_scratch,
                MAX_MESSAGE_BYTES,
            )?,
            None => 0,
        };
        let offset = self.bytes.len();
        let needed = offset.checked_add(len).and_then(|n| n.checked_add(payload_len));
        if self.turns.len() >= self.capacity.turns || needed.is_none_or(|n| n > self.capacity.bytes) {
            return Err(StoreError::CapacityReached);
        }
        self.bytes.extend_from_slice(written(&self.turn_scratch, len)?);
        self.bytes
            .extend_from_slice(written(&self.payload_scratch, payload_len)?);
        self.turns.push(Stored {
            first: turn.input().seq(),
            end: turn.footer().end,
            offset,
            len,
            receipt,
            payload_len,
        });
        Ok(())
    }

    fn commit<I: Serialize, O: Serialize>(
        &mut self,
        append: &Append<'_, I, O>,
    ) -> Result<Appended, StoreError> {
        let end = self.check_batch(append)?;
        if self.is_retry(append, end)? {
            return Ok(Appended::Retried { end });
        }
        // Receipts come first: a redelivery at a stale position is not a position conflict.
        if let Some(recorded) = self.recorded(append.turns)? {
            return Ok(recorded);
        }
        let committed_end = self.committed_end();
        if append.expected_end != committed_end {
            return Err(StoreError::PositionConflict { committed_end });
        }
        let room = self.capacity.obligations.saturating_sub(self.obligations.len());
        if append.obligations.len() > room {
            return Err(StoreError::CapacityReached);
        }
        let (turns, bytes) = (self.turns.len(), self.bytes.len());
        for turn in append.turns {
            if let Err(error) = self.stage(turn) {
                self.turns.truncate(turns);
                self.bytes.truncate(bytes);
                return Err(error);
            }
        }
        self.obligations
            .extend(append.obligations.iter().map(|owed| (*owed, None)));
        Ok(Appended::Committed { end })
    }

    fn publish<S: Serialize>(&mut self, snapshot: &Snapshot<S>) -> Result<(), StoreError> {
        if snapshot.stream_id() != self.stream_id || snapshot.manifest_id() != self.manifest_id {
            return Err(StoreError::WrongStream);
        }
        self.turns_through(snapshot.at())?;
        let len = self.codec.encode_snapshot(snapshot, &mut self.snapshot_scratch)?;
        if let Some(current) = self.published {
            if snapshot.at() < current.at {
                return Err(StoreError::SnapshotConflict);
            }
            if snapshot.at() == current.at {
                let same = written(&self.snapshot, current.len)? == written(&self.snapshot_scratch, len)?;
                return if same {
                    Ok(())
                } else {
                    Err(StoreError::SnapshotConflict)
                };
            }
        }
        std::mem::swap(&mut self.snapshot, &mut self.snapshot_scratch);
        self.published = Some(StoredSnapshot {
            at: snapshot.at(),
            len,
        });
        Ok(())
    }

    fn record_progress(&mut self, obligation: Obligation, progress: Progress) -> Result<(), StoreError> {
        let index = self
            .obligations
            .binary_search_by_key(&obligation, |(owed, _)| *owed)
            .map_err(|_| StoreError::UnknownObligation)?;
        if let Progress::Suppressed { by } = progress {
            let committed = self
                .turns
                .binary_search_by_key(&by.seq(), |turn| turn.first)
                .is_ok();
            if !committed || by.seq() <= obligation.seq {
                return Err(StoreError::InvalidSuppression);
            }
        }
        let Some((_, settled)) = self.obligations.get_mut(index) else {
            return Err(StoreError::UnknownObligation);
        };
        match settled {
            Some(current) if *current != progress => Err(StoreError::ProgressConflict),
            Some(_) | None => {
                *settled = Some(progress);
                Ok(())
            }
        }
    }
}

impl Journal for MemoryStore {
    async fn manifest(&mut self, out: &mut [u8]) -> Result<usize, StoreError> {
        copy_out(&self.manifest, out)
    }

    async fn append<I, O>(&mut self, append: Append<'_, I, O>) -> Result<Appended, StoreError>
    where
        I: Serialize + Sync,
        O: Serialize + Sync,
    {
        self.write(|store| store.commit(&append))
    }

    async fn read(
        &mut self,
        after: RecordSeq,
        bytes: &mut [u8],
        frames: &mut [Frame],
    ) -> Result<Page, StoreError> {
        let start = self.turns_through(after)?;
        let mut used = 0_usize;
        let mut count = 0_usize;
        for (turn, frame) in self.turns.iter().skip(start).zip(frames) {
            let document = written(self.bytes.get(turn.offset..).unwrap_or_default(), turn.len)?;
            let free = bytes.get_mut(used..).unwrap_or_default();
            match copy_out(document, free) {
                Ok(len) => used = used.saturating_add(len),
                // A page that already holds a turn ends before one that does not fit.
                Err(_) if count > 0 => break,
                Err(error) => return Err(error),
            }
            *frame = Frame {
                end: turn.end,
                len: turn.len,
            };
            count = count.saturating_add(1);
        }
        Ok(Page {
            turns: count,
            committed_end: self.committed_end(),
        })
    }
}

impl Snapshots for MemoryStore {
    async fn store_snapshot<S: Serialize + Sync>(
        &mut self,
        snapshot: &Snapshot<S>,
    ) -> Result<(), StoreError> {
        self.write(|store| store.publish(snapshot))
    }

    async fn latest_snapshot(&mut self, out: &mut [u8]) -> Result<Option<StoredSnapshot>, StoreError> {
        let Some(published) = self.published else {
            return Ok(None);
        };
        copy_out(written(&self.snapshot, published.len)?, out)?;
        Ok(Some(published))
    }
}

impl Deliveries for MemoryStore {
    async fn pending(
        &mut self,
        destination: Destination,
        after: RecordSeq,
        out: &mut [RecordSeq],
    ) -> Result<usize, StoreError> {
        let owed = self.obligations.iter().filter(|(owed, progress)| {
            owed.destination == destination && owed.seq > after && progress.is_none()
        });
        let mut count = 0_usize;
        for ((owed, _), slot) in owed.zip(out) {
            *slot = owed.seq;
            count = count.saturating_add(1);
        }
        Ok(count)
    }

    async fn settle(&mut self, obligation: Obligation, progress: Progress) -> Result<(), StoreError> {
        self.write(|store| store.record_progress(obligation, progress))
    }
}
