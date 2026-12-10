//! What the saved forms of the risk and controls partitions share: their version, and the
//! adapters that put the engines' own types in a list or an option without copying them, so that
//! encoding a snapshot allocates nothing.

use clock::Timestamp;
use journal::wire::timestamp;
use money::Quantity;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::wire::quantity;

/// The version of the saved form of the risk and controls partitions.
pub(crate) const VERSION: u32 = 1;

/// A type with a saved form, given by a serde adapter.
pub(crate) trait Form: Sized {
    fn write<S: Serializer>(value: &Self, serializer: S) -> Result<S::Ok, S::Error>;
    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error>;
}

/// Implements [`Form`] with a module or a remote definition that has `serialize` and
/// `deserialize`.
macro_rules! form {
    ($($type:ty => $adapter:ident),+ $(,)?) => {$(
        impl $crate::saved::Form for $type {
            fn write<S: serde::Serializer>(value: &Self, serializer: S) -> Result<S::Ok, S::Error> {
                $adapter::serialize(value, serializer)
            }

            fn read<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                $adapter::deserialize(deserializer)
            }
        }
    )+};
}
pub(crate) use form;

form!(Timestamp => timestamp, Quantity => quantity);

struct Borrowed<'a, T>(&'a T);

impl<T: Form> Serialize for Borrowed<'_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        T::write(self.0, serializer)
    }
}

struct Owned<T>(T);

impl<'de, T: Form> Deserialize<'de> for Owned<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::read(deserializer).map(Self)
    }
}

impl<T: Form> Form for Option<T> {
    fn write<S: Serializer>(value: &Self, serializer: S) -> Result<S::Ok, S::Error> {
        value.as_ref().map(Borrowed).serialize(serializer)
    }

    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Option::<Owned<T>>::deserialize(deserializer)?.map(|value| value.0))
    }
}

/// `#[serde(with = "option")]` for an optional [`Form`]. The field itself is required.
pub(crate) mod option {
    use super::*;

    pub(crate) fn serialize<T: Form, S: Serializer>(
        value: &Option<T>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        Form::write(value, serializer)
    }

    pub(crate) fn deserialize<'de, T: Form, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<T>, D::Error> {
        Form::read(deserializer)
    }
}

/// `#[serde(with = "list")]` for a list of a [`Form`].
pub(crate) mod list {
    use super::*;

    pub(crate) fn serialize<T: Form, S: Serializer>(value: &[T], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(value.iter().map(Borrowed))
    }

    pub(crate) fn deserialize<'de, T: Form, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<T>, D::Error> {
        Ok(Vec::<Owned<T>>::deserialize(deserializer)?
            .into_iter()
            .map(|value| value.0)
            .collect())
    }
}
