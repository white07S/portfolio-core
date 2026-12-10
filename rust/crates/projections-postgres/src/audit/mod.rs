//! The audit log: a hash-chained projection of the journal's control-relevant records.

mod entry;
mod monitor;

use std::io::Write as _;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;

use journal::{Codec, RecordSeq, StreamId};
use serde::{Deserialize, Deserializer, Serialize};
use sqlx::{PgConnection, Row};

pub use entry::AuditKind;
use entry::Entry;
pub use monitor::{AuditMonitor, MonitorStartError};

use crate::{Error, Settings, begin, check_schema_and_stream, committed_end, from_sql, read_turns, to_sql};

/// Adds the audit log's tables. Apply atomically after [`crate::FEE_MIGRATION`].
pub const AUDIT_MIGRATION: &str = include_str!("../../migrations/0003_audit.sql");

/// The hash before the first row of a chain.
const GENESIS: [u8; 32] = [0; 32];

/// Rows read at a time by the chain check.
const PAGE: i64 = 1000;

/// The `audit` settings. Unknown keys are refused.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AuditSettings {
    /// Whether the composition runs the audit log. Off unless set.
    #[serde(default)]
    pub enabled: bool,
    /// The kinds recorded. The list is fixed: one that leaves a kind out is refused.
    #[serde(default = "all_kinds", deserialize_with = "every_kind")]
    pub kinds: Vec<AuditKind>,
    /// A file the chain's head is appended to after it moves, one line of stream id, row count
    /// and hash. None by default.
    #[serde(default)]
    pub export_head: Option<PathBuf>,
    /// The most journal positions the log may be behind. Required when `enabled`.
    #[serde(default)]
    pub max_lag: Option<NonZeroU64>,
}

impl Default for AuditSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            kinds: all_kinds(),
            export_head: None,
            max_lag: None,
        }
    }
}

fn all_kinds() -> Vec<AuditKind> {
    AuditKind::ALL.to_vec()
}

fn every_kind<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<AuditKind>, D::Error> {
    let kinds = Vec::<AuditKind>::deserialize(deserializer)?;
    if AuditKind::ALL.iter().all(|kind| kinds.contains(kind)) {
        Ok(kinds)
    } else {
        Err(serde::de::Error::custom("the audit kinds must not be narrowed"))
    }
}

/// A condition that calls for a hold. [`AuditMonitor`] reports it to the node, whose controls
/// hold trading until [`AuditProjector::finding`] no longer reports one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditFinding {
    /// The chain check failed; `position` is the first bad row. The log is not written until
    /// it is rebuilt.
    ChainBroken { position: u64 },
    /// The last step failed, or the database cannot be asked.
    Stopped,
    /// More than `max_lag` journal positions are not in the log yet.
    Behind { lag: u64 },
}

/// What the chain check found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verification {
    Intact {
        entries: u64,
        /// The hash of the last row; zeroes when there is none.
        head: [u8; 32],
    },
    Broken {
        /// The first row that is edited, missing, out of place or unaccounted for.
        position: u64,
        /// Whether the break was recorded, so that the projector stops writing. It is not when
        /// the role of the check cannot write the head.
        recorded: bool,
    },
}

#[derive(Debug, Clone)]
struct Head {
    applied_end: RecordSeq,
    entries: i64,
    hash: [u8; 32],
    manifest: Option<String>,
}

/// Writes the audit log of one stream. Like [`crate::Projector`], it only reads the journal and
/// nothing reads its tables to decide anything; it has a cursor of its own.
#[derive(Debug)]
pub struct AuditProjector {
    connection: PgConnection,
    codec: Codec,
    stream: StreamId,
    settings: Settings,
    stopped: bool,
    exported: Option<[u8; 32]>,
}

impl AuditProjector {
    /// Checks the schema version, that the stream exists, and that an enabled log has its
    /// `audit.max_lag`.
    pub async fn open(
        mut connection: PgConnection,
        codec: Codec,
        stream: StreamId,
        settings: Settings,
    ) -> Result<Self, Error> {
        if settings.audit.enabled && settings.audit.max_lag.is_none() {
            return Err(Error::MaxLag);
        }
        let mut tx = begin(&mut connection, settings.statement_timeout_ms).await?;
        let checked = check_schema_and_stream(&mut tx, stream).await;
        tx.rollback().await?;
        checked?;
        Ok(Self {
            connection,
            codec,
            stream,
            settings,
            stopped: false,
            exported: None,
        })
    }

