# journal-postgres

PostgreSQL implementation of `journal::Journal`, `journal::Snapshots` and `journal::Deliveries`:
durable manifests, atomic append with inbox receipts and delivery obligations, identical retry detection, redelivery results, and bounded
reads of whole turns.
Snapshot publication is atomic and retains earlier snapshots for recovery. Records can be
projected into the `outbox` table in the append's transaction; this crate itself sends nothing.

## Open and append

Apply `inbox::MIGRATION` and then `journal_postgres::MIGRATION`, each atomically through your
migration runner, followed by `journal_postgres::SNAPSHOT_MIGRATION` and
`journal_postgres::DELIVERY_MIGRATION`. If you publish, also apply `outbox::MIGRATION` in the same
schema. Existing installations apply only the migrations they lack. None rewrites existing turns,
manifests or receipts; the database schema is now version 3. Stop the previous adapter before
migrating: older binaries refuse the upgraded schema, and this adapter refuses an older one.

Supply an owned `sqlx::PgConnection`, a `journal::Codec` with validated limits, and the immutable
manifest to `PostgresJournal::open`. The connection must remain on one PostgreSQL session
(direct connection or session pooling, never transaction pooling). Configure connection/TLS
options and timeouts in your composition; there are no embedded addresses or credentials.
One connection stays reserved per open stream. A session advisory lock excludes a second writer;
closing, dropping, or losing the connection releases it. There is no automatic reconnect.

A reopen requires exactly the same encoded manifest, including its identity. New manifests are
committed before open returns. PostgreSQL must have `fsync` and `full_page_writes` enabled.
Each write forces `synchronous_commit = on`, regardless of session defaults. The underlying
storage must honor PostgreSQL's sync requests; replication durability follows the server's
synchronous-standby configuration.

Use `Journal::append` for inputs without source keys. For explicit transport receipts use
`append_with_receipts(append, receipts)`: each `InputReceipt` identifies its turn index, unique
16-byte `inbox::ReceiptRef`, and original `inbox::Delivery` (full source, external delivery id,
exact original bytes). Before admission, put `source_key(reference)?` in that input's source key.
The caller authenticates/binds the external source and constructs the decoded input from those
bytes. Missing, extra or mismatched bindings are refused. Never derive receipt references from
an unverified hash; ingress allocates unique references. A new reference on redelivery is allowed:
the existing external identity still returns the original turn.

A `node-runtime` runner uses `inbox::InboxStore` and the `Journal` port. The bridge maps the
publisher to a source tag and calls `hold(tag, reference, delivery)`. `Journal::append` records
the held receipt only when the input has **both that tag and the returned source key**.
Any other keyed input, including one with the same key under a different tag, has no receipt
there: the journal refuses the entire batch with `InvalidBatch` and keeps the delivery held.
Under a runner, give such an input no source key. A caller that drives the journal itself may
instead give it its own receipt through `append_with_receipts`.

`lookup(delivery)` compares the original bytes under the external identity. A duplicate
returns the recorded turn and end. A matching receipt from another stream gives `WrongStream`.

The store also parks inputs in `inbox_poison` (`inbox::PoisonHandler`), where `alert`
only marks a row's obligation resolved.

```rust,no_run
use inbox::{Delivery, ReceiptRef};
use journal::{Append, Appended, Turn};
use journal_postgres::{Error, InputReceipt, PostgresJournal};

async fn commit(
    store: &mut PostgresJournal,
    turns: &[Turn<String, String>],
    expected_end: journal::RecordSeq,
    delivery: Delivery<'_>,
    reference: ReceiptRef,
) -> Result<Appended, Error> {
    store.append_with_receipts(
        Append { expected_end, turns, obligations: &[] },
        &[InputReceipt { index: 0, reference, delivery }],
    ).await
}
```

The append owns one READ COMMITTED transaction: receipt inserts/checks through `inbox::record`,
complete encoded turns and new end commit together. External identity uniqueness is enforced by
`inbox_receipt`; exact transport bytes determine duplicates, including whitespace. A reference
collision is a database error. Receipt identity is scoped to the consuming inbox, not each stream;
a receipt originally assigned to another stream is refused with `WrongStream`.

