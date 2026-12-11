use clock::Timestamp;
use market_data::SourceTag;
use serde::{Deserialize, Serialize};

use crate::{
    Invalid, ManifestId, MessageVersion, RecordSeq, SchemaVersion, SourceKey, StreamId, TurnId, Version, wire,
};

/// Stable wire roles, independent of Rust discriminants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecordKind {
    #[serde(rename = "input")]
    Input,
    #[serde(rename = "output")]
    Output,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordData<P> {
    format_version: Version,
    message_version: MessageVersion,
    kind: RecordKind,
    stream_id: StreamId,
    seq: RecordSeq,
    turn_id: TurnId,
    #[serde(deserialize_with = "wire::required_option")]
    cause_seq: Option<RecordSeq>,
    #[serde(deserialize_with = "wire::required_option")]
    output_index: Option<u64>,
    #[serde(with = "wire::timestamp")]
    now: Timestamp,
    #[serde(with = "wire::source")]
    source: SourceTag,
    #[serde(deserialize_with = "wire::required_option")]
    source_key: Option<SourceKey>,
    payload: P,
}

/// Validated record metadata and plain, typed durable data. Never an engine capability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Record<P>(RecordData<P>);

impl<P> Record<P> {
    pub fn input(
        stream_id: StreamId,
        seq: RecordSeq,
        now: Timestamp,
        source: SourceTag,
        source_key: Option<SourceKey>,
        payload: P,
    ) -> Result<Self, Invalid> {
        Ok(Self(RecordData {
            format_version: SchemaVersion,
            message_version: SchemaVersion,
            kind: RecordKind::Input,
            stream_id,
            seq,
            turn_id: TurnId::new(seq)?,
            cause_seq: None,
            output_index: None,
            now,
            source,
            source_key,
            payload,
        }))
    }

    /// Output indices start at zero. Stream, time and cause come from the input.
    pub fn output<I>(input: &Record<I>, index: u64, source: SourceTag, payload: P) -> Result<Self, Invalid> {
        if input.kind() != RecordKind::Input {
            return Err(Invalid::Record);
        }
        let offset = index.checked_add(1).ok_or(Invalid::Exhausted)?;
        Ok(Self(RecordData {
            format_version: SchemaVersion,
            message_version: SchemaVersion,
            kind: RecordKind::Output,
            stream_id: input.stream_id(),
            seq: input.seq().checked_add(offset)?,
            turn_id: input.turn_id(),
            cause_seq: Some(input.seq()),
            output_index: Some(index),
            now: input.now(),
            source,
            source_key: None,
            payload,
        }))
    }

    pub fn kind(&self) -> RecordKind {
        self.0.kind
    }
    pub fn stream_id(&self) -> StreamId {
        self.0.stream_id
    }
    pub fn seq(&self) -> RecordSeq {
        self.0.seq
    }
    pub fn turn_id(&self) -> TurnId {
        self.0.turn_id
    }
    pub fn cause_seq(&self) -> Option<RecordSeq> {
        self.0.cause_seq
    }
    pub fn output_index(&self) -> Option<u64> {
        self.0.output_index
    }
    pub fn now(&self) -> Timestamp {
        self.0.now
    }
    pub fn source(&self) -> SourceTag {
        self.0.source
    }
    pub fn source_key(&self) -> Option<SourceKey> {
        self.0.source_key
    }
    pub fn payload(&self) -> &P {
        &self.0.payload
    }

    pub(crate) fn decode_json<'de>(input: &'de [u8]) -> Result<Self, serde_json::Error>
    where
        P: Deserialize<'de>,
    {
        let record = Self(wire::decode_object(input)?);
        record.validate().map_err(serde::de::Error::custom)?;
        Ok(record)
    }

    fn validate(&self) -> Result<(), Invalid> {
        let data = &self.0;
        match data.kind {
            RecordKind::Input => {
                if data.seq != data.turn_id.seq() || data.cause_seq.is_some() || data.output_index.is_some() {
                    return Err(Invalid::Record);
                }
            }
            RecordKind::Output => {
                let offset = data
                    .output_index
                    .and_then(|i| i.checked_add(1))
                    .ok_or(Invalid::Record)?;
                if data.seq != data.turn_id.seq().checked_add(offset)?
                    || data.cause_seq != Some(data.turn_id.seq())
                    || data.source_key.is_some()
                {
                    return Err(Invalid::Record);
                }
            }
        }
        Ok(())
    }
}

