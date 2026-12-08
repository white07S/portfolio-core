use std::io::{self, Write};

use serde::{Deserialize, Serialize};

use crate::{Invalid, Manifest, Record, RecordSeq, Snapshot, Turn};

pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;
// The fixed turn wrapper, 16-byte manifest id and footer are below this allowance.
const TURN_FRAMING_BYTES: usize = 1024;

/// Required startup limits, in bytes of complete encoded documents, including their metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    max_outputs: usize,
    turn_bytes: usize,
    manifest_bytes: usize,
    snapshot_bytes: usize,
}
impl Limits {
    /// A zero-output turn is valid. Both blob limits must be positive; no implicit defaults.
    pub fn new(max_outputs: usize, manifest_bytes: usize, snapshot_bytes: usize) -> Result<Self, Invalid> {
        let count = max_outputs.checked_add(1).ok_or(Invalid::Limits)?;
        let count_u64 = u64::try_from(count).map_err(|_| Invalid::Limits)?;
        if manifest_bytes == 0 || snapshot_bytes == 0 || count_u64 > RecordSeq::MAX.get() {
            return Err(Invalid::Limits);
        }
        // Each output also has a comma in the frame.
        let turn_bytes = MAX_MESSAGE_BYTES
            .checked_add(1)
            .and_then(|width| count.checked_mul(width))
            .and_then(|bytes| bytes.checked_add(TURN_FRAMING_BYTES))
            .ok_or(Invalid::Limits)?;
        Ok(Self {
            max_outputs,
            turn_bytes,
            manifest_bytes,
            snapshot_bytes,
        })
    }
    pub fn max_outputs(self) -> usize {
        self.max_outputs
    }
    pub fn turn_bytes(self) -> usize {
        self.turn_bytes
    }
    pub fn manifest_bytes(self) -> usize {
        self.manifest_bytes
    }
    pub fn snapshot_bytes(self) -> usize {
        self.snapshot_bytes
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("invalid JSON or schema: {0}")]
    Json(#[from] serde_json::Error),
    #[error("encoded document exceeds {limit} bytes")]
    TooLarge { limit: usize },
    #[error("turn exceeds {max} outputs")]
    TooManyOutputs { max: usize },
    #[error("output buffer needs {required} bytes, has {available}")]
    BufferTooSmall { required: usize, available: usize },
}

/// Pure JSON codec. Encoding writes into caller-owned memory; no files or sockets are opened.
#[derive(Debug, Clone, Copy)]
pub struct Codec {
    limits: Limits,
}
impl Codec {
    pub const fn new(limits: Limits) -> Self {
        Self { limits }
    }
    pub fn limits(self) -> Limits {
        self.limits
    }

    pub fn encode_record<P: Serialize>(
        &self,
        record: &Record<P>,
        output: &mut [u8],
    ) -> Result<usize, CodecError> {
        encode(record, output, MAX_MESSAGE_BYTES)
    }
    pub fn decode_record<'de, P: Deserialize<'de>>(&self, input: &'de [u8]) -> Result<Record<P>, CodecError> {
        if input.len() > MAX_MESSAGE_BYTES {
            return Err(CodecError::TooLarge {
                limit: MAX_MESSAGE_BYTES,
            });
        }
        // The entire input is already bounded. Only nested records need RawValue's framing pass.
        Ok(Record::decode_json(input)?)
    }
    pub fn encode_turn<I: Serialize, O: Serialize>(
        &self,
        turn: &Turn<I, O>,
        output: &mut [u8],
    ) -> Result<usize, CodecError> {
        self.check_output_count(turn.outputs().len())?;
        measure(turn.input(), MAX_MESSAGE_BYTES)?;
        for record in turn.outputs() {
            measure(record, MAX_MESSAGE_BYTES)?;
        }
        encode(turn, output, self.limits.turn_bytes)
    }
    pub fn decode_turn<'de, I: Deserialize<'de>, O: Deserialize<'de>>(
        &self,
        input: &'de [u8],
    ) -> Result<Turn<I, O>, CodecError> {
        let turn: Turn<I, O> = decode(input, self.limits.turn_bytes)?;
        self.check_output_count(turn.outputs().len())?;
        Ok(turn)
    }
    pub fn encode_manifest<C: Serialize, D: Serialize, L: Serialize, B: Serialize, K: Serialize>(
        &self,
        manifest: &Manifest<C, D, L, B, K>,
        output: &mut [u8],
    ) -> Result<usize, CodecError> {
        encode(manifest, output, self.limits.manifest_bytes)
    }
    pub fn decode_manifest<
        'de,
        C: Deserialize<'de>,
        D: Deserialize<'de>,
        L: Deserialize<'de>,
        B: Deserialize<'de>,
        K: Deserialize<'de>,
    >(
        &self,
        input: &'de [u8],
    ) -> Result<Manifest<C, D, L, B, K>, CodecError> {
        decode(input, self.limits.manifest_bytes)
    }
    pub fn encode_snapshot<S: Serialize>(
        &self,
        snapshot: &Snapshot<S>,
        output: &mut [u8],
    ) -> Result<usize, CodecError> {
        encode(snapshot, output, self.limits.snapshot_bytes)
    }
    pub fn decode_snapshot<'de, S: Deserialize<'de>>(
        &self,
        input: &'de [u8],
    ) -> Result<Snapshot<S>, CodecError> {
        decode(input, self.limits.snapshot_bytes)
    }
    fn check_output_count(&self, count: usize) -> Result<(), CodecError> {
        if count > self.limits.max_outputs {
            Err(CodecError::TooManyOutputs {
                max: self.limits.max_outputs,
            })
        } else {
            Ok(())
        }
    }
}

fn decode<'de, T: Deserialize<'de>>(input: &'de [u8], limit: usize) -> Result<T, CodecError> {
    if input.len() > limit {
        return Err(CodecError::TooLarge { limit });
    }
    Ok(crate::wire::decode_object(input)?)
}

pub(crate) fn encode<T: Serialize>(value: &T, output: &mut [u8], limit: usize) -> Result<usize, CodecError> {
    let required = measure(value, limit)?;
    let available = output.len();
    let mut buffer = output
        .get_mut(..required)
        .ok_or(CodecError::BufferTooSmall { required, available })?;
    serde_json::to_writer(&mut buffer, value)?;
    Ok(required.saturating_sub(buffer.len()))
}

// The first serialization checks the complete wire bound without allocating or modifying the
// output. The second writes only after the supplied buffer is known to fit.
fn measure<T: Serialize>(value: &T, limit: usize) -> Result<usize, CodecError> {
    let mut writer = SizeCounter {
        size: 0,
        limit,
        exceeded: false,
    };
    let result = serde_json::to_writer(&mut writer, value);
    if writer.exceeded {
        return Err(CodecError::TooLarge { limit });
    }
    result?;
    Ok(writer.size)
}
struct SizeCounter {
    size: usize,
    limit: usize,
    exceeded: bool,
}
impl Write for SizeCounter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self
            .size
            .checked_add(bytes.len())
            .filter(|size| *size <= self.limit)
        {
            Some(size) => {
                self.size = size;
                Ok(bytes.len())
            }
            None => {
                self.exceeded = true;
                Err(io::ErrorKind::WriteZero.into())
            }
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
