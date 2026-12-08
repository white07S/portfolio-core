use std::future::Future;

use contracts::{EventId, Source};

/// Transport identity and exact original bytes, available even when decoding fails.
/// Bind the source at ingress and use a stable publisher id or stream sequence, never a retry
/// counter. These identities use the contracts' 1–256 visible-ASCII-byte validation.
#[derive(Debug, Clone, Copy)]
pub struct Delivery<'a> {
    pub source: &'a Source,
    pub delivery_id: &'a EventId,
    pub payload: &'a [u8],
}

/// A fixed 128-bit reference supplied by the adapter before admission. The adapter allocates
/// unique references; a reference collision is a storage error, never a delivery duplicate.
/// The durable row maps this value back to the full delivery identity and original bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReceiptRef(pub [u8; 16]);

/// The immutable original receipt. `R` is the caller's versioned result or durable result
/// reference, including its disposition (for example Applied or NotApplied).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt<R> {
    pub reference: ReceiptRef,
    pub payload: Vec<u8>,
    pub result: R,
}

/// An operation on an already-open caller-owned transaction, never on a pool.
///
/// Implementations must serialize competing inserts with a durable UNIQUE(source, delivery_id)
/// constraint. A successful insert retains the full key, exact payload, reference and result
/// in this transaction; it returns None. An existing key returns its immutable receipt and
/// writes nothing. Wait for a competing writer to commit/roll back before deciding. Never
/// implement this as an unlocked SELECT followed by INSERT, or overwrite on conflict.
///
/// A collision on the reference alone is an error. Errors must leave the caller able to roll
/// back the whole transaction; a serialization failure requires retrying the whole transaction.
/// Do not open or commit a transaction here. Success is provisional until the caller commits
/// the receipt, decision, effects and outbox together with synchronous durability.
pub trait ReceiptTransaction<R> {
    type Error;

    fn insert(
        &mut self,
        delivery: Delivery<'_>,
        reference: ReceiptRef,
        result: R,
    ) -> impl Future<Output = Result<Option<Receipt<R>>, Self::Error>> + Send;
}

/// Result of checking/recording a receipt; none authorizes acknowledgement before commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recorded<R> {
    /// Apply/stage the decision in the same transaction, then commit both.
    Inserted { reference: ReceiptRef },
    /// Discard every candidate write/output and use this original result after commit.
    Duplicate { reference: ReceiptRef, result: R },
    /// Roll back candidate writes, then call `crate::park_and_alert` with the conflicting
    /// delivery and `crate::PoisonReason::ConflictingDuplicate`. Do not replace the original
    /// row or acknowledge until parking and the alert hook succeed.
    Conflict { original: ReceiptRef },
}

/// Record the proposed result in the caller's transaction, or compare the original bytes.
/// Receipt checks precede expected-end checks; a redelivery at a new position is still a
/// duplicate. Call before any candidate writes; on a batch duplicate discard the whole batch.
/// Semantically similar JSON with different bytes is a conflict, not a normalized duplicate.
pub async fn record<R, T: ReceiptTransaction<R>>(
    transaction: &mut T,
    delivery: Delivery<'_>,
    reference: ReceiptRef,
    result: R,
) -> Result<Recorded<R>, T::Error> {
    match transaction.insert(delivery, reference, result).await? {
        None => Ok(Recorded::Inserted { reference }),
        Some(original) if original.payload == delivery.payload => Ok(Recorded::Duplicate {
            reference: original.reference,
            result: original.result,
        }),
        Some(original) => Ok(Recorded::Conflict {
            original: original.reference,
        }),
    }
}
