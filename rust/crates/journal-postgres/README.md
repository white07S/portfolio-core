# journal-postgres

PostgreSQL implementation of `journal::Journal`: durable manifest creation, atomic append with
inbox receipts, identical retry detection, redelivery results, and bounded reads of whole turns.
Snapshots and delivery projection are separate implementation slices. Nonempty delivery
obligations are rejected; this crate neither publishes nor inserts outbox rows.

## Open and append

Apply `inbox::MIGRATION` and then `journal_postgres::MIGRATION`, each atomically through your
migration runner. These are additive tables; there is no existing journal data to migrate.
The adapter checks database schema version 1 at open and refuses any other version.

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

Use `Journal::append` for inputs without source keys. External deliveries use
`append_with_receipts(append, receipts)`: each `InputReceipt` identifies its turn index, unique
16-byte `inbox::ReceiptRef`, and original `inbox::Delivery` (full source, external delivery id,
exact original bytes). Before admission, put `source_key(reference)?` in that input's source key.
The caller authenticates/binds the external source and constructs the decoded input from those
bytes. Missing, extra or mismatched bindings are refused. Never derive receipt references from
an unverified hash; ingress allocates unique references. A new reference on redelivery is allowed:
the existing external identity still returns the original turn.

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
the admission/acknowledgement bridge is outside this crate. On a commit error or cancellation
while committing, the outcome is unknown: reopen if needed, read and retry to resolve it before
acknowledging. Pre-commit SQL errors roll back; the inherent method retains their SQL diagnostics,
while the `Journal` port reports `Unavailable`.

Reads copy complete canonical turn documents into the supplied buffers, bounded by both byte and
frame capacity. They validate journal framing, stream/manifest and contiguous sequence metadata;
gaps, corrupt framing and unknown versions stop recovery. The caller decodes the domain payload
with its strict DTO schema. Historical rows and receipts must never be edited or pruned.

## Database roles

Use separate migration and runtime roles. The runtime must be a non-owner, non-superuser without
BYPASSRLS. Grant SELECT on journal tables, INSERT on `journal_stream`/`journal_turn`,
UPDATE(`committed_end`) on `journal_stream`, and USAGE on `journal_stream_writer_key_seq`.
Grant SELECT/INSERT on `inbox_receipt` as the inbox migration documents. No UPDATE/DELETE on
turns, manifests or receipts. The adapter sets transaction-local RLS markers; these guard
accidental access and are not authorization. Migrate into a trusted schema and configure the
connection's search path to it. Do not mix independent consuming services in one inbox key space.

## Tests

The shared journal append/read contract runs against memory and this adapter. Database tests are
ignored by default, like the outbox integration tests. Point at a disposable PostgreSQL database
using a role that can create schemas and test roles, then run:

```sh
JOURNAL_TEST_DATABASE_URL=postgres://postgres:test@127.0.0.1:55433/postgres \
  cargo test -p journal-postgres --locked -- --ignored --test-threads=1
```

Tests create isolated schemas, apply both migrations, and exercise a restricted runtime role.
They cover reopen, competing writers, receipt retry/redelivery/conflict, rollback, cancellation
after receipt insertion, and lost-result recovery. They do not prove physical power-loss durability or storage hardware behavior.
