//! The representation every id shares. Nothing outside this crate sees it.

use std::cmp::Ordering;
use std::hash::{Hash, Hasher};

use crate::InvalidId;

/// Up to `N` bytes of visible ASCII; `N` is at most 255.
#[derive(Clone, Copy)]
pub(crate) struct Text<const N: usize> {
    len: u8,
    bytes: [u8; N],
}

impl<const N: usize> Text<N> {
    pub(crate) fn new(raw: &str) -> Result<Self, InvalidId> {
        let len = raw.len();
        if len == 0 {
            return Err(InvalidId::Empty);
        }
        let too_long = InvalidId::TooLong { len, max: N };
        let mut bytes = [0; N];
        let head = bytes.get_mut(..len).ok_or(too_long)?;
        if !raw.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(InvalidId::BadCharacter);
        }
        head.copy_from_slice(raw.as_bytes());
        let len = u8::try_from(len).map_err(|_| too_long)?;
        Ok(Self { len, bytes })
    }

    #[allow(
        clippy::expect_used,
        reason = "`new` is the only constructor and stores `len <= N` bytes of ASCII"
    )]
    pub(crate) fn as_str(&self) -> &str {
        self.bytes
            .get(..usize::from(self.len))
            .and_then(|head| std::str::from_utf8(head).ok())
            .expect("an id holds ASCII")
    }
}

impl<const N: usize> PartialEq for Text<N> {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl<const N: usize> Eq for Text<N> {}

impl<const N: usize> PartialOrd for Text<N> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<const N: usize> Ord for Text<N> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl<const N: usize> Hash for Text<N> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

/// Reads an id from a string without an intermediate allocation.
pub(crate) struct Visitor<T>(pub(crate) fn(&str) -> Result<T, InvalidId>);

impl<T> serde::de::Visitor<'_> for Visitor<T> {
    type Value = T;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("an id as a string")
    }

    fn visit_str<E: serde::de::Error>(self, raw: &str) -> Result<T, E> {
        (self.0)(raw).map_err(E::custom)
    }
}
