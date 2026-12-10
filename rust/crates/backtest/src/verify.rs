//! The self-check: a written journal replayed from genesis and from a snapshot.

use std::sync::Arc;

use controls_engine::Detector;
use ids::StrategyTag;
use journal::{
    Append, Appended, BuildId, Codec, CodecError, Frame, Invalid, Journal, Limits, ManifestId, Page,
    RecordSeq, Snapshot, Snapshots, StoreError, StoredSnapshot, StreamId,
};
use node::{Node, Production, ProductionChain};
use node_runtime::RestoreFrom;
use serde::Serialize;
use strategy_engine::Strategy;

use crate::{Finished, NodeSetup, ReplayRefused};

/// The whole state of a run's node at one committed turn end, as the canonical snapshot document
/// of it. Equal states have equal bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunState {
    at: RecordSeq,
    document: Vec<u8>,
}

/// Why the state of a node could not be written down.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("the node has no committed turn")]
    Position(#[from] Invalid),
    #[error("cannot encode the snapshot within the journal's limits")]
    Encode(#[from] CodecError),
}

/// What a replay is composed with, as [`crate::Backtest`] takes it.
pub struct Verify<'a, F> {
    pub node: &'a NodeSetup,
    /// Makes the run's strategies anew; each replay starts with its own.
    pub strategies: F,
    pub detectors: &'a [Arc<dyn Detector>],
    pub runtime: &'a node_runtime::Config,
    pub strategy_id: BuildId,
    pub build_id: BuildId,
}

