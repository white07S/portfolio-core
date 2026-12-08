use serde::{Deserialize, Serialize};

use crate::Invalid;

/// A stream position. Zero is the boundary before the first record, never a record itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct RecordSeq(u64);

impl RecordSeq {
    pub const BEFORE_FIRST: Self = Self(0);
    pub const FIRST: Self = Self(1);
    pub const MAX: Self = Self(i64::MAX as u64);

    pub const fn new(value: u64) -> Result<Self, Invalid> {
        if value <= Self::MAX.0 {
            Ok(Self(value))
        } else {
            Err(Invalid::Position)
        }
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Check the entire reservation before admitting a turn, including its fault slots.
    pub fn checked_add(self, count: u64) -> Result<Self, Invalid> {
        self.0
            .checked_add(count)
            .and_then(|value| Self::new(value).ok())
            .ok_or(Invalid::Exhausted)
    }

    pub fn next(self) -> Result<Self, Invalid> {
        self.checked_add(1)
    }
}

impl TryFrom<u64> for RecordSeq {
    type Error = Invalid;
    fn try_from(value: u64) -> Result<Self, Invalid> {
        Self::new(value)
    }
}
impl From<RecordSeq> for u64 {
    fn from(value: RecordSeq) -> Self {
        value.get()
    }
}

/// The nonzero sequence of a turn's input, distinct from a venue sequence number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "RecordSeq", into = "RecordSeq")]
pub struct TurnId(RecordSeq);
impl TurnId {
    pub fn new(input: RecordSeq) -> Result<Self, Invalid> {
        if input == RecordSeq::BEFORE_FIRST {
            Err(Invalid::ZeroPosition)
        } else {
            Ok(Self(input))
        }
    }
    #[must_use]
    pub const fn seq(self) -> RecordSeq {
        self.0
    }
}
impl TryFrom<RecordSeq> for TurnId {
    type Error = Invalid;
    fn try_from(value: RecordSeq) -> Result<Self, Invalid> {
        Self::new(value)
    }
}
impl From<TurnId> for RecordSeq {
    fn from(value: TurnId) -> Self {
        value.seq()
    }
}

macro_rules! identity {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name([u8; 16]);
        impl $name {
            #[must_use]
            pub const fn new(bytes: [u8; 16]) -> Self {
                Self(bytes)
            }
            #[must_use]
            pub const fn bytes(self) -> [u8; 16] {
                self.0
            }
        }
    };
}
identity!(
    StreamId,
    "Persistent 128-bit stream identity, encoded as exactly 16 ordered bytes."
);
identity!(
    ManifestId,
    "Immutable manifest identity, encoded as exactly 16 ordered bytes."
);

macro_rules! text_identity {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(ids::ExecutionId);
        impl $name {
            pub fn new(text: &str) -> Result<Self, ids::InvalidId> {
                ids::ExecutionId::new(text).map(Self)
            }
            #[must_use]
            pub fn as_str(&self) -> &str {
                self.0.as_str()
            }
        }
    };
}
text_identity!(
    SourceKey,
    "Source delivery identity: 1–64 visible ASCII bytes, scoped by source and stream."
);
text_identity!(
    BuildId,
    "Strategy or build identity: 1–64 visible ASCII bytes; no interpretation as a version."
);
