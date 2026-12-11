use serde::{Deserialize, Serialize};

use crate::{BuildId, Invalid, ManifestId, RecordSeq, SchemaVersion, StreamId, Version};

/// The composed startup data. Each parameter is a strict, version-1 durable DTO, not live state.
/// Collections use ordered arrays; their ordering is part of the schema supplied by the caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestData<C, D, L, B, K> {
    pub configuration: C,
    pub definitions: D,
    pub calendar: L,
    pub initial_balances: B,
    pub strategy_id: BuildId,
    pub build_id: BuildId,
    pub initial_counters: K,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum ManifestKind {
    #[serde(rename = "manifest")]
    Manifest,
}

/// Immutable startup manifest. Persist before the first turn; changing it requires migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest<C, D, L, B, K> {
    format_version: Version,
    manifest_version: Version,
    kind: ManifestKind,
    stream_id: StreamId,
    manifest_id: ManifestId,
    #[serde(
        deserialize_with = "crate::wire::object",
        bound(deserialize = "ManifestData<C, D, L, B, K>: Deserialize<'de>")
    )]
    data: ManifestData<C, D, L, B, K>,
}
impl<C, D, L, B, K> Manifest<C, D, L, B, K> {
    #[must_use]
    pub fn new(stream_id: StreamId, manifest_id: ManifestId, data: ManifestData<C, D, L, B, K>) -> Self {
        Self {
            format_version: SchemaVersion,
            manifest_version: SchemaVersion,
            kind: ManifestKind::Manifest,
            stream_id,
            manifest_id,
            data,
        }
    }
    pub fn stream_id(&self) -> StreamId {
        self.stream_id
    }
    pub fn manifest_id(&self) -> ManifestId {
        self.manifest_id
    }
    pub fn data(&self) -> &ManifestData<C, D, L, B, K> {
        &self.data
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum SnapshotKind {
    #[serde(rename = "snapshot")]
    Snapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotData<S> {
    format_version: Version,
    state_version: Version,
    kind: SnapshotKind,
    stream_id: StreamId,
    manifest_id: ManifestId,
    at: RecordSeq,
    state: S,
}

/// Complete composed state at a committed turn end, never a partial cache or a capability.
/// The store must verify that `at` is a committed boundary in this stream and manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Snapshot<S>(SnapshotData<S>);
impl<S> Snapshot<S> {
    pub fn new(
        stream_id: StreamId,
        manifest_id: ManifestId,
        at: RecordSeq,
        state: S,
    ) -> Result<Self, Invalid> {
        if at == RecordSeq::BEFORE_FIRST {
            return Err(Invalid::ZeroPosition);
        }
        Ok(Self(SnapshotData {
            format_version: SchemaVersion,
            state_version: SchemaVersion,
            kind: SnapshotKind::Snapshot,
            stream_id,
            manifest_id,
            at,
            state,
        }))
    }
    pub fn stream_id(&self) -> StreamId {
        self.0.stream_id
    }
    pub fn manifest_id(&self) -> ManifestId {
        self.0.manifest_id
    }
    pub fn at(&self) -> RecordSeq {
        self.0.at
    }
    pub fn state(&self) -> &S {
        &self.0.state
    }
}
impl<'de, S: Deserialize<'de>> Deserialize<'de> for Snapshot<S> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let data: SnapshotData<S> = crate::wire::object(deserializer)?;
        if data.at == RecordSeq::BEFORE_FIRST {
            return Err(serde::de::Error::custom(Invalid::ZeroPosition));
        }
        Ok(Self(data))
    }
}
