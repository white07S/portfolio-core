#![doc = include_str!("../README.md")]

mod codec;
mod identity;
mod memory;
mod record;
mod state;
mod store;
#[cfg(feature = "test-support")]
pub mod test_support;
pub mod wire;

pub use codec::{Codec, CodecError, Limits, MAX_MESSAGE_BYTES};
pub use identity::{BuildId, ManifestId, RecordSeq, SourceKey, StreamId, TurnId};
pub use memory::{Capacity, Fault, MemoryStore};
pub use record::{Disposition, Footer, Record, RecordKind, Turn};
pub use state::{Manifest, ManifestData, Snapshot};
pub use store::{
    Append, Appended, Deliveries, Destination, Frame, Journal, Obligation, Page, Progress, Snapshots,
    StoreError, StoredSnapshot,
};

/// A logical framing or configuration violation, independent of JSON syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Invalid {
    #[error("journal position must be at most i64::MAX")]
    Position,
    #[error("a record or turn must have a nonzero position")]
    ZeroPosition,
    #[error("journal sequence exhausted")]
    Exhausted,
    #[error("record kind, position, cause or output index is inconsistent")]
    Record,
    #[error("turn records do not share their stream, turn and processing time in sequence")]
    Turn,
    #[error("footer count or end does not match the turn")]
    Footer,
    #[error("a byte limit must be positive and the turn capacity must fit journal positions")]
    Limits,
    #[error("unsupported schema version")]
    Version,
}

/// Serialized as the explicit integer `N`; never defaulted on a missing field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct SchemaVersion<const N: u32>;

impl<const N: u32> TryFrom<u32> for SchemaVersion<N> {
    type Error = Invalid;
    fn try_from(value: u32) -> Result<Self, Invalid> {
        if value == N {
            Ok(Self)
        } else {
            Err(Invalid::Version)
        }
    }
}

impl<const N: u32> From<SchemaVersion<N>> for u32 {
    fn from(_: SchemaVersion<N>) -> Self {
        N
    }
}

/// The version of the records' layout, and of manifests and snapshots.
type Version = SchemaVersion<1>;
/// The version of the messages a record's payload carries.
type MessageVersion = SchemaVersion<3>;
