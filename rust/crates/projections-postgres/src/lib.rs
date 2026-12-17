#![doc = include_str!("../README.md")]

mod audit;
mod rows;

pub use audit::{
    AUDIT_MIGRATION, AuditFinding, AuditKind, AuditMonitor, AuditProjector, AuditSettings, MonitorStartError,
    Verification, verify_audit_log,
};

use journal::{Codec, RecordSeq, StreamId};
use node::{InputData, OutputData};
use rows::Change;
use serde::Deserialize;
use sqlx::{Connection, PgConnection, Row};
use std::num::{NonZeroU32, NonZeroUsize};

/// Apply atomically after the journal migrations, in the same schema.
pub const MIGRATION: &str = include_str!("../migrations/0001_projections.sql");

/// Adds the fee table. Apply atomically after [`MIGRATION`]. It clears the cursors, so the
/// projector applies the journal again and fills the table with the fees already recorded.
pub const FEE_MIGRATION: &str = include_str!("../migrations/0002_fees.sql");

/// Adds strategy decisions and clears current projection cursors for backfill.
/// Apply atomically after [`AUDIT_MIGRATION`].
pub const STRATEGY_RECORD_MIGRATION: &str = include_str!("../migrations/0004_strategy_record.sql");

/// The schema version this crate reads and writes.
const SCHEMA_VERSION: i32 = 4;

const TABLES: [&str; 7] = [
    "projection_position",
    "projection_order",
    "projection_execution",
    "projection_hold",
    "projection_fee",
    "projection_strategy_record",
    "projection_cursor",
];

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error("unsupported projection schema; expected version {SCHEMA_VERSION}")]
    SchemaVersion,
    #[error("the stream is not in the journal")]
    UnknownStream,
    #[error("stored journal framing or metadata is inconsistent")]
    Corrupt,
    #[error("a journal record is not one this version understands: {0}")]
    Unrecognised(#[from] journal::CodecError),
    #[error("a position does not fit the database")]
    Position,
    #[error("statement_timeout_ms must not exceed 2147483647")]
    Timeout,
    #[error("audit.max_lag is required when the audit log is enabled")]
    MaxLag,
    #[error("the audit chain is broken at position {position}; the log is not written")]
    BrokenChain { position: u64 },
    #[error("a record cannot be written as JSON: {0}")]
    Encode(#[from] serde_json::Error),
    #[error("the audit chain head cannot be exported: {0}")]
    Export(std::io::Error),
}

/// What a projector needs besides its connection. Unknown keys are refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Whether the composition runs the projector. Off unless set; `Projector` itself does not read it.
    #[serde(default)]
    pub enabled: bool,
    /// The most journal records applied in one transaction. A turn is applied whole, so a turn
    /// with more records than this is applied alone. Defaults to 500.
    #[serde(default = "default_batch")]
    pub batch: NonZeroUsize,
    /// Bounds every statement, in milliseconds. At least one, because PostgreSQL reads zero as no
    /// bound; `open` refuses more than `i32::MAX`, the most PostgreSQL accepts.
    pub statement_timeout_ms: NonZeroU32,
    /// The audit log.
    #[serde(default)]
    pub audit: AuditSettings,
}

fn default_batch() -> NonZeroUsize {
    NonZeroUsize::new(500).unwrap_or(NonZeroUsize::MIN)
}

/// Applies the committed turns of one stream to the read-side tables, in order. It only reads
/// the journal's tables and never takes the journal's writer lock, so it runs beside the node.
/// Nothing reads these tables to decide anything.
#[derive(Debug)]
pub struct Projector {
    connection: PgConnection,
    codec: Codec,
    stream: StreamId,
    settings: Settings,
}

impl Projector {
    /// Checks the schema version and that the stream exists. Use a connection on its own
    /// session with the projector's role.
    pub async fn open(
        mut connection: PgConnection,
        codec: Codec,
        stream: StreamId,
        settings: Settings,
    ) -> Result<Self, Error> {
        let mut tx = begin(&mut connection, settings.statement_timeout_ms).await?;
        let checked = check_schema_and_stream(&mut tx, stream).await;
        tx.rollback().await?;
        checked?;
        Ok(Self {
            connection,
            codec,
            stream,
            settings,
        })
    }

