//! Serde field adapters for durable DTOs. Use `#[serde(with = "journal::wire::timestamp")]`,
//! `source` or `decimal` on the corresponding field. Decimal amounts are JSON strings;
//! integers and floating-point JSON numbers are refused.

use serde::{Deserialize, Deserializer};

// Serde structs otherwise also accept positional JSON arrays. Journal objects have named fields.
pub(crate) fn object<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct ObjectVisitor<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for ObjectVisitor<T> {
        type Value = T;
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an object with named fields")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
        }
    }
    deserializer.deserialize_map(ObjectVisitor(std::marker::PhantomData))
}

pub(crate) fn decode_object<'de, T: Deserialize<'de>>(input: &'de [u8]) -> Result<T, serde_json::Error> {
    let mut deserializer = serde_json::Deserializer::from_slice(input);
    let value = object(&mut deserializer)?;
    deserializer.end()?;
    Ok(value)
}

// A nullable field is still required: missing and explicit null are not interchangeable.
pub(crate) fn required_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer)
}

pub mod timestamp {
    use clock::Timestamp;
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(value: &Timestamp, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_i64(value.unix_nanos())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Timestamp, D::Error> {
        i64::deserialize(deserializer).map(Timestamp::from_unix_nanos)
    }
}

pub mod source {
    use market_data::SourceTag;
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(value: &SourceTag, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u16(value.get())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<SourceTag, D::Error> {
        u16::deserialize(deserializer).map(SourceTag::new)
    }
}

pub mod decimal {
    use std::io::Write;

    use rust_decimal::Decimal;
    use serde::{Deserializer, Serializer, de};
    pub fn serialize<S: Serializer>(value: &Decimal, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&value.normalize())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Decimal, D::Error> {
        struct DecimalVisitor;
        impl de::Visitor<'_> for DecimalVisitor {
            type Value = Decimal;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a normalized exact decimal string")
            }
            fn visit_str<E: de::Error>(self, text: &str) -> Result<Decimal, E> {
                let value = Decimal::from_str_exact(text).map_err(E::custom)?;
                // Compare with the encoder's spelling, without another parser or an allocation.
                // Decimal needs at most 31 bytes: sign, 29 digits and a decimal point.
                let mut bytes = [0; 31];
                let capacity = bytes.len();
                let mut buffer = bytes.as_mut_slice();
                write!(&mut buffer, "{}", value.normalize()).map_err(E::custom)?;
                let len = capacity.saturating_sub(buffer.len());
                if bytes.get(..len) != Some(text.as_bytes()) {
                    return Err(E::custom("decimal string must use normalized spelling"));
                }
                Ok(value)
            }
        }
        deserializer.deserialize_str(DecimalVisitor)
    }
}
