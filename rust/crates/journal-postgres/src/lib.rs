#![doc = include_str!("../README.md")]

mod append;
mod delivery;
mod parked;
mod read;
mod receipt;
mod snapshot;

pub use delivery::{Publication, event_id};
pub use receipt::{InputReceipt, source_key};

use journal::{
    Append, Appended, Codec, Frame, Journal, Manifest, ManifestId, Page, RecordSeq, StoreError, StreamId,
};
use serde::Serialize;
use sqlx::{Connection, PgConnection, Postgres, Row, Transaction};

/// Apply atomically after `inbox::MIGRATION`, using your migration runner.
pub const MIGRATION: &str = include_str!("../migrations/0001_journal.sql");

/// Apply once, atomically after [`MIGRATION`], before opening this adapter.
pub const SNAPSHOT_MIGRATION: &str = include_str!("../migrations/0002_snapshots.sql");

/// Apply once, atomically after [`SNAPSHOT_MIGRATION`], before opening this adapter.
pub const DELIVERY_MIGRATION: &str = include_str!("../migrations/0003_delivery.sql");

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error("another reader or writer owns this stream")]
    WriterBusy,
    #[error("PostgreSQL requires fsync and full_page_writes enabled")]
    UnsafeDurability,
    #[error("unsupported journal database schema; expected version 3")]
    SchemaVersion,
    #[error("stored journal framing or metadata is inconsistent")]
    Corrupt,
    #[error("the stream was opened with another publication destination")]
    PublicationChanged,
    #[error(transparent)]
    Outbox(#[from] outbox::Error),
}

impl From<Error> for StoreError {
    fn from(error: Error) -> Self {
        match error {
            Error::Store(error) => error,
            Error::Corrupt | Error::SchemaVersion => Self::Corrupt,
            Error::PublicationChanged => Self::WrongStream,
            Error::Database(_) | Error::WriterBusy | Error::UnsafeDurability | Error::Outbox(_) => {
                Self::Unavailable
            }
        }
    }
}

/// Exclusive writer and reader for one stream. Owns a dedicated PostgreSQL session, never a
/// transaction-pooled connection. Dropping it closes the session and releases writer ownership.
/// No automatic reconnect: after connection loss, open again and resolve the durable history.
#[derive(Debug)]
pub struct PostgresJournal {
    session: PostgresReader,
    manifest: Vec<u8>,
    publication: Option<Publication>,
    /// The original delivery for appends through the `Journal` port.
    held: Option<std::sync::Arc<receipt::Held>>,
}

impl PostgresJournal {
    /// Create or reopen the stream with exactly this immutable manifest. A new manifest is
    /// durably committed before return. Uses a session advisory lock scoped by table and stream.
    /// Cancellation closes the consumed connection, including any lock it acquired.
    /// Publishes nothing: every obligation is settled through `journal::Deliveries`.
    pub async fn open<C: Serialize, D: Serialize, L: Serialize, B: Serialize, K: Serialize>(
        connection: PgConnection,
        codec: Codec,
        manifest: &Manifest<C, D, L, B, K>,
    ) -> Result<Self, Error> {
        Self::open_with(connection, codec, manifest, None).await
    }

    /// As [`PostgresJournal::open`], projecting the records owed to the publication's destination
    /// into the `outbox` table. The destination, or its absence, is fixed by the stream's first
    /// open: put the same selection in your manifest.
    pub async fn open_publishing<C: Serialize, D: Serialize, L: Serialize, B: Serialize, K: Serialize>(
        connection: PgConnection,
        codec: Codec,
        manifest: &Manifest<C, D, L, B, K>,
        publication: Publication,
    ) -> Result<Self, Error> {
        Self::open_with(connection, codec, manifest, Some(publication)).await
    }

