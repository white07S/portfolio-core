use std::{future::Future, num::NonZeroU32};

use contracts::{DecodeError, Envelope};

use crate::Delivery;

/// Stable reasons for retaining an input outside the decision turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoisonReason {
    Undecodable,
    UnknownType,
    UnknownVersion,
    MaxDeliveries,
    /// An existing receipt has the same transport key but different original bytes.
    ConflictingDuplicate,
}

/// Original bytes and identity to retain for operator reconciliation.
#[derive(Debug, Clone, Copy)]
pub struct Poison<'a> {
    pub delivery: Delivery<'a>,
    pub reason: PoisonReason,
}

/// Caller-supplied parking storage and operator-alert hook; neither runs inside a turn.
pub trait PoisonHandler {
    type Error;

    /// Return only after original identity, bytes and reason are durably parked. Retrying
    /// identical content is idempotent. Different bytes for the same key must be retained
    /// separately or return a conflict error, never overwrite or silently count as parked.
    /// Success must also preserve a pending alert/fault obligation for recovery after a crash.
    fn park(&mut self, poison: Poison<'_>) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Called only after parking commits. Alerts are at least once: retries may call this
    /// again. Resolve the pending obligation only after success; recover it on startup even
    /// if the broker no longer delivers the input. Supply a coded fault/hold to the node at
    /// the future admission bridge; no node dependency belongs in this crate.
    fn alert(&mut self, poison: Poison<'_>) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

#[derive(Debug, PartialEq, Eq)]
pub enum PoisonError<E> {
    Park(E),
    Alert(E),
}

/// Durably retain an input and request operator reconciliation through the alert hook.
///
/// For `Recorded::Conflict`, first roll back the receipt transaction and all candidate writes,
/// then call this with the conflicting delivery and `PoisonReason::ConflictingDuplicate`.
/// Never replace the original receipt or wait for the application's retry budget to expire.
/// Success permits acknowledging the retained input, not applying it. Neither an error nor
/// cancellation permits acknowledgement; retry parking idempotently and recover pending alerts
/// through the handler. This function starts no transaction and runs outside the decision turn.
pub async fn park_and_alert<H: PoisonHandler>(
    poison: Poison<'_>,
    handler: &mut H,
) -> Result<(), PoisonError<H::Error>> {
    handler.park(poison).await.map_err(PoisonError::Park)?;
    handler.alert(poison).await.map_err(PoisonError::Alert)
}

#[derive(Debug)]
pub enum Admission {
    Ready(Box<Envelope>),
    /// Durably retained and the hook succeeded; safe to acknowledge the parked input.
    /// This does not mean that a business effect occurred.
    Parked(PoisonReason),
}

/// Decode a delivery's envelope, or say why it must be parked. An envelope that claims another
/// source than the one the delivery is bound to is [`PoisonReason::Undecodable`].
pub fn decode(delivery: Delivery<'_>) -> Result<Envelope, PoisonReason> {
    match Envelope::decode(delivery.payload) {
        Ok(envelope) if envelope.source == *delivery.source => Ok(envelope),
        Ok(_) => Err(PoisonReason::Undecodable),
        Err(DecodeError::UnsupportedVersion { .. }) => Err(PoisonReason::UnknownVersion),
        Err(DecodeError::UnknownType(_)) => Err(PoisonReason::UnknownType),
        Err(
            DecodeError::Malformed(_) | DecodeError::InvalidField { .. } | DecodeError::InvalidData { .. },
        ) => Err(PoisonReason::Undecodable),
    }
}

/// Decode before admission, or durably park and alert without entering a decision turn.
///
/// `failed_deliveries` counts completed failed attempts, not the current delivery. At
/// `max_deliveries` failures the next admission parks; a successful last allowed attempt is
/// still admitted. After the last attempt fails, call again with the updated failure count
/// before terminating that broker delivery: do not rely on a broker sending one more retry.
/// First resolve any possibly committed receipt; an acknowledgement failure or unknown commit
/// is not an application failure and must not send an already-applied input to poison parking.
/// There is no default maximum: the caller supplies a nonzero limit matching its retry policy.
pub async fn admit<H: PoisonHandler>(
    delivery: Delivery<'_>,
    failed_deliveries: u32,
    max_deliveries: NonZeroU32,
    handler: &mut H,
) -> Result<Admission, PoisonError<H::Error>> {
    let reason = if failed_deliveries >= max_deliveries.get() {
        PoisonReason::MaxDeliveries
    } else {
        match decode(delivery) {
            Ok(envelope) => return Ok(Admission::Ready(Box::new(envelope))),
            Err(reason) => reason,
        }
    };
    park_and_alert(Poison { delivery, reason }, handler).await?;
    Ok(Admission::Parked(reason))
}
