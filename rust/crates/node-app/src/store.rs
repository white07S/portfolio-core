//! Exclusive journal writer and the destinations stored with each turn.

mod publication;

use std::time::Duration;

use journal::{Codec, Destination, RecordSeq, StoreError};
use journal_postgres::{Error as OpenError, PostgresJournal, Publication};
use node::{Code, CommandData, DurableTurn, Fact, Input, LifecycleInput, OutputData, Query, SourceTag};
use node_runtime::Release;
use sqlx::{Connection, PgConnection};
use tokio::sync::watch;

use crate::{Config, notices::NOTICES, opening, runner::Error};

pub(crate) const COMMANDS: Destination = Destination(1);
const DATA: Destination = Destination(3);

/// The writer's session, which the journal then keeps.
pub(crate) async fn connect(config: &Config) -> Result<PgConnection, Error> {
    let url = config.writer_url()?;
    // Neither URL parsing errors nor database diagnostics are safe to forward.
    let writer = tokio::time::timeout(Duration::from_secs(30), PgConnection::connect(url.trim()))
        .await
        .map_err(|_| Error::ConnectTimeout)?
        .map_err(|_| Error::Connect)?;
    Ok(writer)
}

pub(crate) async fn open(
    writer: PgConnection,
    config: &Config,
    codec: Codec,
) -> Result<PostgresJournal, Error> {
    match &config.publication {
        None => PostgresJournal::open(writer, codec, &config.manifest).await,
        Some((source, subject)) => {
            let subject = subject.clone();
            let publication = Publication::new(DATA, source.clone(), move |record| {
                Some((subject.clone(), publication::event(record)?))
            });
            PostgresJournal::open_publishing(writer, codec, &config.manifest, publication).await
        }
    }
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

pub(crate) struct Committed {
    pub(crate) wake: watch::Sender<RecordSeq>,
    pub(crate) status: watch::Sender<crate::Status>,
    pub(crate) publish_data: bool,
    /// The source of the last committed gap turn.
    pub(crate) gaps: watch::Sender<Option<SourceTag>>,
    /// The venue questions of released turns that the driver has still to take.
    pub(crate) queries: Vec<Query>,
    /// What the released turn of an adoption did, for the driver to take.
    pub(crate) adoption: Option<Result<(), Code>>,
}

impl Release<CommandData> for Committed {
    fn destination(&self, output: &OutputData<CommandData>) -> Option<Destination> {
        if matches!(output, OutputData::Notice(_)) {
            return Some(NOTICES);
        }
        (self.publish_data && publication::selected(output).is_some()).then_some(DATA)
    }

    fn release(&mut self, turn: &DurableTurn<CommandData>) {
        if let Input::Lifecycle(LifecycleInput::IngressGap { source }) = turn.input().payload().0 {
            self.gaps.send_replace(Some(source));
        }
        for record in turn.outputs() {
            if let OutputData::Fact(Fact::VenueQuery(query)) = record.payload() {
                self.queries.push(*query);
            }
        }
        if let Some(outcome) = opening::outcome(turn) {
            self.adoption = Some(outcome);
        }
        self.status.send_modify(|status| status.committed(turn));
        self.wake.send_replace(turn.footer().end);
    }
}
