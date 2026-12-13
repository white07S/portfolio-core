use std::future::Future;

use contracts::{EventId, Source};

use crate::{Delivery, Poison, PoisonHandler, PoisonReason, ReceiptRef};

/// A parked input whose obligation is not resolved, as read back from the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parked {
    pub source: Source,
    pub delivery_id: EventId,
    pub payload: Vec<u8>,
    pub reason: PoisonReason,
}

impl Parked {
    #[must_use]
    pub fn poison(&self) -> Poison<'_> {
        Poison {
            delivery: Delivery {
                source: &self.source,
                delivery_id: &self.delivery_id,
                payload: &self.payload,
            },
            reason: self.reason,
        }
    }
}

/// What the receipts say about a delivery, from its identity and exact bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup<R> {
    /// No receipt is recorded under this identity.
    New,
    /// These bytes are recorded under this identity, with this original result.
    Duplicate(R),
    /// Other bytes are recorded under this identity.
    Conflict,
}

/// A store that records receipts with its own appends and keeps parked inputs, as an admission
/// bridge needs it. Its [`PoisonHandler::alert`] resolves the parked input's obligation: call it
/// only once what the input requires, such as a committed fault, is durable.
pub trait InboxStore: PoisonHandler {
    /// What an appended input carries to name its receipt.
    type Key: Copy + PartialEq;

    /// What a receipt says its input resulted in.
    type Original;

    /// Keep this original for the input with the mapped `source_tag` and returned key. It
    /// replaces the one held before and stays until the next call, so that a retried append
    /// records the same receipt.
    fn hold(
        &mut self,
        source_tag: u16,
        reference: ReceiptRef,
        delivery: Delivery<'_>,
    ) -> Result<Self::Key, Self::Error>;

    /// Look up the receipt under this identity and compare its bytes with the delivery's, as
    /// [`crate::record`] does. The original must belong to the mapped `source_tag`. It writes nothing.
    fn lookup(
        &mut self,
        source_tag: u16,
        delivery: Delivery<'_>,
    ) -> impl Future<Output = Result<Lookup<Self::Original>, Self::Error>> + Send;

    /// Whether exactly these bytes were parked under this identity and their obligation is
    /// resolved. Such a redelivery is only acknowledged.
    fn resolved(&mut self, delivery: Delivery<'_>) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// The oldest parked input whose obligation is unresolved.
    fn unresolved(&mut self) -> impl Future<Output = Result<Option<Parked>, Self::Error>> + Send;
}