impl<'de, P: Deserialize<'de>> Deserialize<'de> for Record<P> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Borrow the exact JSON message so whitespace and escape sequences also count toward
        // the wire bound, including when a record is nested inside a turn.
        let raw = <&serde_json::value::RawValue>::deserialize(deserializer)?;
        if raw.get().len() > crate::MAX_MESSAGE_BYTES {
            return Err(serde::de::Error::custom("record exceeds 16384 bytes"));
        }
        Self::decode_json(raw.get().as_bytes()).map_err(serde::de::Error::custom)
    }
}

/// An ordinary refusal is still `Applied`; structural failure records `NotApplied`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Disposition {
    #[serde(rename = "applied")]
    Applied,
    #[serde(rename = "not_applied")]
    NotApplied,
}

/// Framing only: this consumes no journal sequence position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Footer {
    pub disposition: Disposition,
    pub record_count: u64,
    pub end: RecordSeq,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum TurnKind {
    #[serde(rename = "turn")]
    Turn,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TurnData<I, O> {
    format_version: Version,
    kind: TurnKind,
    manifest_id: ManifestId,
    input: Record<I>,
    outputs: Vec<Record<O>>,
    #[serde(deserialize_with = "wire::object")]
    footer: Footer,
}

/// One complete turn in input/output/footer order. Construction takes ownership of reserved data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Turn<I, O>(TurnData<I, O>);

impl<I, O> Turn<I, O> {
    pub fn new(
        manifest_id: ManifestId,
        input: Record<I>,
        outputs: Vec<Record<O>>,
        disposition: Disposition,
    ) -> Result<Self, Invalid> {
        let output_count = u64::try_from(outputs.len()).map_err(|_| Invalid::Exhausted)?;
        let footer = Footer {
            disposition,
            record_count: output_count.checked_add(1).ok_or(Invalid::Exhausted)?,
            end: input.seq().checked_add(output_count)?,
        };
        let turn = Self(TurnData {
            format_version: SchemaVersion,
            kind: TurnKind::Turn,
            manifest_id,
            input,
            outputs,
            footer,
        });
        turn.validate()?;
        Ok(turn)
    }

    pub fn manifest_id(&self) -> ManifestId {
        self.0.manifest_id
    }
    pub fn input(&self) -> &Record<I> {
        &self.0.input
    }
    pub fn outputs(&self) -> &[Record<O>] {
        &self.0.outputs
    }
    pub fn footer(&self) -> Footer {
        self.0.footer
    }
    /// Take the output list back, to reuse its storage for a later turn.
    #[must_use]
    pub fn into_outputs(self) -> Vec<Record<O>> {
        self.0.outputs
    }

    /// No allocations. Checks framing; message wire bounds are checked by the codec.
    pub fn validate(&self) -> Result<(), Invalid> {
        let data = &self.0;
        if data.input.kind() != RecordKind::Input {
            return Err(Invalid::Turn);
        }
        let mut end = data.input.seq();
        let mut count = 1_u64;
        for output in &data.outputs {
            end = end.next()?;
            if output.kind() != RecordKind::Output
                || output.stream_id() != data.input.stream_id()
                || output.turn_id() != data.input.turn_id()
                || output.now() != data.input.now()
                || output.seq() != end
            {
                return Err(Invalid::Turn);
            }
            count = count.checked_add(1).ok_or(Invalid::Exhausted)?;
        }
        if data.footer.end != end || data.footer.record_count != count {
            return Err(Invalid::Footer);
        }
        Ok(())
    }
}
impl<'de, I: Deserialize<'de>, O: Deserialize<'de>> Deserialize<'de> for Turn<I, O> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let turn = Self(wire::object(deserializer)?);
        turn.validate().map_err(serde::de::Error::custom)?;
        Ok(turn)
    }
}
