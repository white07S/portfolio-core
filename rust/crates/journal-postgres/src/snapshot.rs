use journal::{Snapshot, Snapshots, StoreError, StoredSnapshot};
use serde::Serialize;
use sqlx::{Connection, Row};

use crate::{Error, PostgresJournal, configure, position, read::require_turn_end, sql_position};

impl PostgresJournal {
    async fn publish_snapshot<S: Serialize + Sync>(&mut self, snapshot: &Snapshot<S>) -> Result<(), Error> {
        if snapshot.stream_id() != self.session.stream || snapshot.manifest_id() != self.session.manifest_id {
            return Err(StoreError::WrongStream.into());
        }
        let mut document = vec![0; self.session.codec.limits().snapshot_bytes()];
        let len = self
            .session
            .codec
            .encode_snapshot(snapshot, &mut document)
            .map_err(StoreError::from)?;
        document.truncate(len);
        let mut tx = self.session.connection.begin().await?;
        let result = async {
            configure(&mut tx).await?;
            let end: i64 = sqlx::query_scalar(
                "SELECT committed_end FROM journal_stream WHERE stream_id = $1 FOR UPDATE",
            )
            .bind(self.session.stream.bytes().as_slice())
            .fetch_one(&mut *tx)
            .await?;
            require_turn_end(&mut tx, self.session.stream, snapshot.at(), position(end)?).await?;
            let latest: Option<(i64, bool)> = sqlx::query_as(
                "SELECT at_seq, document = $2 FROM journal_snapshot WHERE stream_id = $1 \
                 ORDER BY at_seq DESC LIMIT 1",
            )
            .bind(self.session.stream.bytes().as_slice())
            .bind(&document)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some((at, identical)) = latest {
                let at = position(at)?;
                if snapshot.at() == at && identical {
                    return Ok(());
                }
                if snapshot.at() <= at {
                    return Err(StoreError::SnapshotConflict.into());
                }
            }
            sqlx::query("INSERT INTO journal_snapshot (stream_id, at_seq, document) VALUES ($1, $2, $3)")
                .bind(self.session.stream.bytes().as_slice())
                .bind(sql_position(snapshot.at())?)
                .bind(&document)
                .execute(&mut *tx)
                .await?;
            Ok(())
        }
        .await;
        match result {
            Ok(()) => {
                tx.commit().await.map_err(|_| StoreError::UnknownOutcome)?;
                Ok(())
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    async fn load_snapshot(&mut self, out: &mut [u8]) -> Result<Option<StoredSnapshot>, Error> {
        let mut tx = self.session.connection.begin().await?;
        let result = async {
            configure(&mut tx).await?;
            let end: i64 = sqlx::query_scalar(
                "SELECT committed_end FROM journal_stream WHERE stream_id = $1 FOR SHARE",
            )
            .bind(self.session.stream.bytes().as_slice())
            .fetch_one(&mut *tx)
            .await?;
            let end = position(end)?;
            let mut before: Option<i64> = None;
            loop {
                // Fetch one bounded document at a time, including when damaged rows are huge.
                let row = sqlx::query(
                    "SELECT s.at_seq, CASE WHEN octet_length(s.document) <= $4 THEN s.document END AS document \
                     FROM journal_snapshot s JOIN journal_turn t ON t.stream_id = s.stream_id AND t.end_seq = s.at_seq \
                     WHERE s.stream_id = $1 AND s.at_seq <= $2 AND ($3::bigint IS NULL OR s.at_seq < $3) \
                     ORDER BY s.at_seq DESC LIMIT 1",
                )
                .bind(self.session.stream.bytes().as_slice())
                .bind(sql_position(end)?)
                .bind(before)
                .bind(i64::try_from(self.session.codec.limits().snapshot_bytes()).map_err(|_| Error::Corrupt)?)
                .fetch_optional(&mut *tx)
                .await?;
                let Some(row) = row else { return Ok(None); };
                let at: i64 = row.try_get("at_seq")?;
                before = Some(at);
                let document: Option<Vec<u8>> = row.try_get("document")?;
                let Some(document) = document else { continue; };
                let Ok(snapshot) = self.session.codec.decode_snapshot::<serde_json::Value>(&document) else {
                    continue;
                };
                if snapshot.stream_id() != self.session.stream || snapshot.manifest_id() != self.session.manifest_id
                    || sql_position(snapshot.at())? != at {
                    continue;
                }
                let len = document.len();
                out.get_mut(..len).ok_or(StoreError::BufferTooSmall { required: len })?
                    .copy_from_slice(&document);
                return Ok(Some(StoredSnapshot { at: snapshot.at(), len }));
            }
        }.await;
        tx.rollback().await?;
        result
    }
}

impl Snapshots for PostgresJournal {
    async fn store_snapshot<S: Serialize + Sync>(
        &mut self,
        snapshot: &Snapshot<S>,
    ) -> Result<(), StoreError> {
        self.publish_snapshot(snapshot).await.map_err(Into::into)
    }

    async fn latest_snapshot(&mut self, out: &mut [u8]) -> Result<Option<StoredSnapshot>, StoreError> {
        self.load_snapshot(out).await.map_err(Into::into)
    }
}
