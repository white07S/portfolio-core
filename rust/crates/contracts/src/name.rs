//! The envelope's text fields, checked once when they are made or read.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Longest accepted name, in bytes.
const MAX_LEN: usize = 256;

/// Why a string is not an [`EventId`], [`Source`], [`Subject`], [`ClientOrderId`], [`CommandId`]
/// or [`ExecutionId`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidName {
    #[error("must not be empty")]
    Empty,
    #[error("has at most {MAX_LEN} bytes, got {len}")]
    TooLong { len: usize },
    #[error("holds only visible ASCII characters, no spaces")]
    BadCharacter,
    #[error("a subject names one subject, it holds no wildcard")]
    Wildcard,
}

fn check(raw: &str) -> Result<(), InvalidName> {
    if raw.is_empty() {
        return Err(InvalidName::Empty);
    }
    if raw.len() > MAX_LEN {
        return Err(InvalidName::TooLong { len: raw.len() });
    }
    if !raw.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(InvalidName::BadCharacter);
    }
    Ok(())
}

macro_rules! name {
    ($(#[$meta:meta])* $name:ident, $extra:expr) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn new(raw: impl Into<String>) -> Result<Self, InvalidName> {
                let raw = raw.into();
                check(&raw)?;
                let extra: fn(&str) -> Result<(), InvalidName> = $extra;
                extra(&raw)?;
                Ok(Self(raw))
            }

            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = InvalidName;
            fn try_from(raw: String) -> Result<Self, InvalidName> {
                Self::new(raw)
            }
        }

        impl From<$name> for String {
            fn from(n: $name) -> String {
                n.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

name! {
    /// An event's identity, chosen by its publisher. Also the broker's message id: publishing the
    /// same id twice is one event.
    EventId, |_| Ok(())
}

name! {
    /// The service that published an event.
    Source, |_| Ok(())
}

name! {
    /// The broker subject an event is published on. Dot-separated tokens; no wildcards.
    Subject,
    |raw| if raw.contains(['*', '>']) { Err(InvalidName::Wildcard) } else { Ok(()) }
}

name! {
    /// The identity of one order, chosen by the party that places it. Place, modify and cancel
    /// commands for the order all carry it.
    ClientOrderId, |_| Ok(())
}

name! {
    /// The identity of one command. A command that is sent again after an unknown outcome keeps
    /// its id, so the receiver can recognise it; place, modify and cancel never share one.
    CommandId, |_| Ok(())
}

name! {
    /// The venue's identity of one execution (one fill). The same execution reported twice
    /// carries the same id.
    ExecutionId, |_| Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_short_visible_ascii() {
        assert!(EventId::new("0197-abc").is_ok());
        assert_eq!(Source::new(""), Err(InvalidName::Empty));
        assert_eq!(Source::new("a b"), Err(InvalidName::BadCharacter));
        assert_eq!(Source::new("é"), Err(InvalidName::BadCharacter));
        assert_eq!(
            EventId::new("a".repeat(MAX_LEN + 1)),
            Err(InvalidName::TooLong { len: MAX_LEN + 1 })
        );
        assert!(Subject::new("events.session.logon").is_ok());
        assert_eq!(Subject::new("events.*"), Err(InvalidName::Wildcard));
        assert_eq!(Subject::new("events.>"), Err(InvalidName::Wildcard));
    }
}