/// Why a run's journal did not check out.
#[derive(Debug, thiserror::Error)]
pub enum VerifyError {
    /// A replay did not start, or a turn came out differently.
    #[error(transparent)]
    Replay(#[from] ReplayRefused),
    #[error("the journal failed")]
    Store(#[from] StoreError),
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
    /// Every turn matched, but the replayed node does not end as the run's did.
    #[error("the state replayed from {from:?} is not the state the run ended in")]
    State { from: RestoreFrom },
}

/// The state of `node` now.
pub(crate) fn state_of(
    node: &Node<ProductionChain>,
    stream: StreamId,
    manifest: ManifestId,
    limits: Limits,
) -> Result<RunState, SnapshotError> {
    let mut data = node.empty_data();
    let snapshot = node.snapshot(stream, manifest, &mut data)?;
    let mut document = vec![0; limits.snapshot_bytes()];
    let len = Codec::new(limits).encode_snapshot(&snapshot, &mut document)?;
    document.truncate(len);
    Ok(RunState {
        at: snapshot.at(),
        document,
    })
}

impl<J: Journal + Send> Finished<J> {
    /// Replays the journal the run wrote, from genesis and from a snapshot taken half way
    /// through it. Both replays must reproduce every recorded output and end in
    /// [`Finished::state`]. The journal is only read; the snapshot is held in memory.
    ///
    /// # Errors
    /// [`VerifyError`] for the first replay that does not start, differs or ends elsewhere.
    pub async fn verify<S, F>(&mut self, mut verify: Verify<'_, F>) -> Result<(), VerifyError>
    where
        S: Strategy,
        F: FnMut() -> Vec<(StrategyTag, S)>,
    {
        let runtime = verify.runtime;
        let half = half_way(&mut self.journal, runtime, self.turns).await?;
        let mut view = View {
            journal: &mut self.journal,
            end: None,
            snapshot: None,
        };

        let (node, _) = verify.replay(&mut view, RestoreFrom::Genesis).await?;
        same(&node, &self.state, runtime, RestoreFrom::Genesis)?;

        view.end = Some(half);
        let (node, _) = verify.replay(&mut view, RestoreFrom::Genesis).await?;
        view.snapshot = Some(state_of(&node, runtime.stream, runtime.manifest, runtime.limits)?);

        view.end = None;
        let (node, _) = verify.replay(&mut view, RestoreFrom::LatestSnapshot).await?;
        same(&node, &self.state, runtime, RestoreFrom::LatestSnapshot)
    }
}

impl<F> Verify<'_, F> {
    async fn replay<S, J>(
        &mut self,
        journal: &mut J,
        from: RestoreFrom,
    ) -> Result<(Node<ProductionChain>, Production<S>), ReplayRefused>
    where
        S: Strategy,
        J: Journal + Snapshots,
        F: FnMut() -> Vec<(StrategyTag, S)>,
    {
        self.node
            .replay(
                journal,
                (self.strategies)(),
                self.detectors,
                self.runtime,
                self.strategy_id,
                self.build_id,
                from,
            )
            .await
    }
}

fn same(
    node: &Node<ProductionChain>,
    expected: &RunState,
    runtime: &node_runtime::Config,
    from: RestoreFrom,
) -> Result<(), VerifyError> {
    if state_of(node, runtime.stream, runtime.manifest, runtime.limits)? == *expected {
        Ok(())
    } else {
        Err(VerifyError::State { from })
    }
}

/// The end of the middle turn of a journal of `turns` turns.
async fn half_way<J: Journal>(
    journal: &mut J,
    runtime: &node_runtime::Config,
    turns: u64,
) -> Result<RecordSeq, StoreError> {
    let mut left = (turns / 2).max(1);
    let mut bytes = vec![0; runtime.limits.turn_bytes()];
    let mut frames = [Frame::default(); 32];
    let mut after = RecordSeq::BEFORE_FIRST;
    loop {
        let page = journal.read(after, &mut bytes, &mut frames).await?;
        for frame in frames.iter().take(page.turns) {
            after = frame.end;
            left = left.saturating_sub(1);
            if left == 0 {
                return Ok(after);
            }
        }
        if page.turns == 0 {
            return Ok(after);
        }
    }
}

/// A journal read up to `end`, with a snapshot of its own, so that [`node_runtime::restore`]
/// does both replays without a write to the journal.
pub(crate) struct View<'a, J> {
    pub(crate) journal: &'a mut J,
    /// The turn end to stop at; `None` for the committed end.
    pub(crate) end: Option<RecordSeq>,
    pub(crate) snapshot: Option<RunState>,
}

impl<J: Journal + Send> Journal for View<'_, J> {
    async fn manifest(&mut self, out: &mut [u8]) -> Result<usize, StoreError> {
        self.journal.manifest(out).await
    }

    async fn append<I, O>(&mut self, _: Append<'_, I, O>) -> Result<Appended, StoreError>
    where
        I: Serialize + Sync,
        O: Serialize + Sync,
    {
        // Read only.
        Err(StoreError::Unavailable)
    }

    async fn read(
        &mut self,
        after: RecordSeq,
        bytes: &mut [u8],
        frames: &mut [Frame],
    ) -> Result<Page, StoreError> {
        let mut page = self.journal.read(after, bytes, frames).await?;
        if let Some(end) = self.end {
            page.turns = frames
                .iter()
                .take(page.turns)
                .take_while(|frame| frame.end <= end)
                .count();
            page.committed_end = end;
        }
        Ok(page)
    }
}

impl<J: Send> Snapshots for View<'_, J> {
    async fn store_snapshot<S: Serialize + Sync>(&mut self, _: &Snapshot<S>) -> Result<(), StoreError> {
        // Read only.
        Err(StoreError::Unavailable)
    }

    async fn latest_snapshot(&mut self, out: &mut [u8]) -> Result<Option<StoredSnapshot>, StoreError> {
        let Some(RunState { at, document }) = &self.snapshot else {
            return Ok(None);
        };
        let required = document.len();
        out.get_mut(..required)
            .ok_or(StoreError::BufferTooSmall { required })?
            .copy_from_slice(document);
        Ok(Some(StoredSnapshot {
            at: *at,
            len: required,
        }))
    }
}
