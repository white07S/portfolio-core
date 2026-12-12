//! Offline access to the stream identified by a validated configuration.

use std::fmt;

use journal::{Codec, Frame, RecordSeq, StoreError};
use journal_postgres::{Error, OpenReaderError, PostgresReader};
use node::{CommandData, DurableTurn, RestoreError, decode_turn};
use sqlx::PgConnection;

use super::Config;

// Bound the number of decoded turns as well as the encoded bytes in a page.
const PAGE_TURNS: usize = 8;

/// Why an offline journal operation failed.
#[derive(Debug, thiserror::Error)]
pub enum ReaderError {
    /// The configured stream does not exist.
    #[error("no such stream")]
    NoSuchStream,
    /// Another reader or writer holds the stream's lock.
    #[error("another reader or writer owns the stream")]
    WriterBusy,
    /// The stream's stored manifest differs from the configuration's manifest.
    #[error("the stored manifest differs from the configuration")]
    ManifestMismatch,
    /// A committed turn could not be decoded.
    #[error("cannot decode a committed turn")]
    Decode(#[from] RestoreError),
    /// Any other journal or connection failure.
    #[error("cannot access the journal")]
    Store(#[source] StoreError),
}

impl From<StoreError> for ReaderError {
    fn from(error: StoreError) -> Self {
        // The store checks the journal framing before the node checks its payload.
        if let StoreError::Codec(source) = error {
            Self::Decode(source.into())
        } else {
            Self::Store(error)
        }
    }
}

/// Exclusive read-only session over a stopped node's committed turns.
pub struct JournalReader {
    reader: PostgresReader,
    codec: Codec,
    after: Option<RecordSeq>,
    bytes: Vec<u8>,
    scratch: Vec<u8>,
}

impl fmt::Debug for JournalReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JournalReader")
            .field("after", &self.after)
            .finish_non_exhaustive()
    }
}

impl Config {
    /// Open an existing stream on a dedicated PostgreSQL session. This works for
    /// every validated profile and does not resolve any credentials.
    pub async fn open_reader(&self, connection: PgConnection) -> Result<JournalReader, ReaderError> {
        let codec = Codec::new(self.limits);
        let reader = PostgresReader::open(connection, codec, &self.manifest)
            .await
            .map_err(|error| match error {
                OpenReaderError::NoSuchStream => ReaderError::NoSuchStream,
                OpenReaderError::Journal(Error::WriterBusy) => ReaderError::WriterBusy,
                OpenReaderError::Journal(Error::Store(StoreError::WrongStream)) => {
                    ReaderError::ManifestMismatch
                }
                OpenReaderError::Journal(error) => ReaderError::Store(error.into()),
            })?;
        Ok(JournalReader {
            reader,
            codec,
            after: Some(RecordSeq::BEFORE_FIRST),
            bytes: vec![0; self.limits.turn_bytes()],
            scratch: Vec::new(),
        })
    }
}

impl JournalReader {
    /// Read the next whole page from the first turn onward, or `None` at the
    /// committed end. A failed page never advances the cursor.
    pub async fn next_page(&mut self) -> Result<Option<Vec<DurableTurn<CommandData>>>, ReaderError> {
        let Some(mut after) = self.after else {
            return Ok(None);
        };
        let mut frames = [Frame::default(); PAGE_TURNS];
        let page = self.reader.read(after, &mut self.bytes, &mut frames).await?;
        let mut turns = Vec::with_capacity(page.turns);
        let mut rest = self.bytes.as_slice();
        for frame in frames.iter().take(page.turns) {
            let (document, tail) = rest.split_at_checked(frame.len).ok_or(StoreError::Corrupt)?;
            self.scratch.resize(frame.len, 0);
            turns.push(decode_turn(self.codec, document, &mut self.scratch)?);
            rest = tail;
            after = frame.end;
        }
        self.after = (after != page.committed_end).then_some(after);
        Ok((!turns.is_empty()).then_some(turns))
    }

    /// Release the writer lock by closing the session. Dropping the reader also closes it.
    pub async fn close(self) -> Result<(), ReaderError> {
        self.reader
            .close()
            .await
            .map_err(|error| ReaderError::Store(error.into()))
    }
}
