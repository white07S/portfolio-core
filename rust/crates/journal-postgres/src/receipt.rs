use contracts::{EventId, Source};
use inbox::{Delivery, Receipt, ReceiptRef, ReceiptTransaction};
use journal::{Codec, Disposition, RecordSeq, SourceKey, StoreError, StreamId, Turn, TurnId};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, Row};

use crate::{Error, sql_position};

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

/// An owned [`InputReceipt`] and the source key that names it.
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

impl ResultRef {
    /// An older writer could attach a delivery to a local turn with the same key.
    /// Check the original reference even when redelivery proposes a fresh one.
    async fn verify_input(
        &self,
        connection: &mut PgConnection,
        codec: Codec,
        reference: ReceiptRef,
        source_tag: u16,
    ) -> Result<(), Error> {
        let document: Vec<u8> = sqlx::query_scalar(
            "SELECT document FROM journal_turn WHERE receipt_ref = $1 AND stream_id = $2 \
             AND first_seq = $3 AND end_seq = $4 AND octet_length(document) <= $5",
        )
        .bind(reference.0.as_slice())
        .bind(self.stream.bytes().as_slice())
        .bind(sql_position(self.turn.seq())?)
        .bind(sql_position(self.end)?)
        .bind(i64::try_from(codec.limits().turn_bytes()).map_err(|_| Error::Corrupt)?)
        .fetch_optional(connection)
        .await?
        .ok_or(Error::Corrupt)?;
        let turn: Turn<serde_json::Value, serde_json::Value> =
            codec.decode_turn(&document).map_err(|_| Error::Corrupt)?;
        let input = turn.input();
        if input.stream_id() != self.stream
            || input.turn_id() != self.turn
            || turn.footer().end != self.end
            || input.source().get() != source_tag
            || input.source_key() != Some(source_key(reference)?)
        {
            return Err(Error::Corrupt);
        }
        Ok(())
    }
}

/// A stored result, refused if it is not one this version writes.
fn result_ref(bytes: &[u8]) -> Result<ResultRef, Error> {
    let result: ResultRef = serde_json::from_slice(bytes).map_err(|_| Error::Corrupt)?;
    if result.version != 1 || result.end < result.turn.seq() {
        return Err(Error::Corrupt);
    }
    Ok(result)
}

pub(crate) struct Receipts<'a> {
    pub connection: &'a mut PgConnection,
    pub codec: Codec,
    pub stream: StreamId,
    pub source_tag: u16,
}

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
        .fetch_optional(&mut *self.connection)
        .await?;
        if inserted.is_some() {
            return Ok(None);
        }
        // A separate READ COMMITTED statement sees a concurrent insertion after it commits.
        let original = self.find(delivery).await?.ok_or(Error::Corrupt)?;
        Ok(Some(original))
    }
}

impl Receipts<'_> {
    pub(crate) async fn find(&mut self, delivery: Delivery<'_>) -> Result<Option<Receipt<ResultRef>>, Error> {
        let Some(row) = sqlx::query(
            "SELECT reference, payload, result FROM inbox_receipt WHERE source = $1 AND delivery_id = $2",
        )
        .bind(delivery.source.as_str())
        .bind(delivery.delivery_id.as_str())
        .fetch_optional(&mut *self.connection)
        .await?
        else {
            return Ok(None);
        };
        let result = result_ref(&row.try_get::<Vec<u8>, _>("result")?)?;
        let reference: Vec<u8> = row.try_get("reference")?;
        let reference = ReceiptRef(reference.try_into().map_err(|_| Error::Corrupt)?);
        let payload: Vec<u8> = row.try_get("payload")?;
        if payload == delivery.payload {
            if result.stream != self.stream {
                return Err(StoreError::WrongStream.into());
            }
            result
                .verify_input(self.connection, self.codec, reference, self.source_tag)
                .await?;
        }
        Ok(Some(Receipt {
            reference,
            payload,
            result,
        }))
    }
}
