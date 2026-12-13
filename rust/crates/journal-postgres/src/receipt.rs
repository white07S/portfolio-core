use contracts::{EventId, Source};
use inbox::{Delivery, Receipt, ReceiptRef, ReceiptTransaction};
use journal::{Disposition, RecordSeq, SourceKey, StreamId, TurnId};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, Row};

use crate::Error;

/// Original transport data for one turn in an append batch. The ingress adapter allocates
/// `reference` before admission and puts [`source_key`] into the input record. Bind the external
/// source to the authenticated publisher at ingress; never trust a payload's claimed source.
#[derive(Debug, Clone, Copy)]
pub struct InputReceipt<'a> {
    pub index: usize,
    pub reference: ReceiptRef,
    pub delivery: Delivery<'a>,
}

/// The fixed receipt reference as a journal source key (32 lowercase hexadecimal characters).
/// This is only an encoding, not a hash of the external identity or payload.
pub fn source_key(reference: ReceiptRef) -> Result<SourceKey, journal::StoreError> {
    let encoded = format!("{:032x}", u128::from_be_bytes(reference.0));
    SourceKey::new(&encoded).map_err(|_| journal::StoreError::InvalidBatch)
}

/// An owned [`InputReceipt`] and the source tag and key that identify its input.
#[derive(Debug)]
pub(crate) struct Held {
    pub key: SourceKey,
    pub source_tag: u16,
    pub reference: ReceiptRef,
    pub source: Source,
    pub delivery_id: EventId,
    pub payload: Vec<u8>,
}

impl Held {
    pub(crate) fn receipt(&self, index: usize) -> InputReceipt<'_> {
        InputReceipt {
            index,
            reference: self.reference,
            delivery: Delivery {
                source: &self.source,
                delivery_id: &self.delivery_id,
                payload: &self.payload,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResultRef {
    pub version: u32,
    pub stream: StreamId,
    pub turn: TurnId,
    pub end: RecordSeq,
    pub disposition: Disposition,
}

/// A stored result, refused if it is not one this version writes.
pub(crate) fn result_ref(bytes: &[u8]) -> Result<ResultRef, Error> {
    let result: ResultRef = serde_json::from_slice(bytes).map_err(|_| Error::Corrupt)?;
    if result.version != 1 || result.end < result.turn.seq() {
        return Err(Error::Corrupt);
    }
    Ok(result)
}

pub(crate) struct Receipts<'a>(pub &'a mut PgConnection);

impl ReceiptTransaction<ResultRef> for Receipts<'_> {
    type Error = Error;

    async fn insert(
        &mut self,
        delivery: Delivery<'_>,
        reference: ReceiptRef,
        result: ResultRef,
    ) -> Result<Option<Receipt<ResultRef>>, Error> {
        let encoded = serde_json::to_vec(&result).map_err(|_| Error::Corrupt)?;
        let inserted = sqlx::query(
            "INSERT INTO inbox_receipt (reference, source, delivery_id, payload, result) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (source, delivery_id) DO NOTHING RETURNING reference",
        )
        .bind(reference.0.as_slice())
        .bind(delivery.source.as_str())
        .bind(delivery.delivery_id.as_str())
        .bind(delivery.payload)
        .bind(encoded)
        .fetch_optional(&mut *self.0)
        .await?;
        if inserted.is_some() {
            return Ok(None);
        }
        // A separate READ COMMITTED statement sees a concurrent insertion after it commits.
        let row = sqlx::query(
            "SELECT reference, payload, result FROM inbox_receipt WHERE source = $1 AND delivery_id = $2",
        )
        .bind(delivery.source.as_str())
        .bind(delivery.delivery_id.as_str())
        .fetch_one(&mut *self.0)
        .await?;
        let result = result_ref(&row.try_get::<Vec<u8>, _>("result")?)?;
        let reference: Vec<u8> = row.try_get("reference")?;
        Ok(Some(Receipt {
            reference: ReceiptRef(reference.try_into().map_err(|_| Error::Corrupt)?),
            payload: row.try_get("payload")?,
            result,
        }))
    }
}
