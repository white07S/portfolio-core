//! Delivery obligations: stored with their turns, projected into the outbox or settled here.

use std::fmt;

use contracts::{Envelope, Event, EventId, Source, Subject};
use journal::{
    Append, Codec, Deliveries, Destination, Obligation, Progress, Record, RecordSeq, StoreError, StreamId,
    Turn,
};
use serde_json::Value;
use sqlx::{Connection, PgConnection, Row};

use crate::{Error, PostgresJournal, configure, position, sql_position};

type EventOf = dyn Fn(&Record<Value>) -> Option<(Subject, Event)> + Send + Sync;

/// The one destination whose records are published through the outbox.
pub struct Publication {
    destination: Destination,
    source: Source,
    event: Box<EventOf>,
}

impl Publication {
    /// `event` gives the subject and event of a record owed to `destination`, an input or an
    /// output. It must depend on the record alone. Decode the payload with your strict schema;
    /// `None` refuses the whole append with `InvalidObligations`.
    pub fn new(
        destination: Destination,
        source: Source,
        event: impl Fn(&Record<Value>) -> Option<(Subject, Event)> + Send + Sync + 'static,
    ) -> Self {
        Self {
            destination,
            source,
            event: Box::new(event),
        }
    }

    pub(crate) fn destination(&self) -> Destination {
        self.destination
    }

    fn envelope(&self, record: &Record<Value>) -> Result<Envelope, Error> {
        let (subject, event) = (self.event)(record).ok_or(StoreError::InvalidObligations)?;
        Ok(Envelope {
            id: event_id(record.stream_id(), record.seq())?,
            occurred_at_ms: record.now().unix_nanos().div_euclid(1_000_000),
            source: self.source.clone(),
            subject,
            event,
        })
    }
}

