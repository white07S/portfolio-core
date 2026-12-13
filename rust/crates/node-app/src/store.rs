//! Exclusive ordinary writer and the destinations stored with each turn.

use std::time::Duration;

use journal::{Codec, Destination, RecordSeq, StoreError};
use journal_postgres::{Error as OpenError, PostgresJournal};
use node::{CommandData, DurableTurn, OutputData};
use node_runtime::Release;
use sqlx::{Connection, PgConnection};
use tokio::sync::watch;

use crate::{Config, notices::NOTICES, runner::Error};

pub(crate) const COMMANDS: Destination = Destination(1);

pub(crate) async fn open(config: &Config, codec: Codec) -> Result<PostgresJournal, Error> {
    let url = config.writer_url()?;
    // Neither URL parsing errors nor database diagnostics are safe to forward.
    let writer = tokio::time::timeout(Duration::from_secs(30), PgConnection::connect(url.trim()))
        .await
        .map_err(|_| Error::ConnectTimeout)?
        .map_err(|_| Error::Connect)?;
    PostgresJournal::open(writer, codec, &config.manifest)
        .await
        .map_err(|error| match error {
            OpenError::WriterBusy => Error::WriterBusy,
            OpenError::Store(StoreError::WrongStream) => Error::ManifestMismatch,
            OpenError::UnsafeDurability => Error::UnsafeDurability,
            OpenError::SchemaVersion => Error::SchemaVersion,
            OpenError::Store(_)
            | OpenError::Database(_)
            | OpenError::Corrupt
            | OpenError::PublicationChanged
            | OpenError::Outbox(_) => Error::Store(error.into()),
        })
}

pub(crate) struct Committed(
    pub(crate) watch::Sender<RecordSeq>,
    pub(crate) watch::Sender<crate::Status>,
);

impl Release<CommandData> for Committed {
    fn destination(&self, output: &OutputData<CommandData>) -> Option<Destination> {
        matches!(output, OutputData::Notice(_)).then_some(NOTICES)
    }

    fn release(&mut self, turn: &DurableTurn<CommandData>) {
        self.1.send_modify(|status| status.committed(turn));
        self.0.send_replace(turn.footer().end);
    }
}