    /// Adds the rows of up to `batch` journal records in one transaction with the head.
    /// Returns the turns applied; zero means caught up. A chain whose end does not match its
    /// head is not added to.
    pub async fn step(&mut self) -> Result<usize, Error> {
        let result = self.apply().await;
        self.stopped = result.is_err();
        result
    }

    async fn apply(&mut self) -> Result<usize, Error> {
        let stream = self.stream;
        let mut tx = begin(&mut self.connection, self.settings.statement_timeout_ms).await?;
        let (mut head, broken) = read_head(&mut tx, stream, true).await?;
        let broken = match broken {
            Some(position) => Some(position),
            None => broken_end(&mut tx, stream, &head).await?,
        };
        if let Some(position) = broken {
            tx.rollback().await?;
            mark_broken(
                &mut self.connection,
                stream,
                position,
                self.settings.statement_timeout_ms,
            )
            .await?;
            return Err(Error::BrokenChain { position });
        }
        let turns = read_turns(&mut tx, self.codec, stream, head.applied_end, self.settings.batch).await?;
        let count = turns.len();
        for turn in &turns {
            for entry in entry::entries(turn, &mut head.manifest)? {
                head.entries = head.entries.checked_add(1).ok_or(Error::Position)?;
                let previous = head.hash;
                head.hash = entry.hash(&stream.bytes(), head.entries, &previous);
                insert(&mut tx, stream, head.entries, &entry, &previous, &head.hash).await?;
            }
            head.applied_end = turn.footer().end;
        }
        if count > 0 {
            write_head(&mut tx, stream, &head).await?;
        }
        tx.commit().await?;
        self.export(&head)?;
        Ok(count)
    }

    fn export(&mut self, head: &Head) -> Result<(), Error> {
        let Some(path) = &self.settings.audit.export_head else {
            return Ok(());
        };
        if head.entries == 0 || self.exported == Some(head.hash) {
            return Ok(());
        }
        let line = format!(
            "{} {} {}\n",
            hex(&self.stream.bytes()),
            head.entries,
            hex(&head.hash)
        );
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut file| file.write_all(line.as_bytes()))
            .map_err(Error::Export)?;
        self.exported = Some(head.hash);
        Ok(())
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

