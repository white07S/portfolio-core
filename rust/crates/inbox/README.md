# inbox

Receipt deduplication and poison handling outside the decision turn. This crate depends only
on `contracts`; it opens no transactions, connects to no broker and runs no background tasks.
The PostgreSQL adapter is `journal-postgres` and the node admission bridge is
`node_runtime::Bridge`. Both meet in the `InboxStore` trait: a store that records receipts with its
own appends and keeps parked inputs until their obligation is resolved.

## Receipts in the caller's transaction

Implement `ReceiptTransaction<R>` on your open transaction. `R` is your versioned durable
result or result reference, including its disposition. Reuse your journal result rather than
inventing another decision. `record` inserts the original `(source, delivery_id)`, exact wire
bytes, a fixed 16-byte `ReceiptRef`, and result in that transaction. The adapter allocates a
unique reference before admission; only that fixed reference enters the turn. The full key and
bytes remain durable. `Delivery` reuses `contracts::Source` and `EventId` (1–256 visible ASCII
bytes); bind the source at ingress and keep delivery ids stable across retries.

- `Inserted`: stage the decision/effects/outbox in this same transaction and commit together.
- `Duplicate`: discard all candidate state and outputs; return the original reference/result.
  A different proposed result or journal position does not change the original.
- `Conflict`: the key exists with different bytes. Roll back the transaction and candidate
  writes, then call `park_and_alert` with the conflicting delivery and
  `PoisonReason::ConflictingDuplicate`. This retains the conflicting bytes separately and calls
  the reconciliation hook. Do not replace the original receipt. Acknowledge only after parking
  and the hook succeed; never wait for `MaxDeliveries` to handle a known conflict.

Check receipts before expected-end checks. A batch with any duplicate installs none of its
candidates: roll back the batch, read/acknowledge the original, then restage the other inputs.
`NotApplied` is also an original result: acknowledging it means retained for reconciliation,
not that the requested business effect occurred. JSON is compared byte-for-byte, including
unknown fields; no decode/re-encode or lossy hash determines equality.

The caller commits with synchronous durability, then uses `acknowledge_after_commit`. Its
closure cannot run before commit succeeds. A commit error, including an unknown outcome, never
acknowledges; resolve the durable receipt before retrying. An acknowledgement failure leaves
the commit intact. A crash in between is harmless: redelivery gets the original result.

```rust
use inbox::acknowledge_after_commit;

# async fn example() -> Result<(), inbox::AcknowledgeError<&'static str, &'static str>> {
// In an adapter these are your actual transaction commit and broker acknowledgement.
let commit = async { Ok::<_, &'static str>("original result") };
acknowledge_after_commit(commit, |original| async move {
    assert_eq!(original, "original result");
    Ok::<_, &'static str>(())
}).await?;
# Ok(())
# }
```

The receipt operation is generic over the caller's transaction and result type:

```rust
use contracts::{EventId, Source};
use inbox::{record, Delivery, ReceiptRef, ReceiptTransaction, Recorded};

async fn receipt<T: ReceiptTransaction<&'static str>>(
    tx: &mut T,
    reference: ReceiptRef, // allocated uniquely by the adapter before admission
    bytes: &[u8],
) -> Result<Recorded<&'static str>, T::Error> {
    let source = Source::new("example-feed").unwrap();
    let delivery_id = EventId::new("event-1").unwrap();
    record(tx, Delivery { source: &source, delivery_id: &delivery_id, payload: bytes },
        reference, "Applied").await
}
```

This returns a provisional outcome, not a commit: the caller must handle all three variants
and commit its decision and receipt together before acknowledging.

After rolling back a `Recorded::Conflict`, retain its incoming bytes through the same parking
and alert ports used by pre-admission rejection:

```rust
use inbox::{Delivery, Poison, PoisonError, PoisonHandler, PoisonReason, park_and_alert};

async fn after_conflict_rollback<H: PoisonHandler>(
    conflicting_delivery: Delivery<'_>,
    handler: &mut H,
) -> Result<(), PoisonError<H::Error>> {
    // The caller has completed rollback and discarded candidate state before this call.
    park_and_alert(Poison {
        delivery: conflicting_delivery,
        reason: PoisonReason::ConflictingDuplicate,
    }, handler).await?;
    // It is now safe to acknowledge the retained input; no business effect was applied.
    Ok(())
}
```