impl fmt::Debug for Publication {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Publication")
            .field("destination", &self.destination)
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

/// The id of the event published for a record: the stream as 32 hexadecimal characters, `-`, and
/// the record's position. Receivers deduplicate by it.
pub fn event_id(stream: StreamId, seq: RecordSeq) -> Result<EventId, Error> {
    let stream = u128::from_be_bytes(stream.bytes());
    EventId::new(format!("{stream:032x}-{}", seq.get())).map_err(|_| Error::Corrupt)
}

/// Store the batch's obligations, and the outbox rows of the published ones, on the append's
/// transaction. `documents` are the encoded turns, in order.
pub(crate) async fn record_obligations<I, O>(
    codec: Codec,
    stream: StreamId,
    publication: Option<&Publication>,
    connection: &mut PgConnection,
    append: &Append<'_, I, O>,
    documents: &[Vec<u8>],
) -> Result<(), Error> {
    let mut owed = append.obligations.iter().peekable();
    for (turn, document) in append.turns.iter().zip(documents) {
        let mut decoded: Option<Turn<Value, Value>> = None;
        while let Some(obligation) = owed.next_if(|owed| owed.seq <= turn.footer().end) {
            let publication =
                publication.filter(|publication| publication.destination == obligation.destination);
            sqlx::query(
                "INSERT INTO journal_obligation (stream_id, seq, destination, projected) \
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(stream.bytes().as_slice())
            .bind(sql_position(obligation.seq)?)
            .bind(i32::from(obligation.destination.0))
            .bind(publication.is_some())
            .execute(&mut *connection)
            .await?;
            let Some(publication) = publication else {
                continue;
            };
            let turn = match &mut decoded {
                Some(turn) => turn,
                empty => empty.insert(codec.decode_turn(document).map_err(StoreError::from)?),
            };
            let record = std::iter::once(turn.input())
                .chain(turn.outputs())
                .find(|record| record.seq() == obligation.seq)
                .ok_or(StoreError::InvalidObligations)?;
            outbox::insert(connection, &publication.envelope(record)?).await?;
        }
    }
    Ok(())
}

/// Whether exactly these obligations are stored for the records after `after` up to `end`.
pub(crate) async fn same_obligations(
    connection: &mut PgConnection,
    stream: StreamId,
    after: RecordSeq,
    end: RecordSeq,
    obligations: &[Obligation],
) -> Result<bool, Error> {
    let stored = sqlx::query(
        "SELECT seq, destination FROM journal_obligation \
         WHERE stream_id = $1 AND seq > $2 AND seq <= $3 ORDER BY seq, destination",
    )
    .bind(stream.bytes().as_slice())
    .bind(sql_position(after)?)
    .bind(sql_position(end)?)
    .fetch_all(connection)
    .await?;
    if stored.len() != obligations.len() {
        return Ok(false);
    }
    for (row, owed) in stored.iter().zip(obligations) {
        if position(row.try_get("seq")?)? != owed.seq
            || row.try_get::<i32, _>("destination")? != i32::from(owed.destination.0)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

impl PostgresJournal {
    async fn read_pending(
        &mut self,
        destination: Destination,
        after: RecordSeq,
        out: &mut [RecordSeq],
    ) -> Result<usize, Error> {
        let limit = i64::try_from(out.len()).unwrap_or(i64::MAX);
        let mut tx = self.session.connection.begin().await?;
        configure(&mut tx).await?;
        let rows: Vec<i64> = sqlx::query_scalar(
            "SELECT seq FROM journal_obligation WHERE stream_id = $1 AND destination = $2 AND seq > $3 \
             AND NOT projected AND NOT acknowledged AND suppressed_by IS NULL ORDER BY seq LIMIT $4",
        )
        .bind(self.session.stream.bytes().as_slice())
        .bind(i32::from(destination.0))
        .bind(sql_position(after)?)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        tx.rollback().await?;
        let mut count = 0_usize;
        for (seq, slot) in rows.into_iter().zip(out) {
            *slot = position(seq)?;
            count = count.saturating_add(1);
        }
        Ok(count)
    }

    async fn record_progress(&mut self, obligation: Obligation, progress: Progress) -> Result<(), Error> {
        let suppressed_by = match progress {
            Progress::Acknowledged => None,
            Progress::Suppressed { by } => Some(sql_position(by.seq())?),
        };
        let stream = self.session.stream.bytes();
        let seq = sql_position(obligation.seq)?;
        let destination = i32::from(obligation.destination.0);
        let mut tx = self.session.connection.begin().await?;
        let result = async {
            configure(&mut tx).await?;
            let stored: Option<(bool, Option<i64>)> = sqlx::query_as(
                "SELECT acknowledged, suppressed_by FROM journal_obligation WHERE stream_id = $1 \
                 AND seq = $2 AND destination = $3 AND NOT projected FOR UPDATE",
            )
            .bind(stream.as_slice())
            .bind(seq)
            .bind(destination)
            .fetch_optional(&mut *tx)
            .await?;
            let Some(stored) = stored else {
                return Err(StoreError::UnknownObligation.into());
            };
            if let Some(by) = suppressed_by {
                let committed: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM journal_turn WHERE stream_id = $1 AND first_seq = $2)",
                )
                .bind(stream.as_slice())
                .bind(by)
                .fetch_one(&mut *tx)
                .await?;
                if !committed || by <= seq {
                    return Err(StoreError::InvalidSuppression.into());
                }
            }
            let wanted = (suppressed_by.is_none(), suppressed_by);
            if stored == wanted {
                return Ok(false);
            }
            if stored != (false, None) {
                return Err(StoreError::ProgressConflict.into());
            }
            sqlx::query(
                "UPDATE journal_obligation SET acknowledged = $4, suppressed_by = $5 \
                 WHERE stream_id = $1 AND seq = $2 AND destination = $3",
            )
            .bind(stream.as_slice())
            .bind(seq)
            .bind(destination)
            .bind(wanted.0)
            .bind(wanted.1)
            .execute(&mut *tx)
            .await?;
            Ok::<_, Error>(true)
        }
        .await;
        match result {
            Ok(true) => tx.commit().await.map_err(|_| StoreError::UnknownOutcome.into()),
            Ok(false) => Ok(tx.rollback().await?),
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }
}

/// Progress of the obligations that are not published through the outbox. A published obligation
/// is the relay's alone: it is never pending here, and settling it is `UnknownObligation`.
impl Deliveries for PostgresJournal {
    async fn pending(
        &mut self,
        destination: Destination,
        after: RecordSeq,
        out: &mut [RecordSeq],
    ) -> Result<usize, StoreError> {
        self.read_pending(destination, after, out)
            .await
            .map_err(Into::into)
    }

    async fn settle(&mut self, obligation: Obligation, progress: Progress) -> Result<(), StoreError> {
        self.record_progress(obligation, progress)
            .await
            .map_err(Into::into)
    }
}
