use crate::{Error, PostgresJournal, configure, position, sql_position};
use journal::{Frame, Page, RecordSeq, StoreError};
use sqlx::{Connection, Row};

impl PostgresJournal {
    pub(crate) async fn read_page(
        &mut self,
        after: RecordSeq,
        bytes: &mut [u8],
        frames: &mut [Frame],
    ) -> Result<Page, Error> {
        let mut tx = self.connection.begin().await?;
        let result = async {
            configure(&mut tx).await?;
            let end: i64 =
                sqlx::query_scalar("SELECT committed_end FROM journal_stream WHERE stream_id = $1 FOR SHARE")
                    .bind(self.stream.bytes().as_slice())
                    .fetch_one(&mut *tx)
                    .await?;
            let committed_end = position(end)?;
            if after != RecordSeq::BEFORE_FIRST {
                require_turn_end(&mut tx, self.stream, after, committed_end).await?;
            }
            let mut cursor = after;
            let mut used = 0_usize;
            let mut count = 0_usize;
            for frame in frames {
                if cursor == committed_end {
                    break;
                }
                let row = sqlx::query(
                    "SELECT first_seq, end_seq, CASE WHEN octet_length(document) <= $3 THEN document END AS \
                 document FROM journal_turn WHERE stream_id = $1 AND first_seq > $2 ORDER BY first_seq \
                 LIMIT 1",
                )
                .bind(self.stream.bytes().as_slice())
                .bind(sql_position(cursor)?)
                .bind(i64::try_from(self.codec.limits().turn_bytes()).map_err(|_| Error::Corrupt)?)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(Error::Corrupt)?;
                let document: Option<Vec<u8>> = row.try_get("document")?;
                let document = document.ok_or(Error::Corrupt)?;
                let turn: journal::Turn<serde_json::Value, serde_json::Value> =
                    self.codec.decode_turn(&document).map_err(StoreError::from)?;
                let first = position(row.try_get("first_seq")?)?;
                let end = position(row.try_get("end_seq")?)?;
                if cursor.next().ok() != Some(first)
                    || turn.input().seq() != first
                    || turn.footer().end != end
                    || end > committed_end
                    || turn.input().stream_id() != self.stream
                    || turn.manifest_id() != self.manifest_id
                {
                    return Err(Error::Corrupt);
                }
                let free = bytes.get_mut(used..).ok_or(Error::Corrupt)?;
                let Some(out) = free.get_mut(..document.len()) else {
                    if count > 0 {
                        break;
                    }
                    return Err(StoreError::BufferTooSmall {
                        required: document.len(),
                    }
                    .into());
                };
                out.copy_from_slice(&document);
                *frame = Frame {
                    end,
                    len: document.len(),
                };
                used = used.checked_add(document.len()).ok_or(Error::Corrupt)?;
                count = count.checked_add(1).ok_or(Error::Corrupt)?;
                cursor = end;
            }
            Ok(Page {
                turns: count,
                committed_end,
            })
        }
        .await;
        tx.rollback().await?;
        result
    }
}

// Shared by page reads and snapshot publication: positions name complete committed turns.
pub(crate) async fn require_turn_end(
    connection: &mut sqlx::PgConnection,
    stream: journal::StreamId,
    at: RecordSeq,
    committed_end: RecordSeq,
) -> Result<(), Error> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM journal_turn WHERE stream_id = $1 AND end_seq = $2)",
    )
    .bind(stream.bytes().as_slice())
    .bind(sql_position(at)?)
    .fetch_one(connection)
    .await?;
    if !exists || at > committed_end {
        return Err(StoreError::NotATurnEnd.into());
    }
    Ok(())
}