`Committed` permits installing candidate state and acknowledging. `Retried` names the existing
commit. `AlreadyRecorded` gives the original turn/end, whose frame retains the original disposition
(including `NotApplied`); discard every candidate in the batch. All candidate receipts roll back
on redelivery/conflict. `ReceiptConflict` requires reconciliation through the inbox poison path;
the admission/acknowledgement bridge is `node_runtime::Bridge`. On a commit error or cancellation
while committing, the outcome is unknown: reopen if needed, read and retry to resolve it before
acknowledging. Pre-commit SQL errors roll back; the inherent method retains their SQL diagnostics,
while the `Journal` port reports `Unavailable`.

Reads copy complete canonical turn documents into the supplied buffers, bounded by both byte and
frame capacity. They validate journal framing, stream/manifest and contiguous sequence metadata;
gaps, corrupt framing and unknown versions stop recovery. The caller decodes the domain payload
with its strict DTO schema. Historical rows and receipts must never be edited or pruned.

## Inspect an existing stream offline

Stop the writer before using `PostgresReader::open` to inspect committed turns. Supply the same
dedicated connection type, codec and exact manifest as for a writer. The reader takes the same
exclusive session lock and keeps it across pages until you close or drop it or lose the connection.
A competing owner gives `OpenReaderError::Journal(Error::WriterBusy)`. A missing stream gives
`OpenReaderError::NoSuchStream` and stays absent.

The reader never sets a publication destination and exposes no append, settlement or snapshot
operations. It works in read-only transactions with schema USAGE and SELECT on `journal_schema`,
`journal_stream` and `journal_turn`. Its `read` uses the same checks and buffers as `Journal::read`.

```rust,no_run
use journal::{Frame, RecordSeq};
use journal_postgres::PostgresReader;

# async fn inspect(connection: sqlx::PgConnection, codec: journal::Codec,
#     manifest: &journal::Manifest<(), (), (), (), ()>) -> Result<(), Box<dyn std::error::Error>> {
let mut reader = PostgresReader::open(connection, codec, manifest).await?;
let mut bytes = vec![0; codec.limits().turn_bytes()];
let mut frames = [Frame::default()];
let mut after = RecordSeq::BEFORE_FIRST;
loop {
    let page = reader.read(after, &mut bytes, &mut frames).await?;
    if page.turns == 0 {
        break;
    }
    // Decode the turn in &bytes[..frames[0].len] with your domain schema.
    after = frames[0].end;
}
reader.close().await?;
# Ok(())
# }
```

## Delivery

An append's obligations say which records are owed to which destination. They commit with their
turns; a `Retried` append must name the same ones and adds nothing. Destinations take one of two
paths, and never both:

- **Published:** the one destination you give `PostgresJournal::open_publishing`. Each of its
  records becomes a `contracts::Envelope`, written with `outbox::insert` in the append's
  transaction. Run `outbox::Relay` to publish them, with its ordering, retries, parking and alert
  hook. The relay owns their progress: they are never `pending` here and cannot be settled.
- **All others** (for example order commands): read them with `Deliveries::pending` and record
  `Acknowledged` or `Suppressed` with `Deliveries::settle`. Each destination progresses on its
  own, so a record waiting here holds back neither another destination nor the relay.

For a destination that receives outputs, pass a position from `Deliveries::pending` to
`store.turn_for_output(seq).await?`. It returns the original bytes of the complete committed
turn. The lookup fetches at most one document within the codec's turn size limit and checks
its framing, stream, manifest and sequence bounds. A missing turn, an input position or a
damaged frame returns a store error. The lookup leaves delivery progress unchanged.

Decode the bytes with your domain schema (for a node, use `node::decode_turn`), find the
output whose `seq()` matches the position and check its payload before sending it.

```rust,no_run
use contracts::{Event, GatewayLoginChanged, LoginState, Source, Subject};
use journal::{Destination, StoreError};
use journal_postgres::Publication;

# fn example() -> Result<Publication, Box<dyn std::error::Error>> {
let subject = Subject::new("events.example.gateway")?;
let publication = Publication::new(Destination(1), Source::new("example-node")?, move |record| {
    // Decode with your strict schema. Records you cannot name are `None`.
    let state: LoginState = serde_json::from_value(record.payload().clone()).ok()?;
    let event = Event::GatewayLoginChanged(GatewayLoginChanged { state });
    Some((subject.clone(), event))
});
# Ok(publication)
# }
```

The function receives the stored record, input or output, and must depend on it alone. `None`
refuses the whole append with `InvalidObligations`, so owe the published destination only what
the function can name. Events are those of the `contracts` crate. The envelope's time is the
record's processing time, and its id is `event_id(stream, seq)`: the stream as 32 hexadecimal
characters, `-`, and the position. A record has at most one outbox row.

