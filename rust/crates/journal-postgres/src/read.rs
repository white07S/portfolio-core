use crate::{Error, PostgresJournal, PostgresReader, begin_read, position, sql_position};
use journal::{Codec, Frame, ManifestId, Page, RecordSeq, StoreError, StreamId};
use sqlx::{PgConnection, Row};

impl PostgresJournal {
    /// Return the original encoded turn containing output `at` in this stream.
    /// The caller selects positions with `Deliveries::pending` and decodes the domain payload.
    /// Missing records, input positions and inconsistent framing are store errors.
    pub async fn turn_for_output(&mut self, at: RecordSeq) -> Result<Vec<u8>, StoreError> {
        let mut tx = begin_read(&mut self.session.connection).await?;
        let result = async {
            let committed_end = read_end(&mut tx, self.session.stream).await?;
            let (first, _, document) = read_turn(
                &mut tx,
                self.session.codec,
                self.session.stream,
                self.session.manifest_id,
                committed_end,
                at,
            )
            .await?;
            // The codec verifies that every record after the input through the footer's end
            // is a consecutive output.
            if at == first {
                return Err(Error::Corrupt);
            }
            Ok(document)
        }
        .await;
        tx.rollback().await.map_err(Error::from)?;
        result.map_err(Into::into)
    }
}

impl PostgresReader {
    /// Fill a page of whole committed turns after `after`, as in [`journal::Journal::read`].
    pub async fn read(
        &mut self,
        after: RecordSeq,
        bytes: &mut [u8],
        frames: &mut [Frame],
    ) -> Result<Page, StoreError> {
        let mut tx = begin_read(&mut self.connection).await?;
        let result = async {
            let committed_end = read_end(&mut tx, self.stream).await?;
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
                let next = cursor.next().map_err(|_| Error::Corrupt)?;
                let (first, end, document) = read_turn(
                    &mut tx,
                    self.codec,
                    self.stream,
                    self.manifest_id,
                    committed_end,
                    next,
                )
                .await?;
                if first != next {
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
        tx.rollback().await.map_err(Error::from)?;
        result.map_err(Into::into)
    }
}

async fn read_end(connection: &mut PgConnection, stream: StreamId) -> Result<RecordSeq, Error> {
    // The session lock excludes appends across pages. A row lock would require UPDATE.
    let end: i64 = sqlx::query_scalar("SELECT committed_end FROM journal_stream WHERE stream_id = $1")
        .bind(stream.bytes().as_slice())
        .fetch_one(connection)
        .await?;
    position(end)
}

// Seek by the (stream_id, end_seq) index. Even in a gap, fetch at most one bounded document.
async fn read_turn(
    connection: &mut PgConnection,
    codec: Codec,
    stream: StreamId,
    manifest: ManifestId,
    committed_end: RecordSeq,
    at: RecordSeq,
) -> Result<(RecordSeq, RecordSeq, Vec<u8>), Error> {
    let row = sqlx::query(
        "SELECT first_seq, end_seq, CASE WHEN octet_length(document) <= $3 THEN document END AS \
         document FROM journal_turn WHERE stream_id = $1 AND end_seq >= $2 ORDER BY end_seq LIMIT 1",
    )
    .bind(stream.bytes().as_slice())
    .bind(sql_position(at)?)
    .bind(i64::try_from(codec.limits().turn_bytes()).map_err(|_| Error::Corrupt)?)
    .fetch_optional(connection)
    .await?
    .ok_or(Error::Corrupt)?;
    let first = position(row.try_get("first_seq")?)?;
    let end = position(row.try_get("end_seq")?)?;
    if first > at || end > committed_end {
        return Err(Error::Corrupt);
    }
    let document: Option<Vec<u8>> = row.try_get("document")?;
    let document = document.ok_or(Error::Corrupt)?;
    let turn: journal::Turn<serde_json::Value, serde_json::Value> =
        codec.decode_turn(&document).map_err(StoreError::from)?;
    if turn.input().seq() != first
        || turn.footer().end != end
        || turn.input().stream_id() != stream
        || turn.manifest_id() != manifest
    {
        return Err(Error::Corrupt);
    }
    Ok((first, end, document))
}

// Shared by page reads and snapshot publication: positions name complete committed turns.
pub(crate) async fn require_turn_end(
    connection: &mut PgConnection,
    stream: StreamId,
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
