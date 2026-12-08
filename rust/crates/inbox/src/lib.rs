#![doc = include_str!("../README.md")]

mod admission;
mod receipt;
mod store;

pub use admission::{
    Admission, Poison, PoisonError, PoisonHandler, PoisonReason, admit, decode, park_and_alert,
};
pub use receipt::{Delivery, Receipt, ReceiptRef, ReceiptTransaction, Recorded, record};
pub use store::{InboxStore, Lookup, Parked};

use std::future::Future;

/// PostgreSQL receipt and poison-table template, including row-level security.
pub const MIGRATION: &str = include_str!("../migrations/0001_inbox.sql");

/// A failed commit (possibly with an unknown outcome) or a failed broker acknowledgement.
#[derive(Debug, PartialEq, Eq)]
pub enum AcknowledgeError<C, A> {
    Commit(C),
    Acknowledge(A),
}

/// Await the caller's durable commit before even constructing its acknowledgement future.
///
/// The caller owns the transaction and its result. On any commit error or cancellation, do
/// not acknowledge: resolve unknown outcomes through the durable receipt on redelivery.
/// On acknowledgement failure the commit remains durable. Never supply enqueue/step as `commit`.
/// For a duplicate, commit a transaction that read the original result, without candidate writes.
pub async fn acknowledge_after_commit<R, C, A, F, Ack>(
    commit: impl Future<Output = Result<R, C>>,
    acknowledge: F,
) -> Result<(), AcknowledgeError<C, A>>
where
    F: FnOnce(R) -> Ack,
    Ack: Future<Output = Result<(), A>>,
{
    let result = commit.await.map_err(AcknowledgeError::Commit)?;
    acknowledge(result).await.map_err(AcknowledgeError::Acknowledge)
}