    /// Empties the log of this stream, a recorded break included, and writes it again from the
    /// journal. It needs `DELETE`, which the running role should not have.
    pub async fn rebuild(&mut self) -> Result<usize, Error> {
        let stream = self.stream.bytes();
        let mut tx = begin(&mut self.connection, self.settings.statement_timeout_ms).await?;
        for table in ["projection_audit", "projection_audit_head"] {
            sqlx::query(&format!("DELETE FROM {table} WHERE stream_id = $1"))
                .bind(stream.as_slice())
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        self.exported = None;
        self.catch_up().await
    }

    /// How many journal positions are committed beyond what the log holds. The lag metric.
    pub async fn lag(&mut self) -> Result<u64, Error> {
        Ok(self.state().await?.0)
    }

    /// The condition that now calls for a hold, if any. It fails closed: a database that cannot
    /// be asked is [`AuditFinding::Stopped`].
    pub async fn finding(&mut self) -> Option<AuditFinding> {
        let Ok((lag, broken)) = self.state().await else {
            return Some(AuditFinding::Stopped);
        };
        if let Some(position) = broken {
            Some(AuditFinding::ChainBroken { position })
        } else if self.stopped {
            Some(AuditFinding::Stopped)
        } else {
            self.settings
                .audit
                .max_lag
                .filter(|most| lag > most.get())
                .map(|_| AuditFinding::Behind { lag })
        }
    }

    /// The lag and the recorded break.
    async fn state(&mut self) -> Result<(u64, Option<u64>), Error> {
        let stream = self.stream;
        let mut tx = begin(&mut self.connection, self.settings.statement_timeout_ms).await?;
        let result = async {
            let end = committed_end(&mut tx, stream).await?;
            let (head, broken) = read_head(&mut tx, stream, false).await?;
            Ok((end.get().saturating_sub(head.applied_end.get()), broken))
        }
        .await;
        tx.rollback().await?;
        result
    }

    /// Checks the whole chain; see [`verify_audit_log`].
    pub async fn verify(&mut self) -> Result<Verification, Error> {
        verify_audit_log(
            &mut self.connection,
            self.stream,
            self.settings.statement_timeout_ms,
        )
        .await
    }
}

/// Checks every row of the log of `stream` against its chain and head, in one snapshot, and
/// records a break so that the projector stops writing. It needs `SELECT` on the two audit
/// tables, and `INSERT` and `UPDATE` on the head to record a break.
///
/// A chain finds an edited, removed or reordered row. It does not protect against someone who
/// rewrites the whole table and its head; compare an exported head to find that.
pub async fn verify_audit_log(
    connection: &mut PgConnection,
    stream: StreamId,
    statement_timeout_ms: NonZeroU32,
) -> Result<Verification, Error> {
    let mut tx = begin(connection, statement_timeout_ms).await?;
    let result = check_chain(&mut tx, stream).await;
    tx.rollback().await?;
    Ok(match result? {
        Ok((entries, head)) => Verification::Intact { entries, head },
        Err(position) => Verification::Broken {
            position,
            recorded: mark_broken(connection, stream, position, statement_timeout_ms)
                .await
                .is_ok(),
        },
    })
}

/// The number of rows and the last hash, or the first bad position.
async fn check_chain(tx: &mut PgConnection, stream: StreamId) -> Result<Result<(u64, [u8; 32]), u64>, Error> {
    let (head, _) = read_head(tx, stream, false).await?;
    let id = stream.bytes();
    let mut position = 0_i64;
    let mut previous = GENESIS;
    loop {
        let rows = sqlx::query(
            "SELECT position, seq, cause_seq, kind, at_ns, source, principal, scope, detail, prev_hash, \
             hash FROM projection_audit WHERE stream_id = $1 AND position > $2 ORDER BY position LIMIT $3",
        )
        .bind(id.as_slice())
        .bind(position)
        .bind(PAGE)
        .fetch_all(&mut *tx)
        .await?;
        if rows.is_empty() {
            break;
        }
        for row in rows {
            let expected = position.checked_add(1).ok_or(Error::Position)?;
            let entry = Entry {
                seq: row.try_get("seq")?,
                cause_seq: row.try_get("cause_seq")?,
                kind: row.try_get("kind")?,
                at_ns: row.try_get("at_ns")?,
                source: row.try_get("source")?,
                principal: row.try_get("principal")?,
                scope: row.try_get("scope")?,
                detail: row.try_get("detail")?,
            };
            let hash = entry.hash(&id, expected, &previous);
            if row.try_get::<i64, _>("position")? != expected
                || row.try_get::<Vec<u8>, _>("prev_hash")? != previous
                || row.try_get::<Vec<u8>, _>("hash")? != hash
                || expected > head.entries
            {
                return Ok(Err(expected.unsigned_abs()));
            }
            position = expected;
            previous = hash;
        }
    }
    if position != head.entries {
        // Rows the head counts are gone from the end.
        return Ok(Err(position.unsigned_abs().saturating_add(1)));
    }
    if previous != head.hash {
        return Ok(Err(position.unsigned_abs().max(1)));
    }
    Ok(Ok((position.unsigned_abs(), previous)))
}

/// The first bad position, if the last rows are not what the head says. Cheap enough for every
/// step; the rows before them are checked by [`verify_audit_log`].
async fn broken_end(tx: &mut PgConnection, stream: StreamId, head: &Head) -> Result<Option<u64>, Error> {
    let last: Vec<(i64, Vec<u8>)> = sqlx::query_as(
        "SELECT position, hash FROM projection_audit WHERE stream_id = $1 ORDER BY position DESC LIMIT 1",
    )
    .bind(stream.bytes().as_slice())
    .fetch_all(&mut *tx)
    .await?;
    let (position, hash) = last.into_iter().next().unwrap_or_else(|| (0, GENESIS.to_vec()));
    Ok(if position != head.entries {
        Some(position.min(head.entries).unsigned_abs().saturating_add(1))
    } else if hash != head.hash {
        Some(position.unsigned_abs().max(1))
    } else {
        None
    })
}

/// The head of `stream`, an empty one if it has none yet, and the recorded break.
async fn read_head(
    tx: &mut PgConnection,
    stream: StreamId,
    lock: bool,
) -> Result<(Head, Option<u64>), Error> {
    let lock = if lock { " FOR UPDATE" } else { "" };
    let row = sqlx::query(&format!(
        "SELECT applied_end, entries, hash, manifest, broken_at FROM projection_audit_head WHERE \
         stream_id = $1{lock}"
    ))
    .bind(stream.bytes().as_slice())
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        let head = Head {
            applied_end: RecordSeq::BEFORE_FIRST,
            entries: 0,
            hash: GENESIS,
            manifest: None,
        };
        return Ok((head, None));
    };
    let head = Head {
        applied_end: from_sql(row.try_get("applied_end")?)?,
        entries: row.try_get("entries")?,
        hash: row
            .try_get::<Vec<u8>, _>("hash")?
            .try_into()
            .map_err(|_| Error::Corrupt)?,
        manifest: row.try_get("manifest")?,
    };
    let broken: Option<i64> = row.try_get("broken_at")?;
    Ok((head, broken.map(i64::unsigned_abs)))
}

