//! Identifiers: one type per kind, so one kind cannot be passed as another.
//!
//! Every text id is a `Copy` value that never allocates. It holds visible ASCII (no spaces), is built
//! from text with [validation](InvalidId), is read back with `as_str`, orders as its text does,
//! and is a JSON string on the wire. The representation is private.
//!
//! An id that does not fit is refused, never truncated or hashed.
//!
//! ```
//! use ids::{ClientOrderId, InvalidId};
//!
//! let order = ClientOrderId::new("order-1")?;
//! assert_eq!(order.as_str(), "order-1");
//! assert_eq!(ClientOrderId::new("order 1"), Err(InvalidId::BadCharacter));
//! # Ok::<(), InvalidId>(())
//! ```

mod phase;
mod text;

pub use phase::{ExecutionPhase, PhaseId, SessionId};

/// Why a text is not an id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidId {
    #[error("must not be empty")]
    Empty,
    /// `len` and `max` are in bytes.
    #[error("has at most {max} bytes, got {len}")]
    TooLong { len: usize, max: usize },
    #[error("holds only visible ASCII characters, no spaces")]
    BadCharacter,
}

macro_rules! id {
    ($(#[$meta:meta])* $name:ident, $capacity:literal) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(text::Text<$capacity>);

        impl $name {
            /// Checks `raw` and copies it; at most
            #[doc = concat!(stringify!($capacity), " bytes.")]
            pub fn new(raw: impl AsRef<str>) -> Result<Self, InvalidId> {
                text::Text::new(raw.as_ref()).map(Self)
            }

            #[must_use]
            pub fn as_str(&self) -> &str {
                self.0.as_str()
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_tuple(stringify!($name)).field(&self.as_str()).finish()
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                deserializer.deserialize_str(text::Visitor(|raw| Self::new(raw)))
            }
        }
    };
}

id! {
    /// The venue's identity of one execution (one fill). The same execution reported twice
    /// carries the same id.
    ExecutionId, 64
}

id! {
    /// The identity of one fee, chosen by whoever reports it. A fee reported twice carries the
    /// same id; it is independent of the execution the fee names.
    FeeId, 64
}

id! {
    /// The identity of one cash movement, chosen by whoever reports it. A movement reported
    /// twice carries the same id; it is independent of fee ids and of the movement's kind.
    MovementId, 64
}

id! {
    /// A bounded reference to the source record that backs an accounting input, such as a venue
    /// transaction or report row.
    EvidenceId, 64
}

id! {
    /// The venue's identity of one order.
    VenueOrderId, 64
}

id! {
    /// An account, as the venue names it.
    AccountId, 32
}

id! {
    /// An instrument, as the venue or the program names it.
    InstrumentId, 32
}

id! {
    /// A venue, as the program names it.
    VenueId, 32
}

id! {
    /// The identity of one order, chosen by the party that places it. Place, modify and cancel
    /// commands for the order all carry it.
    ClientOrderId, 36
}

id! {
    /// The identity of one command. A command that is sent again after an unknown outcome keeps
    /// its id, so the receiver can recognise it; place, modify and cancel never share one.
    CommandId, 36
}

/// The registration number of a strategy in the manifest. Limits, reservations and attributed
/// positions are keyed by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StrategyTag(pub u16);

/// An authenticated principal, mapped to a tag at the port. Controls' roles and scopes are keyed
/// by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PrincipalTag(pub u16);
