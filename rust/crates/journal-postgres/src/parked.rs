//! Parked inputs in `inbox_poison`, on the journal's own connection.

use std::sync::Arc;

use contracts::{EventId, Source};
use inbox::{Delivery, InboxStore, Lookup, Parked, Poison, PoisonHandler, PoisonReason, ReceiptRef};
use journal::{RecordSeq, SourceKey, StoreError, TurnId};
use sqlx::{Connection, Row};

use crate::receipt::{Held, result_ref};
use crate::{Error, PostgresJournal, configure, source_key};

/// The stored names of the reasons, as the inbox migration lists them.
const REASONS: [(PoisonReason, &str); 5] = [
    (PoisonReason::Undecodable, "undecodable"),
    (PoisonReason::UnknownType, "unknown_type"),
    (PoisonReason::UnknownVersion, "unknown_version"),
    (PoisonReason::MaxDeliveries, "max_deliveries"),
    (PoisonReason::ConflictingDuplicate, "conflicting_duplicate"),
];

fn name(reason: PoisonReason) -> Result<&'static str, Error> {
    REASONS
        .iter()
        .find(|(known, _)| *known == reason)
        .map(|(_, name)| *name)
        .ok_or(Error::Corrupt)
}

impl PoisonHandler for PostgresJournal {
    type Error = Error;

    /// An identical row, with the same bytes and reason, is kept as it is.
    async fn park(&mut self, poison: Poison<'_>) -> Result<(), Error> {
        let reason = name(poison.reason)?;
        let mut tx = self.session.connection.begin().await?;
        configure(&mut tx).await?;
        // Serialize attempts for one identity, also across streams that share the table.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1 || ' ' || $2, 0))")
            .bind(poison.delivery.source.as_str())
            .bind(poison.delivery.delivery_id.as_str())
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO inbox_poison (source, delivery_id, payload, reason) SELECT $1, $2, $3, $4 \
             WHERE NOT EXISTS (SELECT 1 FROM inbox_poison WHERE source = $1 AND delivery_id = $2 \
             AND payload = $3 AND reason = $4)",
        )
        .bind(poison.delivery.source.as_str())
        .bind(poison.delivery.delivery_id.as_str())
        .bind(poison.delivery.payload)
        .bind(reason)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Marks the parked row's obligation resolved. It sends nothing.
    async fn alert(&mut self, poison: Poison<'_>) -> Result<(), Error> {
        let reason = name(poison.reason)?;
        let mut tx = self.session.connection.begin().await?;
        configure(&mut tx).await?;
        sqlx::query(
            "UPDATE inbox_poison SET alerted_at = now() WHERE source = $1 AND delivery_id = $2 \
             AND payload = $3 AND reason = $4 AND alerted_at IS NULL",
        )
        .bind(poison.delivery.source.as_str())
        .bind(poison.delivery.delivery_id.as_str())
        .bind(poison.delivery.payload)
        .bind(reason)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

impl InboxStore for PostgresJournal {
    type Key = SourceKey;
    type Original = (TurnId, RecordSeq);

    fn hold(
        &mut self,
        source_tag: u16,
        reference: ReceiptRef,
        delivery: Delivery<'_>,
    ) -> Result<SourceKey, Error> {
        let key = source_key(reference)?;
        self.held = Some(Arc::new(Held {
            key,
            source_tag,
            reference,
            source: delivery.source.clone(),
            delivery_id: delivery.delivery_id.clone(),
            payload: delivery.payload.to_vec(),
        }));
        Ok(key)
    }

    /// A receipt of these bytes from another stream is [`StoreError::WrongStream`], as for an
    /// append.
    async fn lookup(&mut self, delivery: Delivery<'_>) -> Result<Lookup<Self::Original>, Error> {
        let mut tx = self.session.connection.begin().await?;
        configure(&mut tx).await?;
        let row =
            sqlx::query("SELECT payload, result FROM inbox_receipt WHERE source = $1 AND delivery_id = $2")
                .bind(delivery.source.as_str())
                .bind(delivery.delivery_id.as_str())
                .fetch_optional(&mut *tx)
                .await?;
        tx.rollback().await?;
        let Some(row) = row else {
            return Ok(Lookup::New);
        };
        if row.try_get::<Vec<u8>, _>("payload")? != delivery.payload {
            return Ok(Lookup::Conflict);
        }
        let result = result_ref(&row.try_get::<Vec<u8>, _>("result")?)?;
        if result.stream != self.session.stream {
            return Err(StoreError::WrongStream.into());
        }
        Ok(Lookup::Duplicate((result.turn, result.end)))
    }

    async fn resolved(&mut self, delivery: Delivery<'_>) -> Result<bool, Error> {
        let mut tx = self.session.connection.begin().await?;
        configure(&mut tx).await?;
        let resolved = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM inbox_poison WHERE source = $1 AND delivery_id = $2 \
             AND payload = $3 AND alerted_at IS NOT NULL)",
        )
        .bind(delivery.source.as_str())
        .bind(delivery.delivery_id.as_str())
        .bind(delivery.payload)
        .fetch_one(&mut *tx)
        .await?;
        tx.rollback().await?;
        Ok(resolved)
    }

    async fn unresolved(&mut self) -> Result<Option<Parked>, Error> {
        let mut tx = self.session.connection.begin().await?;
        configure(&mut tx).await?;
        let row = sqlx::query(
            "SELECT source, delivery_id, payload, reason FROM inbox_poison WHERE alerted_at IS NULL \
             ORDER BY id LIMIT 1",
        )
        .fetch_optional(&mut *tx)
        .await?;
        tx.rollback().await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let stored: String = row.try_get("reason")?;
        let (reason, _) = REASONS
            .iter()
            .find(|(_, name)| *name == stored)
            .ok_or(Error::Corrupt)?;
        Ok(Some(Parked {
            source: Source::new(row.try_get::<String, _>("source")?).map_err(|_| Error::Corrupt)?,
            delivery_id: EventId::new(row.try_get::<String, _>("delivery_id")?)
                .map_err(|_| Error::Corrupt)?,
            payload: row.try_get("payload")?,
            reason: *reason,
        }))
    }
}
