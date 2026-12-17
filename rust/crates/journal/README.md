# journal

Version-1 durable records, a bounded JSON codec, the storage port of an ordered decision journal
and an in-memory implementation of it. The crate does no I/O, reads no clock and grants no engine
authority. Durable stores and node message conversion are separate work.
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

A record contains explicit `format_version` (1) and `message_version` (3) integers, a stable
`input` or `output` kind, stream, sequence, turn, cause, output index, processing time, source,
optional source key and typed payload. Times are signed nanoseconds. Sources reuse
`market_data::SourceTag`; `SourceKey` and `BuildId` reuse the validated 64-byte ID representation
from `ids`, with distinct meanings. Source keys belong to inputs and are scoped by stream and
source. Nullable fields are required JSON keys with explicit `null` when absent.

A payload can version its own fields with `SchemaVersion<N>`. For example, the node's
`strategy_record` output requires `message_version` 1 inside the payload. This leaves the
record envelope and other output encodings unchanged.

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

## Storage port

A store holds one stream and its immutable manifest, saved before the first turn. Three traits,
with `async` calls that need no particular runtime:

| Trait | Operations |
|---|---|
| `Journal` | `manifest`, `append`, `read` |
| `Snapshots` | `store_snapshot`, `latest_snapshot` |
| `Deliveries` | `pending`, `settle` |

**Append** takes the expected committed end, one or more complete turns with contiguous positions
and the records to deliver (`Obligation`: sequence and destination, strictly ascending). It
stores all of it atomically and succeeds only when durable. A turn's source receipt is its
input's `(source, source_key)`. The result is one of:

- `Committed`: newly stored.
- `Retried`: the same turns and obligations are already at these positions. Equality is judged
  on the canonical encoding, so another JSON spelling of the same records is the same.
- `AlreadyRecorded`: an earlier turn has the receipt with the same input payload, even if this
  call names another or a stale position. Nothing is appended. Acknowledge the original,
  install none of the batch and restage its other inputs.
- `StoreError::ReceiptConflict`: the receipt exists with another payload.
- `StoreError::PositionConflict`: other contents at occupied positions, or an expected end that
  is not the committed end.

`StoreError::UnknownOutcome` means a write may or may not have happened: stop, then `read` from
the expected end and compare, or repeat the identical call. Every other error wrote nothing.

**Read** fills the caller's buffers with the canonical documents of whole committed turns after
a turn end, and reports the committed end. Decode each with `Codec::decode_turn`.
**Snapshots** are published atomically at a committed turn end; an older one, or a different document at the
same position, is refused. An identical latest retry succeeds; a failure keeps the previous one.
Decode returned bytes with the typed snapshot codec and validate domain state before use.
**Deliveries** keeps progress per destination. Settling is repeatable; a suppression names a
committed turn later than the record. The store cannot tell what that turn decided.

`MemoryStore::new(codec, &manifest, capacity)` is the in-memory implementation for tests. It has
fixed capacities for turns, bytes and obligations, with no defaults, and allocates nothing after
construction, except the diagnostics of a document the codec refuses. It models commit
visibility, and with `inject(Fault)` failed and unknown writes; it is not durable.

`Append::validate` checks the whole batch's stream, manifest, turn framing, contiguous positions
and ordered obligations before any receipt checks. Store implementations must preserve that
precedence: an earlier conflicting receipt must not hide a later framing gap.

The `test-support` feature is disabled by default and is for tests of store implementations
only. Enable it as a dev-dependency to use `test_support::append_and_read`,
`test_support::snapshots`, `test_support::framing_before_receipts` and
`test_support::deliveries`. These suites run against
`MemoryStore` and `journal-postgres`; the latter callback lets adapters attach original transport receipts.
The remaining memory checks are in `tests/contract/mod.rs`.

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