async fn write_head(tx: &mut PgConnection, stream: StreamId, head: &Head) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO projection_audit_head (stream_id, applied_end, entries, hash, manifest) VALUES ($1, \
         $2, $3, $4, $5) ON CONFLICT (stream_id) DO UPDATE SET applied_end = excluded.applied_end, \
         entries = excluded.entries, hash = excluded.hash, manifest = excluded.manifest",
    )
    .bind(stream.bytes().as_slice())
    .bind(to_sql(head.applied_end)?)
    .bind(head.entries)
    .bind(head.hash.as_slice())
    .bind(&head.manifest)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

async fn mark_broken(
    connection: &mut PgConnection,
    stream: StreamId,
    position: u64,
    statement_timeout_ms: NonZeroU32,
) -> Result<(), Error> {
    let mut tx = begin(connection, statement_timeout_ms).await?;
    sqlx::query(
        "INSERT INTO projection_audit_head (stream_id, applied_end, entries, hash, broken_at) VALUES ($1, \
         0, 0, $2, $3) ON CONFLICT (stream_id) DO UPDATE SET broken_at = excluded.broken_at",
    )
    .bind(stream.bytes().as_slice())
    .bind(GENESIS.as_slice())
    .bind(i64::try_from(position).map_err(|_| Error::Position)?)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn insert(
    tx: &mut PgConnection,
    stream: StreamId,
    position: i64,
    entry: &Entry,
    previous: &[u8; 32],
    hash: &[u8; 32],
) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO projection_audit (stream_id, position, seq, cause_seq, kind, at_ns, source, \
         principal, scope, detail, prev_hash, hash) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, \
         $11, $12)",
    )
    .bind(stream.bytes().as_slice())
    .bind(position)
    .bind(entry.seq)
    .bind(entry.cause_seq)
    .bind(&entry.kind)
    .bind(entry.at_ns)
    .bind(entry.source)
    .bind(entry.principal)
    .bind(&entry.scope)
    .bind(&entry.detail)
    .bind(previous.as_slice())
    .bind(hash.as_slice())
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Lower-case hexadecimal.
pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::{AuditKind, AuditSettings};

    #[test]
    fn no_setting_turns_the_hold_off() {
        for setting in ["hold", "hold_enabled", "restriction", "release"] {
            let json = format!(r#"{{"enabled": true, "max_lag": 1, "{setting}": false}}"#);
            assert!(serde_json::from_str::<AuditSettings>(&json).is_err(), "{setting}");
        }
    }

    #[test]
    fn a_narrowed_list_of_kinds_is_refused() {
        let parse = |json: &str| serde_json::from_str::<AuditSettings>(json);
        assert_eq!(parse("{}").unwrap(), AuditSettings::default());
        let all = serde_json::to_string(&AuditKind::ALL).unwrap();
        assert!(parse(&format!(r#"{{"kinds": {all}}}"#)).is_ok());
        assert!(parse(r#"{"kinds": ["hold"]}"#).is_err());
        assert!(parse(r#"{"kinds": []}"#).is_err());
        assert!(parse(r#"{"max_lag": 0}"#).is_err());
        assert!(parse(r#"{"other": 1}"#).is_err());
    }

    #[test]
    fn a_kind_is_stored_under_its_serialized_name() {
        for kind in AuditKind::ALL {
            assert_eq!(serde_json::to_value(kind).unwrap(), kind.name());
        }
    }
}
