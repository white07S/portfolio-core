use inbox::Recorded;
use journal::{Append, Appended, RecordSeq, StoreError};
use serde::Serialize;
use sqlx::Connection;

use crate::delivery::{record_obligations, same_obligations};
use crate::receipt::{Receipts, ResultRef};
use crate::{Error, InputReceipt, PostgresJournal, configure, position, source_key, sql_position};

impl PostgresJournal {
    /// Atomically append complete turns, their exact transport receipts, delivery obligations,
    /// outbox rows and the new end.
    /// Success means synchronous durable commit. A commit error is `UnknownOutcome`: read or
    /// retry the same append, never acknowledge it as failed or successful without resolution.
    /// A duplicate/conflict rolls back the entire candidate batch, including new receipts.
    /// Cancellation before commit rolls back; cancellation while committing has an unknown
    /// outcome. `receipts` must supply exactly one entry per input with a source key.
    pub async fn append_with_receipts<I: Serialize + Sync, O: Serialize + Sync>(
        &mut self,
        append: Append<'_, I, O>,
        receipts: &[InputReceipt<'_>],
    ) -> Result<Appended, Error> {
        let end = append.validate(self.session.stream, self.session.manifest_id)?;
        validate_receipts(&append, receipts)?;
        self.append_validated(append, end, receipts).await
    }

    pub(super) async fn append_validated<I: Serialize + Sync, O: Serialize + Sync>(
        &mut self,
        append: Append<'_, I, O>,
        end: RecordSeq,
        receipts: &[InputReceipt<'_>],
    ) -> Result<Appended, Error> {
        let mut documents = Vec::with_capacity(append.turns.len());
        for turn in append.turns {
            let mut document = vec![0; self.session.codec.limits().turn_bytes()];
            let len = self
                .session
                .codec
                .encode_turn(turn, &mut document)
                .map_err(StoreError::from)?;
            document.truncate(len);
            documents.push(document);
        }
        let mut tx = self.session.connection.begin().await?;
        let result = async {
            configure(&mut tx).await?;
            let committed: i64 = sqlx::query_scalar(
                "SELECT committed_end FROM journal_stream WHERE stream_id = $1 FOR UPDATE",
            )
            .bind(self.session.stream.bytes().as_slice())
            .fetch_one(&mut *tx)
            .await?;
            let committed_end = position(committed)?;
            let mut recorded = None;
            // Iteration in turn order makes the returned duplicate index deterministic.
            for (index, turn) in append.turns.iter().enumerate() {
                let Some(receipt) = receipts.iter().find(|receipt| receipt.index == index) else {
                    continue;
                };
                let result = ResultRef {
                    version: 1,
                    stream: self.session.stream,
                    turn: turn.input().turn_id(),
                    end: turn.footer().end,
                    disposition: turn.footer().disposition,
                };
                match inbox::record(
                    &mut Receipts {
                        connection: &mut tx,
                        codec: self.session.codec,
                        stream: self.session.stream,
                        source_tag: turn.input().source().get(),
                    },
                    receipt.delivery,
                    receipt.reference,
                    result,
                )
                .await?
                {
                    Recorded::Inserted { .. } => {}
                    Recorded::Conflict { .. } => return Err(StoreError::ReceiptConflict { index }.into()),
                    Recorded::Duplicate { result, .. } => {
                        if recorded.is_none() && result.turn != turn.input().turn_id() {
                            recorded = Some(Appended::AlreadyRecorded {
                                index,
                                original: result.turn,
                                end: result.end,
                            });
                        }
                    }
                }
            }
            // Receipts take precedence over stale expected-end/occupied-position conflicts.
            if let Some(recorded) = recorded {
                return Ok(recorded);
            }
            if append.expected_end != committed_end {
                let mut identical = true;
                for (turn, document) in append.turns.iter().zip(&documents) {
                    let stored: Option<Vec<u8>> = sqlx::query_scalar(
                        "SELECT document FROM journal_turn WHERE stream_id = $1 AND first_seq = $2",
                    )
                    .bind(self.session.stream.bytes().as_slice())
                    .bind(sql_position(turn.input().seq())?)
                    .fetch_optional(&mut *tx)
                    .await?;
                    if stored.as_ref() != Some(document) {
                        identical = false;
                        break;
                    }
                }
                identical = identical
                    && same_obligations(
                        &mut tx,
                        self.session.stream,
                        append.expected_end,
                        end,
                        append.obligations,
                    )
                    .await?;
                return if identical {
                    Ok(Appended::Retried { end })
                } else {
                    Err(StoreError::PositionConflict { committed_end }.into())
                };
            }
            for (index, (turn, document)) in append.turns.iter().zip(&documents).enumerate() {
                let reference = receipts
                    .iter()
                    .find(|receipt| receipt.index == index)
                    .map(|receipt| receipt.reference.0.to_vec());
                sqlx::query(
                    "INSERT INTO journal_turn (stream_id, first_seq, end_seq, document, receipt_ref) VALUES \
                 ($1, $2, $3, $4, $5)",
                )
                .bind(self.session.stream.bytes().as_slice())
                .bind(sql_position(turn.input().seq())?)
                .bind(sql_position(turn.footer().end)?)
                .bind(document)
                .bind(reference)
                .execute(&mut *tx)
                .await?;
            }
            record_obligations(
                self.session.codec,
                self.session.stream,
                self.publication.as_ref(),
                &mut tx,
                &append,
                &documents,
            )
            .await?;
            let changed = sqlx::query(
                "UPDATE journal_stream SET committed_end = $1 WHERE stream_id = $2 AND committed_end = $3",
            )
            .bind(sql_position(end)?)
            .bind(self.session.stream.bytes().as_slice())
            .bind(committed)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if changed != 1 {
                return Err(Error::Corrupt);
            }
            Ok(Appended::Committed { end })
        }
        .await;
        match result {
            Ok(committed @ Appended::Committed { .. }) => {
                tx.commit().await.map_err(|_| StoreError::UnknownOutcome)?;
                Ok(committed)
            }
            other => {
                tx.rollback().await?;
                other
            }
        }
    }
}

fn validate_receipts<I, O>(append: &Append<'_, I, O>, receipts: &[InputReceipt<'_>]) -> Result<(), Error> {
    for (index, turn) in append.turns.iter().enumerate() {
        let mut matching = receipts.iter().filter(|receipt| receipt.index == index);
        match (turn.input().source_key(), matching.next(), matching.next()) {
            (None, None, None) => {}
            (Some(key), Some(receipt), None) if key == source_key(receipt.reference)? => {}
            _ => return Err(StoreError::InvalidBatch.into()),
        }
    }
    for (index, receipt) in receipts.iter().enumerate() {
        if receipt.index >= append.turns.len() {
            return Err(StoreError::InvalidBatch.into());
        }
        for earlier in receipts.iter().take(index) {
            if earlier.delivery.source == receipt.delivery.source
                && earlier.delivery.delivery_id == receipt.delivery.delivery_id
            {
                return Err(if earlier.delivery.payload == receipt.delivery.payload {
                    StoreError::InvalidBatch
                } else {
                    StoreError::ReceiptConflict { index: receipt.index }
                }
                .into());
            }
            if earlier.reference == receipt.reference {
                return Err(StoreError::InvalidBatch.into());
            }
        }
    }
    Ok(())
}