    async fn open_with<C: Serialize, D: Serialize, L: Serialize, B: Serialize, K: Serialize>(
        mut connection: PgConnection,
        codec: Codec,
        manifest: &Manifest<C, D, L, B, K>,
        publication: Option<Publication>,
    ) -> Result<Self, Error> {
        let encoded = prepare_open(&mut connection, codec, manifest).await?;
        let durable: bool = sqlx::query_scalar(
            "SELECT current_setting('fsync') = 'on' AND current_setting('full_page_writes') = 'on'",
        )
        .fetch_one(&mut connection)
        .await?;
        if !durable {
            return Err(Error::UnsafeDurability);
        }
        let mut tx = connection.begin().await?;
        configure(&mut tx).await?;
        sqlx::query(
            "INSERT INTO journal_stream (stream_id, manifest) VALUES ($1, $2) ON CONFLICT \
                 (stream_id) DO NOTHING",
        )
        .bind(manifest.stream_id().bytes().as_slice())
        .bind(&encoded)
        .execute(&mut *tx)
        .await?;
        lock_stream(&mut tx, manifest.stream_id(), &encoded).await?;
        let selected = publication
            .as_ref()
            .map_or(-1, |publication| i32::from(publication.destination().0));
        let fixed: i32 = sqlx::query_scalar(
            "UPDATE journal_stream SET publication = coalesce(publication, $2) WHERE stream_id = $1 \
             RETURNING publication",
        )
        .bind(manifest.stream_id().bytes().as_slice())
        .bind(selected)
        .fetch_one(&mut *tx)
        .await?;
        if fixed != selected {
            return Err(Error::PublicationChanged);
        }
        tx.commit().await.map_err(|_| StoreError::UnknownOutcome)?;
        Ok(Self {
            session: PostgresReader {
                connection,
                codec,
                stream: manifest.stream_id(),
                manifest_id: manifest.manifest_id(),
            },
            manifest: encoded,
            publication,
            held: None,
        })
    }

    /// Release ownership synchronously. A dropped journal also closes its session.
    pub async fn close(self) -> Result<(), Error> {
        self.session.close().await
    }
}

/// Exclusive, read-only access to the committed turns of an existing stream.
#[derive(Debug)]
pub struct PostgresReader {
    connection: PgConnection,
    codec: Codec,
    stream: StreamId,
    manifest_id: ManifestId,
}

/// Opening a reader can also fail because the stream has never been created.
#[derive(Debug, thiserror::Error)]
pub enum OpenReaderError {
    #[error("no such stream")]
    NoSuchStream,
    #[error(transparent)]
    Journal(#[from] Error),
}

impl PostgresReader {
    /// Check the exact manifest and take the same session lock as [`PostgresJournal::open`].
    /// A competing owner gives [`OpenReaderError::Journal`] with [`Error::WriterBusy`].
    /// Closing or dropping the reader releases the lock, as does losing the session.
    pub async fn open<C: Serialize, D: Serialize, L: Serialize, B: Serialize, K: Serialize>(
        mut connection: PgConnection,
        codec: Codec,
        manifest: &Manifest<C, D, L, B, K>,
    ) -> Result<Self, OpenReaderError> {
        let encoded = prepare_open(&mut connection, codec, manifest).await?;
        let stream = manifest.stream_id();
        let mut tx = begin_read(&mut connection).await?;
        match lock_stream(&mut tx, stream, &encoded).await {
            Err(Error::Database(sqlx::Error::RowNotFound)) => return Err(OpenReaderError::NoSuchStream),
            result => result?,
        }
        // The session lock survives the end of this transaction and every page read.
        tx.rollback().await.map_err(Error::from)?;
        Ok(Self {
            connection,
            codec,
            stream,
            manifest_id: manifest.manifest_id(),
        })
    }