    /// Applies whole turns up to `batch` records in one transaction with the cursor. Returns how many; zero
    /// means caught up. A turn it cannot read stops it with an error and changes nothing.
    pub async fn step(&mut self) -> Result<usize, Error> {
        let mut tx = begin(&mut self.connection, self.settings.statement_timeout_ms).await?;
        let result = apply_batch(self.codec, self.stream, self.settings.batch, &mut tx).await;
        match result {
            Ok(count) => {
                tx.commit().await?;
                Ok(count)
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    /// Steps until caught up with what is committed now. Returns the turns applied.
    pub async fn catch_up(&mut self) -> Result<usize, Error> {
        let mut total = 0_usize;
        loop {
            let applied = self.step().await?;
            if applied == 0 {
                return Ok(total);
            }
            total = total.saturating_add(applied);
        }
    }

    /// Empties every table of this stream and applies the journal again from the start.
    pub async fn rebuild(&mut self) -> Result<usize, Error> {
        let stream = self.stream;
        let mut tx = begin(&mut self.connection, self.settings.statement_timeout_ms).await?;
        for table in TABLES {
            sqlx::query(&format!("DELETE FROM {table} WHERE stream_id = $1"))
                .bind(stream.bytes().as_slice())
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        self.catch_up().await
    }

    /// How many journal positions are committed beyond what is applied. The lag metric.
    pub async fn lag(&mut self) -> Result<u64, Error> {
        let stream = self.stream;
        let mut tx = begin(&mut self.connection, self.settings.statement_timeout_ms).await?;
        let result = async {
            let end = committed_end(&mut tx, stream).await?;
            let applied = applied_end(&mut tx, stream).await?;
            Ok(end.get().saturating_sub(applied.get()))
        }
        .await;
        tx.rollback().await?;
        result
    }
}

async fn begin(
    connection: &mut PgConnection,
    statement_timeout_ms: NonZeroU32,
) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, Error> {
    let millis = statement_timeout_ms.get();
    if i32::try_from(millis).is_err() {
        return Err(Error::Timeout);
    }
    let mut tx = connection.begin().await?;
    // One snapshot, so a batch never reads a turn beyond the committed end it saw.
    for statement in [
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ".to_owned(),
        format!("SET LOCAL statement_timeout = {millis}"),
        "SET LOCAL journal.writer = 'on'".to_owned(),
    ] {
        sqlx::query(&statement).execute(&mut *tx).await?;
    }
    Ok(tx)
}

async fn check_schema_and_stream(tx: &mut sqlx::PgConnection, stream: StreamId) -> Result<(), Error> {
    let versions: Vec<i32> = sqlx::query_scalar("SELECT version FROM projection_schema")
        .fetch_all(&mut *tx)
        .await?;
    if versions != [SCHEMA_VERSION] {
        return Err(Error::SchemaVersion);
    }
    committed_end(tx, stream).await.map(drop)
}

type StoredTurn = journal::Turn<InputData, OutputData<serde_json::Value>>;

/// The whole turns committed after `after`, in order, up to `batch` records; a first turn with
/// more records than that is returned alone.
async fn read_turns(
    tx: &mut sqlx::PgConnection,
    codec: Codec,
    stream: StreamId,
    after: RecordSeq,
    batch: NonZeroUsize,
) -> Result<Vec<StoredTurn>, Error> {
    let end = committed_end(tx, stream).await?;
    let mut cursor = after;
    // A turn holds at least one record, so no more than `batch` turns can fit.
    let limit = i64::try_from(batch.get()).map_err(|_| Error::Position)?;
    let mut records = 0_u64;
    let documents = sqlx::query(
        "SELECT first_seq, end_seq, document FROM journal_turn WHERE stream_id = $1 AND first_seq > $2 \
         AND end_seq <= $3 ORDER BY first_seq LIMIT $4",
    )
    .bind(stream.bytes().as_slice())
    .bind(to_sql(cursor)?)
    .bind(to_sql(end)?)
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    let mut turns = Vec::new();
    for row in documents {
        let first = from_sql(row.try_get("first_seq")?)?;
        let last = from_sql(row.try_get("end_seq")?)?;
        let document: Vec<u8> = row.try_get("document")?;
        // `end_seq` is the position after the turn's last record.
        let size = last.get().saturating_sub(first.get());
        if !turns.is_empty() && records.saturating_add(size) > batch.get() as u64 {
            break;
        }
        let turn: StoredTurn = codec.decode_turn(&document)?;
        if Ok(first) != cursor.next()
            || turn.input().seq() != first
            || turn.footer().end != last
            || turn.input().stream_id() != stream
        {
            return Err(Error::Corrupt);
        }
        cursor = last;
        records = records.saturating_add(size);
        turns.push(turn);
    }
    Ok(turns)
}

async fn apply_batch(
    codec: Codec,
    stream: StreamId,
    batch: NonZeroUsize,
    tx: &mut sqlx::PgConnection,
) -> Result<usize, Error> {
    let after = applied_end(tx, stream).await?;
    let turns = read_turns(tx, codec, stream, after, batch).await?;
    for turn in &turns {
        for change in rows::changes(turn) {
            write(stream, tx, &change).await?;
        }
    }
    if let Some(last) = turns.last() {
        sqlx::query(
            "INSERT INTO projection_cursor (stream_id, applied_end) VALUES ($1, $2) ON CONFLICT \
             (stream_id) DO UPDATE SET applied_end = excluded.applied_end",
        )
        .bind(stream.bytes().as_slice())
        .bind(to_sql(last.footer().end)?)
        .execute(&mut *tx)
        .await?;
    }
    Ok(turns.len())
}

// Each statement keeps the row of the highest position, so a repeated record changes nothing.
async fn write(stream: StreamId, tx: &mut sqlx::PgConnection, change: &Change) -> Result<(), Error> {
    let stream = stream.bytes();
    match change {
        Change::Position {
            venue,
            account,
            instrument,
            quantity,
            seq,
        } => {
            sqlx::query(
                "INSERT INTO projection_position (stream_id, venue, account, instrument, quantity, seq) \
                 VALUES ($1, $2, $3, $4, $5::numeric, $6) ON CONFLICT (stream_id, venue, account, \
                 instrument) DO UPDATE SET quantity = excluded.quantity, seq = excluded.seq WHERE \
                 projection_position.seq < excluded.seq",
            )
            .bind(stream.as_slice())
            .bind(venue)
            .bind(account)
            .bind(instrument)
            .bind(quantity)
            .bind(seq_sql(*seq)?)
            .execute(&mut *tx)
            .await?;
        }
        Change::Order {
            client_order_id,
            status,
            filled,
            seq,
        } => {
            sqlx::query(
                "INSERT INTO projection_order (stream_id, client_order_id, status, filled, seq) VALUES \
                 ($1, $2, $3, $4::numeric, $5) ON CONFLICT (stream_id, client_order_id) DO UPDATE SET \
                 status = excluded.status, filled = excluded.filled, seq = excluded.seq WHERE \
                 projection_order.seq < excluded.seq",
            )
            .bind(stream.as_slice())
            .bind(client_order_id)
            .bind(status)
            .bind(filled)
            .bind(seq_sql(*seq)?)
            .execute(&mut *tx)
            .await?;
        }
        Change::Execution {
            venue,
            account,
            execution_id,
            instrument,
            client_order_id,
            side,
            quantity,
            price,
            executed_at_ns,
            seq,
        } => {
            sqlx::query(
                "INSERT INTO projection_execution (stream_id, venue, account, execution_id, instrument, \
                 client_order_id, side, quantity, price, executed_at_ns, seq) VALUES ($1, $2, $3, $4, \
                 $5, $6, $7, $8::numeric, $9::numeric, $10, $11) ON CONFLICT DO NOTHING",
            )
            .bind(stream.as_slice())
            .bind(venue)
            .bind(account)
            .bind(execution_id)
            .bind(instrument)
            .bind(client_order_id)
            .bind(side)
            .bind(quantity)
            .bind(price)
            .bind(executed_at_ns)
            .bind(seq_sql(*seq)?)
            .execute(&mut *tx)
            .await?;
        }
        Change::Fee {
            venue,
            account,
            fee_id,
            execution_id,
            currency,
            amount,
            status,
            deadline_ns,
            evidence,
            seq,
        } => {
            sqlx::query(
                "INSERT INTO projection_fee (stream_id, venue, account, fee_id, execution_id, currency, \
                 amount, status, deadline_ns, evidence, seq) VALUES ($1, $2, $3, $4, $5, $6, \
                 $7::numeric, $8, $9, $10, $11) ON CONFLICT (stream_id, venue, account, fee_id) DO \
                 UPDATE SET execution_id = excluded.execution_id, currency = excluded.currency, amount = \
                 excluded.amount, status = excluded.status, deadline_ns = excluded.deadline_ns, evidence \
                 = excluded.evidence, seq = excluded.seq WHERE projection_fee.seq < excluded.seq",
            )
            .bind(stream.as_slice())
            .bind(venue)
            .bind(account)
            .bind(fee_id)
            .bind(execution_id)
            .bind(currency)
            .bind(amount)
            .bind(status)
            .bind(deadline_ns)
            .bind(evidence)
            .bind(seq_sql(*seq)?)
            .execute(&mut *tx)
            .await?;
        }
        Change::StrategyRecord {
            seq,
            at_ns,
            strategy_tag,
            code,
            client_order_id,
            instrument,
            values: [first, second, third, fourth],
        } => {
            sqlx::query(
                "INSERT INTO projection_strategy_record (stream_id, seq, at_ns, strategy_tag, code, \
                 client_order_id, instrument, value_1, value_2, value_3, value_4) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) ON CONFLICT DO NOTHING",
            )
            .bind(stream.as_slice())
            .bind(seq_sql(*seq)?)
            .bind(at_ns)
            .bind(i32::from(*strategy_tag))
            .bind(i32::from(*code))
            .bind(client_order_id)
            .bind(instrument)
            .bind(first)
            .bind(second)
            .bind(third)
            .bind(fourth)
            .execute(&mut *tx)
            .await?;
        }
        Change::Hold {
            source,
            scope,
            placed,
            reason,
            restriction,
            state,
            seq,
        } => {
            sqlx::query(
                "INSERT INTO projection_hold (stream_id, source, scope, placed, reason, restriction, \
                 state, seq) VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT (stream_id, source, \
                 scope, reason) DO UPDATE SET placed = excluded.placed, restriction = \
                 excluded.restriction, state = excluded.state, seq = excluded.seq WHERE \
                 projection_hold.seq < excluded.seq",
            )
            .bind(stream.as_slice())
            .bind(source)
            .bind(scope)
            .bind(placed)
            .bind(reason)
            .bind(restriction)
            .bind(state)
            .bind(seq_sql(*seq)?)
            .execute(&mut *tx)
            .await?;
        }
    }
    Ok(())
}

async fn committed_end(tx: &mut sqlx::PgConnection, stream: StreamId) -> Result<RecordSeq, Error> {
    let end: Option<i64> =
        sqlx::query_scalar("SELECT committed_end FROM journal_stream WHERE stream_id = $1")
            .bind(stream.bytes().as_slice())
            .fetch_optional(&mut *tx)
            .await?;
    from_sql(end.ok_or(Error::UnknownStream)?)
}

async fn applied_end(tx: &mut sqlx::PgConnection, stream: StreamId) -> Result<RecordSeq, Error> {
    let end: Option<i64> =
        sqlx::query_scalar("SELECT applied_end FROM projection_cursor WHERE stream_id = $1")
            .bind(stream.bytes().as_slice())
            .fetch_optional(&mut *tx)
            .await?;
    from_sql(end.unwrap_or(0))
}

fn from_sql(value: i64) -> Result<RecordSeq, Error> {
    u64::try_from(value)
        .ok()
        .and_then(|value| RecordSeq::new(value).ok())
        .ok_or(Error::Corrupt)
}
fn to_sql(value: RecordSeq) -> Result<i64, Error> {
    i64::try_from(value.get()).map_err(|_| Error::Position)
}
fn seq_sql(value: u64) -> Result<i64, Error> {
    i64::try_from(value).map_err(|_| Error::Position)
}

#[cfg(test)]
mod tests {
    use super::Settings;

    // The committed schema is what the README's configuration reference is checked against.
    #[test]
    fn the_committed_schema_is_the_schema_of_the_settings() {
        let generated = serde_json::to_string_pretty(&schemars::schema_for!(Settings)).unwrap() + "\n";
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/config-schema.json");
        if std::env::var_os("UPDATE_CONFIG_SCHEMA").is_some() {
            std::fs::write(path, &generated).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            generated,
            "run this test with UPDATE_CONFIG_SCHEMA=1, then update the README"
        );
    }

    #[test]
    fn zero_and_unknown_settings_are_refused() {
        let parse = |json: &str| serde_json::from_str::<Settings>(json);
        assert!(parse(r#"{"batch": 5, "statement_timeout_ms": 1000}"#).is_ok());
        assert!(parse(r#"{"batch": 5, "statement_timeout_ms": 0}"#).is_err());
        assert!(parse(r#"{"batch": 0, "statement_timeout_ms": 1}"#).is_err());
        assert!(parse(r#"{"batch": 5, "statement_timeout_ms": 1, "other": 1}"#).is_err());
    }

    #[test]
    fn enabled_defaults_to_false_and_batch_to_500() {
        let settings = serde_json::from_str::<Settings>(r#"{"statement_timeout_ms": 1000}"#).unwrap();
        assert!(!settings.enabled);
        assert_eq!(settings.batch.get(), 500);
    }
}