## Before admission

`admit` reuses `Envelope::decode`. Undecodable bytes, unknown types/versions, or exhausted
application failures call `PoisonHandler::park` and then its `alert` hook. `park` must durably
retain identity, raw bytes, reason and a pending alert/fault obligation before returning.
The hook is at least once. The handler's adapter must recover pending alerts on startup;
cancellation or process death between the two calls cannot lose the alert. Neither error
permits acknowledgement.
`Admission::Parked` means both parking and the hook succeeded, and permits acknowledging that
retained input. The bridge supplies a coded fault input and hold request to the node; do not
admit the poison bytes as a business event.

`admit` uses `decode`, which refuses an envelope whose `source` is not `Delivery.source`: bind
that to the authenticated publisher at ingress. `delivery_id` may be a
broker stream sequence rather than the envelope's id, so their equality is not required.

`max_deliveries: NonZeroU32` is required; there is no universal safe default (example: 3).
`failed_deliveries` counts completed failed applications, excluding the current attempt.
Two failures with a limit of three still permit a successful third attempt. After that third
attempt fails, call `admit` with three failures immediately, before terminating the delivery;
do not wait for a retry that the broker's own maximum might suppress. Count only definite
application failures after resolving the receipt; an unknown commit or lost acknowledgement
must first redeliver the original committed result, even at the retry limit. The caller owns
the durable failure count and aligns its broker limit with this policy.

## PostgreSQL migration and adapter contract

Copy `MIGRATION` into your migration runner and apply it atomically. It creates immutable
`inbox_receipt` rows with a unique external key, `inbox_poison` rows and pending-alert index,
and enables and forces row-level security. Use one inbox key space per consuming service.
Set `SET LOCAL inbox.consumer = 'on'` inside each transaction. This is an accidental-access
marker, not authorization: use separate migration/runtime roles and the grants documented
in the SQL. The runtime cannot update/delete receipts; poison updates grant only `alerted_at`.
Do not prune a receipt while its input can be replayed. A new table is additive; no existing
journal/outbox migration changes.

Use `INSERT ... ON CONFLICT (source, delivery_id) DO NOTHING RETURNING ...`. On an existing key,
read the original in a second statement under READ COMMITTED, so a concurrent winner is visible.
Do not use a same-statement insert/select CTE: its snapshot may predate the winner's commit.
At higher isolation retry the entire transaction on serialization failure. Only the external-key
constraint indicates a duplicate; a reference collision is an error. Never update on conflict.

Poison adapters serialize same-key parking attempts, compare full bytes and reason, and reuse
an identical row. Different bytes must be retained separately or returned as an explicit
conflict. Store `PoisonReason::ConflictingDuplicate` as `conflicting_duplicate`; its row retains
the incoming bytes while the receipt's existing key identifies the immutable original.
Alert completion can update only the parked row it actually alerted. The template
permits separate conflicting payloads rather than a unique key that could hide them.

## Verification and limits

The deterministic transaction fake tests redelivery, original results (including `NotApplied`),
conflicting bytes, source scoping, reference collisions, rollback, crash after commit, lost
commit reply, failed acknowledgement, and cancellation before commit. Poison tests cover each
reason, the last allowed attempt, storage/hook errors, and the handoff of a decodable receipt
conflict to parking. They also cover cancellation after conflict parking and retry without
acknowledging early. The startup recovery example exercises the fake handler, not a crate-owned
recovery task: adapters own scanning and draining pending alerts.

These tests prove orchestration and the fake's transaction visibility, not database durability,
PostgreSQL locking/RLS or broker integration. The production adapter must run the same scenarios
against real transactions, plus competing writers, reopen and RLS role checks. It must preserve
pending alerts across process restarts. No transaction trait can prevent an incorrect adapter
from committing early; implementers must satisfy the documented contract.