    /// Close the dedicated session and release ownership.
    pub async fn close(self) -> Result<(), Error> {
        self.connection.close().await?;
        Ok(())
    }
}

async fn prepare_open<C: Serialize, D: Serialize, L: Serialize, B: Serialize, K: Serialize>(
    connection: &mut PgConnection,
    codec: Codec,
    manifest: &Manifest<C, D, L, B, K>,
) -> Result<Vec<u8>, Error> {
    let mut encoded = vec![0; codec.limits().manifest_bytes()];
    let len = codec
        .encode_manifest(manifest, &mut encoded)
        .map_err(StoreError::from)?;
    encoded.truncate(len);
    let versions: Vec<i32> = sqlx::query_scalar("SELECT version FROM journal_schema")
        .fetch_all(connection)
        .await?;
    if versions != [3] {
        return Err(Error::SchemaVersion);
    }
    Ok(encoded)
}

async fn lock_stream(connection: &mut PgConnection, stream: StreamId, encoded: &[u8]) -> Result<(), Error> {
    let row = sqlx::query("SELECT writer_key, manifest FROM journal_stream WHERE stream_id = $1")
        .bind(stream.bytes().as_slice())
        .fetch_one(&mut *connection)
        .await?;
    let stored: Vec<u8> = row.try_get("manifest")?;
    if stored != encoded {
        return Err(StoreError::WrongStream.into());
    }
    let acquired: bool =
        sqlx::query_scalar("SELECT pg_try_advisory_lock('journal_stream'::regclass::oid::int, $1)")
            .bind(row.try_get::<i32, _>("writer_key")?)
            .fetch_one(&mut *connection)
            .await?;
    if !acquired {
        return Err(Error::WriterBusy);
    }
    Ok(())
}

// The journal's SELECT policies use the same transaction-local marker as writes.
const JOURNAL_ACCESS: &str = "SET LOCAL journal.writer = 'on'";

async fn begin_read(connection: &mut PgConnection) -> Result<Transaction<'_, Postgres>, Error> {
    let mut tx = connection
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED, READ ONLY")
        .await?;
    sqlx::query(JOURNAL_ACCESS).execute(&mut *tx).await?;
    Ok(tx)
}

// A fresh transaction for each operation. Explicit READ COMMITTED is needed for the inbox's
// insert-then-select protocol even when the caller supplied a different session default.
async fn configure(connection: &mut PgConnection) -> Result<(), Error> {
    for statement in [
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
        "SET LOCAL synchronous_commit = on",
        JOURNAL_ACCESS,
        "SET LOCAL inbox.consumer = 'on'",
    ] {
        sqlx::query(statement).execute(&mut *connection).await?;
    }
    Ok(())
}

fn position(value: i64) -> Result<RecordSeq, Error> {
    u64::try_from(value)
        .ok()
        .and_then(|value| RecordSeq::new(value).ok())
        .ok_or(Error::Corrupt)
}
fn sql_position(value: RecordSeq) -> Result<i64, Error> {
    i64::try_from(value.get()).map_err(|_| Error::Corrupt)
}

impl Journal for PostgresJournal {
    async fn manifest(&mut self, out: &mut [u8]) -> Result<usize, StoreError> {
        let len = self.manifest.len();
        out.get_mut(..len)
            .ok_or(StoreError::BufferTooSmall { required: len })?
            .copy_from_slice(&self.manifest);
        Ok(len)
    }

    /// Only the held source and key together name a delivery. A local input under another
    /// source can carry the same key without consuming the receipt.
    async fn append<I: Serialize + Sync, O: Serialize + Sync>(
        &mut self,
        append: Append<'_, I, O>,
    ) -> Result<Appended, StoreError> {
        let end = append.validate(self.session.stream, self.session.manifest_id)?;
        // Shared, not taken, so that a dropped call keeps it for the retry.
        let held = self.held.clone();
        let mut receipt = None;
        for (index, turn) in append.turns.iter().enumerate() {
            let Some(key) = turn.input().source_key() else {
                continue;
            };
            let held = held
                .as_ref()
                .filter(|held| held.key == key)
                .ok_or(StoreError::InvalidBatch)?;
            if turn.input().source().get() == held.source_tag {
                if receipt.is_some() {
                    return Err(StoreError::InvalidBatch);
                }
                receipt = Some(held.receipt(index));
            }
        }
        self.append_validated(append, end, receipt.as_slice())
            .await
            .map_err(Into::into)
    }

    async fn read(
        &mut self,
        after: RecordSeq,
        bytes: &mut [u8],
        frames: &mut [Frame],
    ) -> Result<Page, StoreError> {
        self.session.read(after, bytes, frames).await
    }
}