A crash between a send and its mark sends the same record again, under the same identity.
Receivers must deduplicate by that id in the transaction that applies the effect; the broker's
duplicate window is limited in time.

The published destination, or having none, is fixed by the first open of a stream (for an
existing stream, the first open after the migration). A different choice later is
`PublicationChanged`. Record the same selection in the manifest's configuration. The relay orders
rows by insertion, which follows journal order for one stream; streams sharing an outbox table
have no order between them, and a parked row holds back every stream behind it.

## Snapshots

`Snapshots::store_snapshot` publishes a complete `Snapshot<S>` at a committed turn end in the
same stream and immutable manifest. The bounded document contains the format/state versions,
identities, position and state together; one synchronous transaction inserts it. It shares the
journal's exclusive writer and stream row lock. An identical retry of the latest publication is
accepted; an older position or different document at the same position is `SnapshotConflict`.
Pre-commit failures leave earlier snapshots usable. A commit error or cancellation during commit
has an unknown outcome: reopen as needed and retry the identical snapshot or read to resolve it.

`Snapshots::latest_snapshot` copies the newest valid document into the caller's buffer and
returns its position and length. It validates the versioned envelope, stream/manifest identities,
size and committed boundary. Invalid documents are skipped in descending position order, one
bounded document at a time; all-invalid or absent snapshots return `None` for replay from genesis.
A small caller buffer returns `BufferTooSmall` without falling back to an older snapshot.
Database errors are errors, never treated as missing snapshots.

The adapter cannot validate a caller's domain-specific state schema. Before installing state,
use `Codec::decode_snapshot::<YourState>` and your domain restore validation. If that rejects
the state, replay from the immutable manifest; never install partially decoded state.

```rust,no_run
use journal::{Codec, Snapshot, Snapshots, StoreError};
use journal_postgres::PostgresJournal;

async fn restore_counter(store: &mut PostgresJournal, codec: Codec)
    -> Result<Option<Snapshot<u64>>, StoreError>
{
    let mut bytes = vec![0; codec.limits().snapshot_bytes()];
    let Some(stored) = store.latest_snapshot(&mut bytes).await? else { return Ok(None); };
    Ok(Some(codec.decode_snapshot(&bytes[..stored.len])?))
}
```

All published snapshots and journal history are retained. Snapshots authorize no deletion of
turns, receipts, pending delivery or audit history. There is no compaction or retention setting.
The existing `Limits::snapshot_bytes` is the required maximum document size; no new limits or
connection settings are introduced.

## Database roles

Use separate migration and runtime roles. The runtime must be a non-owner, non-superuser without
BYPASSRLS. Grant SELECT on journal tables, INSERT on `journal_stream`/`journal_turn`/`journal_snapshot`,
UPDATE(`committed_end`, `publication`) on `journal_stream`, and USAGE on
`journal_stream_writer_key_seq`. Grant SELECT/INSERT and UPDATE(`acknowledged`, `suppressed_by`) on
`journal_obligation`, and, when publishing, INSERT on `outbox` (the relay's role has its own grants).
Grant SELECT/INSERT on `inbox_receipt` as the inbox migration documents, and, with the admission
bridge, SELECT/INSERT and UPDATE(`alerted_at`) on `inbox_poison`. No UPDATE/DELETE on
turns, manifests, snapshots or receipts. The adapter sets transaction-local RLS markers; these guard
accidental access and are not authorization. Migrate into a trusted schema and configure the
connection's search path to it. Do not mix independent consuming services in one inbox key space.

## Tests

The shared journal append/read/snapshot/delivery contracts run against memory and this adapter. Database
tests are ignored by default, like the outbox integration tests. Point at a disposable PostgreSQL database
using a role that can create schemas and test roles, then run:

```sh
JOURNAL_TEST_DATABASE_URL=postgres://postgres:test@127.0.0.1:55433/postgres \
  cargo test -p journal-postgres --locked -- --ignored --test-threads=1
```

Tests create isolated schemas, apply the migrations, and exercise a restricted runtime role.
They cover reopen, competing writers, receipt retry/redelivery/conflict, rollback, cancellation
after receipt insertion, lost-result recovery, snapshot atomicity, invalid-snapshot fallback,
failed snapshot writes, upgrade from schema version 1, projection rollback and stable ids, and
crashes between a publish and its mark, with fake destinations in place of a broker and a venue. They do not prove physical power-loss durability or storage
hardware behavior.
