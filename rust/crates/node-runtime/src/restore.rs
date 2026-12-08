//! Rebuild a node from its journal before it runs live.

use journal::{Codec, CodecError, Frame, Journal, Manifest, RecordSeq, Snapshots, StoreError};
use node::{Durable, Engines, Node, NodeData, decode_snapshot, decode_turn};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::{Config, Replay, ReplayError, ReplaySetupError};

/// The most turns asked for in one page.
const PAGE_TURNS: usize = 32;

/// Where a restore begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreFrom {
    /// The latest snapshot, or genesis if there is none.
    LatestSnapshot,
    /// Replay all turns and use no snapshot, for example after one was refused.
    Genesis,
}

/// Why a node could not be rebuilt. Do not run it.
#[derive(Debug, thiserror::Error)]
pub enum RestoreFailure {
    #[error("cannot read the journal")]
    Store(#[from] StoreError),
    #[error("cannot decode the manifest")]
    Manifest(#[source] CodecError),
    #[error(transparent)]
    Setup(#[from] ReplaySetupError),
    #[error("cannot use the stored snapshot")]
    Snapshot(#[source] node::RestoreError),
    #[error("cannot decode the turn after {after:?}")]
    Turn {
        after: RecordSeq,
        #[source]
        source: node::RestoreError,
    },
    #[error(transparent)]
    Replay(#[from] ReplayError),
    #[error("the journal returned no turns before its committed end")]
    Incomplete,
    #[error("cannot reserve the restore buffers")]
    Memory,
}

fn buffer(len: usize) -> Result<Vec<u8>, RestoreFailure> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).map_err(|_| RestoreFailure::Memory)?;
    bytes.resize(len, 0);
    Ok(bytes)
}

/// Bring a new `node` to the journal's committed end: check the stored manifest against
/// `expected`, load a snapshot if `from` allows it, and replay the turns after it, checking each
/// as [`Replay`] does. Nothing is written or delivered, and historical holds are kept.
///
/// Own the stream exclusively before you call this, and pass the node and engines to
/// [`crate::Runner::try_new`] with the same `config`; its first turn halts the node.
pub async fn restore<N, E, J, C, D, L, B, K>(
    mut node: Node<N>,
    engines: E,
    journal: &mut J,
    expected: &Manifest<C, D, L, B, K>,
    config: &Config,
    from: RestoreFrom,
) -> Result<(Node<N>, E), RestoreFailure>
where
    N: Durable,
    E: Engines<N>,
    J: Journal + Snapshots,
    NodeData<N>: DeserializeOwned,
    C: Serialize + DeserializeOwned + PartialEq,
    D: Serialize + DeserializeOwned + PartialEq,
    L: Serialize + DeserializeOwned + PartialEq,
    B: Serialize + DeserializeOwned + PartialEq,
    K: Serialize + DeserializeOwned + PartialEq,
{
    let codec = Codec::new(config.limits);
    let mut stored = buffer(config.limits.manifest_bytes())?;
    let len = journal.manifest(&mut stored).await?;
    let document = stored.get(..len).ok_or(StoreError::Corrupt)?;
    let recorded: Manifest<C, D, L, B, K> = codec
        .decode_manifest(document)
        .map_err(RestoreFailure::Manifest)?;
    // Refuse another manifest before touching the snapshot.
    if recorded != *expected
        || recorded.stream_id() != config.stream
        || recorded.manifest_id() != config.manifest
    {
        return Err(ReplaySetupError::Manifest.into());
    }

    let mut after = RecordSeq::BEFORE_FIRST;
    if from == RestoreFrom::LatestSnapshot {
        let mut stored = buffer(config.limits.snapshot_bytes())?;
        if let Some(found) = journal.latest_snapshot(&mut stored).await? {
            let document = stored.get(..found.len).ok_or(StoreError::Corrupt)?;
            let mut scratch = buffer(found.len)?;
            let snapshot = decode_snapshot::<NodeData<N>>(codec, document, &mut scratch)
                .map_err(RestoreFailure::Snapshot)?;
            node.restore(config.stream, config.manifest, &snapshot)
                .map_err(RestoreFailure::Snapshot)?;
            after = snapshot.at();
        }
    }

    let mut replay = Replay::try_new(node, engines, &recorded, expected, config.source)?;
    let mut bytes = buffer(config.limits.turn_bytes())?;
    let mut scratch = buffer(config.limits.turn_bytes())?;
    let mut frames = [Frame::default(); PAGE_TURNS];
    loop {
        // A store checks here that the snapshot's position is a committed turn end.
        let page = journal.read(after, &mut bytes, &mut frames).await?;
        let mut rest = bytes.as_slice();
        for frame in frames.iter().take(page.turns) {
            let (document, next) = rest.split_at_checked(frame.len).ok_or(StoreError::Corrupt)?;
            rest = next;
            let turn = decode_turn(codec, document, &mut scratch)
                .map_err(|source| RestoreFailure::Turn { after, source })?;
            replay.turn(&turn)?;
            after = frame.end;
        }
        if after == page.committed_end {
            break;
        }
        if page.turns == 0 {
            return Err(RestoreFailure::Incomplete);
        }
    }
    Ok(replay.into_parts())
}
