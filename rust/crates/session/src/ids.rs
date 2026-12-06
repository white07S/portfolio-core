//! Identifiers carried in every message: who speaks (CompId), in which order (SeqNum), and
//! which probe an answer belongs to (TestReqId).

use std::fmt;
use std::sync::Arc;

/// Longest accepted CompId, in bytes.
pub const MAX_COMP_ID_LEN: usize = 32;

/// A session party's name (FIX SenderCompID / TargetCompID): 1 to 32 ASCII letters, digits,
/// `-`, `_` or `.`. Not an operating-system identity; the transport authenticates the peer.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CompId(Arc<str>);

/// Why a string is not a [`CompId`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidCompId {
    Empty,
    TooLong { len: usize },
    BadCharacter,
}

impl fmt::Display for InvalidCompId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("a CompId must not be empty"),
            Self::TooLong { len } => {
                write!(f, "a CompId has at most {MAX_COMP_ID_LEN} bytes, got {len}")
            }
            Self::BadCharacter => f.write_str("a CompId holds only ASCII letters, digits, '-', '_' and '.'"),
        }
    }
}

impl std::error::Error for InvalidCompId {}

impl CompId {
    pub fn new(raw: &str) -> Result<Self, InvalidCompId> {
        if raw.is_empty() {
            return Err(InvalidCompId::Empty);
        }
        if raw.len() > MAX_COMP_ID_LEN {
            return Err(InvalidCompId::TooLong { len: raw.len() });
        }
        if !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(InvalidCompId::BadCharacter);
        }
        Ok(Self(Arc::from(raw)))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CompId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// MsgSeqNum (34): starts at 1 on every connection. Zero is not a sequence number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SeqNum(u64);

impl SeqNum {
    pub const FIRST: Self = Self(1);
    /// What a party expects after the Logon.
    pub(crate) const AFTER_LOGON: Self = Self(2);

    /// `None` for zero.
    #[must_use]
    pub const fn new(n: u64) -> Option<Self> {
        if n == 0 { None } else { Some(Self(n)) }
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    /// The following number; `None` after `u64::MAX`, when a connection has used every number.
    #[must_use]
    pub const fn next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(n) => Some(Self(n)),
            None => None,
        }
    }
}

impl fmt::Display for SeqNum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// TestReqID (112): names a TestRequest so its answering Heartbeat can be matched to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TestReqId(u32);

impl TestReqId {
    #[must_use]
    pub const fn new(id: u32) -> Self {
        Self(id)
    }

    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }

    /// The id after this one, wrapping at `u32::MAX`.
    #[must_use]
    pub const fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comp_id_accepts_only_short_plain_names() {
        assert_eq!(
            CompId::new("acme-oms_1.0").map(|c| c.to_string()),
            Ok("acme-oms_1.0".into())
        );
        assert_eq!(CompId::new(""), Err(InvalidCompId::Empty));
        assert!(CompId::new(&"a".repeat(MAX_COMP_ID_LEN)).is_ok());
        assert_eq!(
            CompId::new(&"a".repeat(MAX_COMP_ID_LEN + 1)),
            Err(InvalidCompId::TooLong { len: 33 })
        );
        for bad in ["a b", "a\"b", "a\\b", "é", "a\nb"] {
            assert_eq!(CompId::new(bad), Err(InvalidCompId::BadCharacter), "{bad:?}");
        }
    }

    #[test]
    fn sequence_numbers_start_at_one_and_run_out_after_the_last() {
        assert_eq!(SeqNum::new(0), None);
        assert_eq!(SeqNum::new(1), Some(SeqNum::FIRST));
        assert_eq!(SeqNum::FIRST.next().map(SeqNum::get), Some(2));
        assert_eq!(SeqNum::new(u64::MAX).and_then(SeqNum::next), None);
        assert_eq!(TestReqId::new(u32::MAX).next(), TestReqId::new(0));
    }
}
