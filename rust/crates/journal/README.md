# journal

Version-1 durable records and a bounded JSON codec for an ordered decision journal. This is a
pure schema crate: it does no I/O, reads no clock and grants no engine authority. Storage ports,
append/commit semantics, delivery progress and node message conversion are separate work.
The workspace's pre-1.0 API policy applies; this crate is not published separately.

```rust
use clock::Timestamp;
use journal::{Codec, Disposition, Limits, ManifestId, Record, RecordSeq, StreamId, Turn};
use market_data::SourceTag;
use serde::{Deserialize, Serialize};

// Composition supplies closed, plain durable DTOs. Unknown tags and fields fail decoding.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Input {
    #[serde(rename = "start")]
    Start,
}
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Output {
    #[serde(rename = "halted")]
    Halted { code: u16 },
}

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let input = Record::input(
    StreamId::new([1; 16]), RecordSeq::FIRST, Timestamp::from_unix_nanos(-1),
    SourceTag::new(0), None, Input::Start,
)?;
let output = Record::output(&input, 0, SourceTag::new(0), Output::Halted { code: 1 })?;
let turn = Turn::new(ManifestId::new([2; 16]), input, vec![output], Disposition::Applied)?;
let codec = Codec::new(Limits::new(8, 64 * 1024, 1024 * 1024)?);
let mut bytes = vec![0; codec.limits().turn_bytes()];
let len = codec.encode_turn(&turn, &mut bytes)?;
let decoded: Turn<Input, Output> = codec.decode_turn(&bytes[..len])?;
assert_eq!(decoded, turn);
assert_eq!(decoded.footer().end.get(), 2);
# Ok(())
# }
```

## Positions and framing

`StreamId` and `ManifestId` are distinct 128-bit values, encoded as arrays of exactly 16 bytes.
The caller supplies persistent identities; this crate generates no random data. `RecordSeq`
accepts 0 through `i64::MAX`: 0 means before the first record. `TurnId` must be nonzero and is
the input's position. `checked_add` checks the whole reservation, so admission can reserve its
maximum outputs and fault path before doing work. Exhaustion never wraps.

A record contains explicit `format_version` and `message_version` integers (both 1), a stable
`input` or `output` kind, stream, sequence, turn, cause, output index, processing time, source,
optional source key and typed payload. Times are signed nanoseconds. Sources reuse
`market_data::SourceTag`; `SourceKey` and `BuildId` reuse the validated 64-byte ID representation
from `ids`, with distinct meanings. Source keys belong to inputs and are scoped by stream and
source. Nullable fields are required JSON keys with explicit `null` when absent.

The turn document stores its format version, `turn` kind, manifest identity, input, ordered
outputs and footer in that order. Outputs inherit stream, time and cause from the input; their
indices start at 0 and their sequences are contiguous. The footer records `applied` or
`not_applied`, the input-plus-output count and last sequence. It consumes no sequence itself.
An empty output list still has an input and footer. Decoding validates all these relations.
An ordinary rejection is `applied`; `not_applied` denotes a structural failure, not a skipped
input. Decoded records never prove that a turn was committed or that an order may be sent.

## Manifest and snapshot

`Manifest` holds format and manifest versions, stream and manifest identities, and
`ManifestData`: configuration, instrument definitions, calendar data, initial balances,
strategy/build identities and initial deterministic counters. Its five type parameters are the
composition's durable data for those five state sections. The data must include every value
needed to reproduce decisions, including source mappings and scheduler/calendar versions.
Persist the immutable manifest before its first turn.

`Snapshot<S>` holds format and state versions, stream and manifest identities, a nonzero
position, and the complete composed state `S`. The store must verify that the position is an
exact committed turn end and that the stream/manifest match. This crate cannot establish
commitment, manifest existence, or completeness of a node state it does not own.

## Codec contract and limits

`Limits::new(max_outputs, manifest_bytes, snapshot_bytes)` is required startup configuration.
There are no defaults. Zero outputs is allowed; blob byte limits must be positive. The turn
bound is derived with checked arithmetic from the output capacity, the 16 KiB record limit,
commas and a 1 KiB framing allowance. Blob limits include the complete JSON document metadata.
Each record, including metadata and payload, is at most 16 KiB. Decode checks byte bounds before
parsing; nested records are checked against their original JSON bytes, including whitespace.
Encode checks each record and the complete document before writing to caller-owned memory.
A buffer that is too small returns its required size. No truncation or partial-success result
is returned. Discard output on any encoding error.

Serde owns JSON parsing. Missing, duplicate and unknown schema fields, unknown tags and versions,
wrong field types, extra JSON values and invalid framing are refused. Format, message, manifest
and state versions are currently exactly 1; there is no implicit upgrade or migration.

The generic payload and state parameters are **typed storage DTOs**, separate from the node's
capabilities and closed in-memory messages. Their owner must use strict serde structs/closed
enums with explicit stable names, required fields and validated value constructors. Do not use
`Value`, raw JSON, catch-all tags, unordered maps, ignored fields or arbitrary byte blobs to
bypass that contract. This crate owns framing; composition owns the concrete message/state
schema and its version-1 interpretation. Changes to that interpretation require a versioned
migration, not reuse of the same version with different meaning.

`wire::timestamp`, `wire::source` and `wire::decimal` are serde field adapters for existing base
values. Decimal amounts encode as normalized text (no trailing zeros), never JSON numbers;
decode uses the exact decimal parser, refuses precision loss and accepts only the same normalized
spelling the encoder produces. Decimal scale is not preserved. Conversion to price/quantity
and other domain values still goes through their validated constructors.

Sequence operations, record construction, turn validation and successful encoding to reserved
buffers allocate nothing. The allocation tests also cover fixed-data record decode. As specified
for work outside a turn, decoding owned payloads, turn output vectors, manifests or snapshots
may allocate; serde error diagnostics may allocate too. No codec belongs inside a decision turn.
The 512-byte node message budget is not a storage-blob budget; its concrete message-size checks
belong to node composition. Journal tests pin the fixed identities and empty record metadata.
